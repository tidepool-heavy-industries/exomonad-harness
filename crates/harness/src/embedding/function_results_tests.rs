use super::*;
use crate::engine::{EngineConfig, ResponsesTransport};
use crate::item::FunctionArgumentError;
use crate::model::{CallId, Effort, OperationId};
use crate::provider::{ProviderCompletion, ToolFailure};
use crate::transport::sse::StreamEvent;
use crate::transport::{
    Auth, PreparedProviderRequest, ResponsesProtocol, ResponsesRequest, ResponsesRoute,
    ResponsesTurn, TransportError, Usage,
};
use serde_json::json;
use std::{collections::VecDeque, num::NonZeroU64, sync::Mutex, time::Duration};
use tokio::sync::{Semaphore, mpsc, watch};

struct Offline;
impl Auth for Offline {
    fn admission(&self) -> Result<crate::transport::NativeTransportAdmission, TransportError> {
        crate::transport::NativeTransportAdmission::chatgpt_plan("/offline".into())
    }
    fn access(&self) -> Result<String, TransportError> {
        panic!("offline fixture")
    }
}
struct Guard;
impl AdmissionGuard for Guard {}
struct Host {
    identity: HostIdentity,
    surface: Arc<ToolSurface>,
    refused_call: Option<(Arc<Store>, crate::model::CallId)>,
    acknowledgments: Mutex<Vec<crate::model::OperationId>>,
}
#[async_trait]
impl HostActor for Host {
    fn tool_encoding_profile(&self) -> Option<ToolEncodingProfile> {
        Some(ToolEncodingProfile::FunctionResults)
    }
    fn identity(&self) -> &HostIdentity {
        &self.identity
    }
    async fn admit(&self) -> Result<Box<dyn AdmissionGuard>, EmbeddedError> {
        if let Some((store, call)) = &self.refused_call
            && store
                .recover_pending()?
                .iter()
                .any(|claim| &claim.call_id == call)
        {
            return Err(EmbeddedError::AdmissionClosed);
        }
        Ok(Box::new(Guard))
    }
    async fn tool_surface(&self) -> Result<Arc<ToolSurface>, EmbeddedError> {
        Ok(self.surface.clone())
    }
    async fn output_committed(&self, operation: &crate::model::OperationId) -> Result<(), String> {
        if let Some((_, refused)) = &self.refused_call
            && &operation.call == refused
        {
            return Err("no dispatched native operation".into());
        }
        self.acknowledgments.lock().unwrap().push(operation.clone());
        Ok(())
    }
    async fn wake(&self, _: i64) -> Result<(), String> {
        panic!("no inbox")
    }
    async fn control(&self, _: HostControl) -> Result<Value, HostControlError> {
        panic!("no control")
    }
}
struct Dispatcher {
    entered: mpsc::UnboundedSender<(String, ToolInput)>,
    finish: Semaphore,
}
#[async_trait]
impl Provider for Dispatcher {
    fn tools(&self) -> Vec<Value> {
        vec![]
    }
    async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
        panic!("typed dispatch required")
    }
    async fn complete_call(
        &self,
        name: &str,
        input: ToolInput,
        context: CallContext,
    ) -> ProviderCompletion {
        self.entered.send((name.into(), input.clone())).unwrap();
        let result =
            match (name, input) {
                ("work", ToolInput::Function(args)) if args.get("value") == Some(&json!(-1)) => {
                    Err(ProviderError::Tool("host request admission closed".into())
                        .into_tool_failure()
                        .before_dispatch(context.operation.as_ref()))
                }
                ("work", ToolInput::Function(args))
                    if args.get("value").and_then(Value::as_u64).is_some()
                        && args.as_object().unwrap().len() == 1 =>
                {
                    if args["value"] != 3 {
                        self.finish.acquire().await.unwrap().forget();
                    }
                    Ok(args)
                }
                _ => Err(ProviderError::Tool("owned argument or name refusal".into())
                    .into_tool_failure()),
            };
        ProviderCompletion::unedited(result)
    }
}
struct Script {
    turns: Mutex<VecDeque<ResponsesTurn>>,
    requests: Arc<Mutex<Vec<ResponsesRequest>>>,
    release_response: Semaphore,
}
#[async_trait]
impl ResponsesTransport for Arc<Script> {
    fn response_contract(&self) -> Result<(ResponsesRoute, ResponsesProtocol), TransportError> {
        Ok((ResponsesRoute::ChatGptPlan, ResponsesProtocol::Standard))
    }
    async fn create(
        &self,
        request: PreparedProviderRequest,
    ) -> Result<ResponsesTurn, TransportError> {
        self.requests
            .lock()
            .unwrap()
            .push(request.request().clone());
        Ok(self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected inference"))
    }
    async fn create_streaming(
        &self,
        request: PreparedProviderRequest,
        sink: mpsc::Sender<StreamEvent>,
    ) -> Result<ResponsesTurn, TransportError> {
        let turn = self.create(request).await?;
        let mut assembly = crate::transport::sse::ResponseAssembly::default();
        for (index, item) in turn.items.iter().enumerate() {
            let event = assembly
                .accept(
                    &json!({"type":"response.output_item.done","output_index":index,"item":item.0})
                        .to_string(),
                )
                .unwrap()
                .unwrap();
            sink.send(event).await.unwrap();
        }
        if turn.response_id == "first" {
            self.release_response.acquire().await.unwrap().forget();
        }
        Ok(turn)
    }
}
fn call(id: &str, name: &str, arguments: Value) -> Item {
    Item(
        json!({"type":"function_call","namespace":"functions","call_id":id,"name":name,"arguments":arguments}),
    )
}
fn host(dispatcher: Arc<Dispatcher>) -> Arc<Host> {
    host_with_gate(dispatcher, None)
}

fn host_with_gate(
    dispatcher: Arc<Dispatcher>,
    refused_call: Option<(Arc<Store>, crate::model::CallId)>,
) -> Arc<Host> {
    Arc::new(Host {
        refused_call,
        acknowledgments: Mutex::new(vec![]),
        identity: HostIdentity { run: "portable".into(), actor: AgentPath("/root".into()), incarnation: "one".into() },
        surface: Arc::new(ToolSurface::new("portable-v1".into(), vec![json!({"type":"function","name":"work","strict":true,"parameters":{"type":"object","properties":{"value":{"type":"integer"}},"required":["value"],"additionalProperties":false}})], dispatcher).unwrap()),
    })
}
fn config() -> EngineConfig {
    EngineConfig {
        instructions: "fixture".into(),
        tools: vec![],
        model: "offline".into(),
        effort: Effort::Low,
        session_id: "portable".into(),
        agent: AgentPath("/root".into()),
    }
}

#[tokio::test]
async fn streamed_function_results_isolate_refusals_and_wait_for_actual_results() {
    let (entered, mut entries) = mpsc::unbounded_channel();
    let dispatcher = Arc::new(Dispatcher {
        entered,
        finish: Semaphore::new(0),
    });
    let host = host(dispatcher.clone());
    let store = Arc::new(Store::memory().unwrap());
    let conversation = Conversation::attach(store.clone(), host, None)
        .await
        .unwrap();
    let requests = Arc::new(Mutex::new(vec![]));
    let script = Arc::new(Script { requests: requests.clone(), release_response: Semaphore::new(0), turns: Mutex::new(vec![
        ResponsesTurn { response_id: "first".into(), items: vec![
            call("one", "work", json!({"value":1})),
            call("bad-json", "work", json!("{")),
            call("unknown", "wait_agent", json!({})),
            call("bad-fields", "work", json!({"value":2,"unexpected":true})),
            call("two", "work", json!({"value":2})),
        ], usage: Usage::default() },
        ResponsesTurn { response_id: "second".into(), items: vec![call("three", "work", json!({"value":3}))], usage: Usage::default() },
        ResponsesTurn { response_id: "final".into(), items: vec![Item(json!({"type":"message","role":"assistant","phase":"final_answer","content":"done"}))], usage: Usage::default() },
    ].into()) });
    let engine = conversation
        .engine::<Offline, _>(
            script.clone(),
            Arc::new(crate::turn::JobScheduler::new(8).unwrap()),
            config(),
            NonZeroU64::new(100_000).unwrap(),
        )
        .unwrap();
    let (_cancel, cancel) = watch::channel(false);
    let (_mail, mail) = mpsc::unbounded_channel();
    let running =
        tokio::spawn(async move { engine.run_embedded(None, vec![], cancel, mail).await });
    let mut observed = Vec::new();
    for _ in 0..5 {
        observed.push(
            tokio::time::timeout(Duration::from_secs(3), entries.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert!(observed.iter().any(|(_, input)| matches!(input, ToolInput::InvalidFunction { arguments: Some(Value::String(raw)), reason: FunctionArgumentError::InvalidJson } if raw == "{")));
    // Every call reached its owning dispatcher before the response finished.
    assert_eq!(requests.lock().unwrap().len(), 1);
    script.release_response.add_permits(1);
    tokio::task::yield_now().await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    dispatcher.finish.add_permits(2);
    let completed = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests.lock().unwrap().len(), 3);
    for id in ["one", "bad-json", "unknown", "bad-fields", "two", "three"] {
        assert_eq!(
            completed
                .transcript
                .iter()
                .filter(|item| item.0["type"] == "function_call_output" && item.0["call_id"] == id)
                .count(),
            1
        );
    }
    let requests = requests.lock().unwrap();
    for tool in requests[0].tools.iter() {
        assert_eq!(tool["type"], "function");
        assert!(tool.get("async").is_none());
        assert!(tool["parameters"]["properties"].get("delivery").is_none());
    }
    assert_eq!(
        requests[1]
            .input
            .iter()
            .filter(|item| item.0["type"] == "function_call_output")
            .count(),
        5
    );
    conversation
        .provider()
        .validate_resume(&completed.head_request)
        .unwrap();
}

#[tokio::test]
async fn host_refusal_before_dispatch_never_acknowledges_an_unissued_operation() {
    let path = std::env::temp_dir().join(format!("predispatch-{}.sqlite", uuid::Uuid::new_v4()));
    let refused = crate::model::CallId("before-dispatch".into());
    let forwarded = crate::model::CallId("after-dispatch".into());
    let mut original_head = None;
    for recover in [false, true] {
        let store = Arc::new(Store::open(&path).unwrap());
        let (entered, mut entries) = mpsc::unbounded_channel();
        let dispatcher = Arc::new(Dispatcher {
            entered,
            finish: Semaphore::new(0),
        });
        let host = host_with_gate(dispatcher, Some((store.clone(), refused.clone())));
        let conversation = Conversation::attach(store.clone(), host.clone(), None)
            .await
            .unwrap();
        let script = Arc::new(Script {
            requests: Arc::new(Mutex::new(vec![])),
            release_response: Semaphore::new(0),
            turns: Mutex::new(if recover {
                VecDeque::new()
            } else {
                vec![
                    ResponsesTurn { response_id:"refused".into(), items:vec![call(&refused.0, "work", json!({"value":1}))], usage:Usage::default() },
                    ResponsesTurn { response_id:"dispatched".into(), items:vec![call(&forwarded.0, "work", json!({"value":-1}))], usage:Usage::default() },
                    ResponsesTurn { response_id:"done".into(), items:vec![Item(json!({"type":"message","role":"assistant","phase":"final_answer","content":"done"}))], usage:Usage::default() }
                ].into()
            }),
        });
        let engine = conversation
            .engine::<Offline, _>(
                script,
                Arc::new(crate::turn::JobScheduler::new(2).unwrap()),
                config(),
                NonZeroU64::new(100_000).unwrap(),
            )
            .unwrap();
        let (_cancel, cancel) = watch::channel(false);
        let (_sender, mail) = mpsc::unbounded_channel();
        let result = if recover {
            engine
                .run_recovering_embedded(None, vec![], cancel, mail)
                .await
        } else {
            engine.run_embedded(None, vec![], cancel, mail).await
        }
        .unwrap();
        if recover {
            assert_eq!(original_head.as_ref(), Some(&result.head_request));
            let claims = store
                .claims_on_branch_lineage(&result.head_request, "/root")
                .unwrap();
            let operation = |call: &CallId| {
                claims
                    .iter()
                    .find(|claim| &claim.operation.call == call)
                    .unwrap()
                    .operation
                    .clone()
            };
            let denied = operation(&refused);
            let other = operation(&forwarded);
            let Some(crate::store::TerminalOutcome::Failure(failure)) =
                store.completed_outcome(&denied).unwrap()
            else {
                panic!("the stored denied claim must contain its terminal failure")
            };
            assert!(failure.dispatch_was_refused(&denied));
            assert!(!failure.dispatch_was_refused(&OperationId {
                request: other.request,
                ..denied.clone()
            }));
            let mut different_origin = denied.clone();
            let crate::model::ConversationIdentity::Embedded { incarnation, .. } =
                &mut different_origin.origin
            else {
                panic!("expected embedded origin")
            };
            incarnation.push_str("-next");
            assert!(!failure.dispatch_was_refused(&different_origin));
            for old in [
                json!("host request admission closed"),
                json!({"message":"host request admission closed","provider_context":true}),
            ] {
                let legacy: ToolFailure = serde_json::from_value(old).unwrap();
                assert!(!legacy.dispatch_was_refused(&denied));
            }
        } else {
            original_head = Some(result.head_request);
            assert_eq!(
                entries.try_recv().unwrap().1,
                ToolInput::Function(json!({"value":-1}))
            );
        }
        assert!(entries.try_recv().is_err());
        let acknowledgments = host.acknowledgments.lock().unwrap();
        assert!(acknowledgments.iter().all(|op| op.call == forwarded));
        assert!(
            !acknowledgments.is_empty(),
            "recovery={recover}: the dispatched owner must receive its acknowledgment"
        );
        for call in [&refused, &forwarded] {
            let output = result
                .transcript
                .iter()
                .find(|item| {
                    item.0["type"] == "function_call_output" && item.0["call_id"] == call.0
                })
                .unwrap();
            assert!(
                output.0["output"]
                    .as_str()
                    .unwrap()
                    .contains("host request admission closed")
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn legacy_surface_refuses_resume_without_mutating_history() {
    let (entered, _) = mpsc::unbounded_channel();
    let host = host(Arc::new(Dispatcher {
        entered,
        finish: Semaphore::new(0),
    }));
    let store = Arc::new(Store::memory().unwrap());
    let conversation = Conversation::attach(store.clone(), host, None)
        .await
        .unwrap();
    let head = conversation.seed_context("seed", "hello").await.unwrap();
    store
        .record_event(
            Some(&head),
            "tool_surface",
            &json!({"version":"old","encoding":null}),
        )
        .unwrap();
    let before = store.events(Some(&head)).unwrap().len();
    let error = conversation.provider().validate_resume(&head).unwrap_err();
    assert!(error.to_string().contains("legacy tool contract"));
    assert_eq!(store.events(Some(&head)).unwrap().len(), before);
}

#[tokio::test]
async fn completed_response_usage_survives_later_dispatch_failure() {
    let (entered, _) = mpsc::unbounded_channel();
    let host = host(Arc::new(Dispatcher {
        entered,
        finish: Semaphore::new(0),
    }));
    let store = Arc::new(Store::memory().unwrap());
    let conversation = Conversation::attach(store.clone(), host, None)
        .await
        .unwrap();
    let script = Arc::new(Script {
        requests: Arc::new(Mutex::new(vec![])), release_response: Semaphore::new(0),
        turns: Mutex::new(vec![ResponsesTurn {
            response_id: "kind-conflict".into(),
            items: vec![Item(json!({"type":"custom_tool_call","call_id":"conflict","name":"work","input":"raw"}))],
            usage: Usage { input_tokens: Some(17), output_tokens: Some(4), ..Usage::default() },
        }].into()),
    });
    let engine = conversation
        .engine::<Offline, _>(
            script,
            Arc::new(crate::turn::JobScheduler::new(2).unwrap()),
            config(),
            NonZeroU64::new(100_000).unwrap(),
        )
        .unwrap();
    let (_cancel, cancel) = watch::channel(false);
    let (_mail, mail) = mpsc::unbounded_channel();
    assert!(
        engine
            .run_embedded(None, vec![], cancel, mail)
            .await
            .is_err()
    );
    let events = store.events(None).unwrap();
    let usage = events
        .iter()
        .find(|event| event.kind == "responses_usage")
        .unwrap();
    let payload: Value = serde_json::from_str(&usage.payload).unwrap();
    assert_eq!(payload["input_tokens"], 17);
    assert_eq!(payload["output_tokens"], 4);
    let retained = store
        .usage_subtree(usage.request.as_ref().unwrap())
        .unwrap();
    assert_eq!(retained.input_tokens, 17);
    assert_eq!(retained.output_tokens, 4);
}
