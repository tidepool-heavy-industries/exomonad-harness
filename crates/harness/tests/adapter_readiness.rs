//! Offline resident-adapter release gate.
//!
//! This exercises the production Engine/Store path with only deterministic
//! replay and a controllable resident cell; it never makes a live model call.

#[path = "support/replay.rs"]
mod replay_support;
use replay_support::{FakeResidentCell, ReplayCellState, ReplaySessionKey, ReplayTransport};

use async_trait::async_trait;
use harness::{
    cell_job::{CellInput, CellJob, CellJobProvider, CellOutput},
    engine::{Engine, EngineConfig, ResponsesTransport},
    item::Item,
    mailbox::{DeliveryClass, Envelope, EnvelopeType},
    model::{AgentPath, CallId, Effort},
    provider::{CallContext, ProviderError},
    store::Store,
    transport::{Auth, ResponsesRequest, ResponsesTurn, TransportError, sse::StreamEvent},
    turn::{JobOutput, JobScheduler},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{fmt::Debug, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};

#[derive(Clone)]
struct OfflineAuth;

impl Auth for OfflineAuth {
    fn admission(
        &self,
    ) -> std::result::Result<
        harness::transport::NativeTransportAdmission,
        harness::transport::TransportError,
    > {
        harness::transport::NativeTransportAdmission::chatgpt_plan(std::path::PathBuf::from(
            "/offline/synthetic-credential",
        ))
    }
    fn access(&self) -> Result<String, TransportError> {
        Ok("offline-only".into())
    }
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
struct Reply {
    answer: String,
}

/// Keep the control handle available to the test while Engine owns a transport.
struct SharedReplay(Arc<ReplayTransport>);

struct SharedCell(Arc<FakeResidentCell>);

#[async_trait]
impl CellJob for SharedCell {
    async fn run(
        &self,
        input: CellInput,
        context: CallContext,
    ) -> Result<CellOutput, ProviderError> {
        self.0.run(input, context).await
    }
}

#[async_trait]
impl ResponsesTransport for SharedReplay {
    fn response_contract(
        &self,
    ) -> Result<
        (
            harness::transport::ResponsesRoute,
            harness::transport::ResponsesProtocol,
        ),
        TransportError,
    > {
        self.0.response_contract()
    }

    async fn create(
        &self,
        request: harness::transport::PreparedProviderRequest,
    ) -> Result<ResponsesTurn, TransportError> {
        self.0.create(request).await
    }

    async fn create_streaming(
        &self,
        request: harness::transport::PreparedProviderRequest,
        sink: tokio::sync::mpsc::Sender<StreamEvent>,
    ) -> Result<ResponsesTurn, TransportError> {
        self.0.create_streaming(request, sink).await
    }
}

fn turn(id: &str, items: Vec<Item>) -> ResponsesTurn {
    ResponsesTurn {
        response_id: id.into(),
        items,
        usage: Default::default(),
    }
}

fn background_cell(id: &str, source: &str) -> Item {
    // The native tool advertises support for background work. Each returned
    // invocation must independently select it to let the next request proceed.
    Item(json!({
        "type": "custom_tool_call", "call_id": id, "name": "cell",
        "input": source, "async": true
    }))
}

async fn bounded<T>(step: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {step}"))
}

async fn before_exit<T>(
    engine: &mut JoinHandle<impl Debug>,
    step: &str,
    wait: impl Future<Output = T>,
) -> T {
    tokio::select! {
        result = engine => panic!("engine ended before {step}: {result:?}"),
        value = bounded(step, wait) => value,
    }
}

async fn capture_request(
    engine: &mut JoinHandle<impl Debug>,
    replay: &ReplayTransport,
    count: usize,
) -> ResponsesRequest {
    before_exit(
        engine,
        &format!("request {count}"),
        replay.wait_requested(count),
    )
    .await;
    let mut requests = replay.recorded_requests();
    assert_eq!(requests.len(), count, "one request per gate");
    let current = requests.pop().unwrap();
    assert_custom_cell_tool(&current);
    current
}

fn wait_call(id: &str) -> Item {
    Item(json!({
        "type": "function_call",
        "call_id": id,
        "name": "wait_agent",
        "arguments": "{}"
    }))
}

fn envelope(sender: &str, payload: &str, timestamp_ms: i64) -> Envelope {
    Envelope {
        kind: EnvelopeType::Message,
        recipient: AgentPath("/root/adapter".into()),
        sender: AgentPath(sender.into()),
        payload: payload.into(),
        class: DeliveryClass::AtBoundary,
        timestamp_ms,
    }
}

fn temp_store_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "harness-adapter-readiness-{}-{}.sqlite",
        std::process::id(),
        uuid::Uuid::new_v4()
    ))
}

struct TempStore(PathBuf);

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
    }
}

#[tokio::test]
async fn active_cell_survives_three_boundary_envelopes_and_finalizes_durably() {
    let db = TempStore(temp_store_path());
    let store = Arc::new(Store::open(&db.0).expect("open file Store"));
    let agent = AgentPath("/root/adapter".into());
    let cell_key = ReplaySessionKey::new("adapter-readiness:long-cell");
    let cell = Arc::new(FakeResidentCell::new(store.clone(), cell_key.clone()));
    let cell_output = CellOutput {
        value: json!({"answer": 42, "complete": true}),
        stdout: "complete stdout from the resident cell\n".into(),
        stderr: "complete stderr from the resident cell\n".into(),
    };

    let cell_call = background_cell("long-cell-call", "long-running source");
    let final_call = Item(json!({
        "type": "function_call",
        "call_id": "strict-final-call",
        "name": "finalize",
        "arguments": "{\"result\":{\"answer\":\"three boundaries observed\"}}"
    }));
    // Each wait turn lets an arriving envelope resume the wait job and forces
    // a fresh model request, where that envelope must be visible. The fifth
    // response also waits so the resident cell can be released only after its
    // third envelope-bearing request was captured.
    let replay = Arc::new(ReplayTransport::scripted_public_standard_gated([
        turn("cell-admitted", vec![cell_call]),
        turn("wait-for-first", vec![wait_call("wait-one")]),
        turn("wait-for-second", vec![wait_call("wait-two")]),
        turn("wait-for-third", vec![wait_call("wait-three")]),
        turn("wait-for-cell", vec![wait_call("wait-cell")]),
        turn("finalized", vec![final_call.clone()]),
    ]));
    let scheduler = Arc::new(JobScheduler::new(2).expect("job scheduler"));
    let engine = Engine::<OfflineAuth, CellJobProvider<SharedCell>, _>::with_transport(
        SharedReplay(replay.clone()),
        store.clone(),
        scheduler.clone(),
        Arc::new(CellJobProvider::new(SharedCell(cell.clone()))),
        EngineConfig {
            instructions: "offline adapter readiness test".into(),
            tools: Vec::new(),
            model: "offline-replay".into(),
            effort: Effort::Low,
            session_id: "adapter-readiness-session".into(),
            agent: agent.clone(),
        },
    );
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (inbox_tx, inbox_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut running = tokio::spawn(async move {
        engine
            .run_finalized::<Reply>(None, vec![], cancel_rx, inbox_rx)
            .await
    });

    capture_request(&mut running, &replay, 1).await;
    replay.release_next();

    before_exit(&mut running, "cell start", cell.wait_started(1)).await;
    let request = capture_request(&mut running, &replay, 2).await;
    assert_request_lacks(&request, "boundary-one");
    assert_eq!(cell.start_count(), 1);
    assert_eq!(cell.cancel_count(), 0);
    assert!(!running.is_finished());
    let first = envelope("/root/sender-one", "boundary-one", 1);
    store
        .add_envelope(
            &first.sender.0,
            &first.recipient.0,
            "AtBoundary",
            &Item(json!({"type":"message","role":"assistant","content":[{
                "type":"output_text","text":"boundary-one"
            }]})),
            None,
        )
        .expect("persist first envelope");
    inbox_tx.send(first).expect("signal first envelope");
    replay.release_next();

    let request = capture_request(&mut running, &replay, 3).await;
    assert_request_contains(&request, "boundary-one");
    assert_request_lacks(&request, "boundary-two");
    assert_eq!(cell.start_count(), 1);
    assert_eq!(cell.cancel_count(), 0);
    let second = envelope("/root/sender-two", "boundary-two", 2);
    store
        .add_envelope(
            &second.sender.0,
            &second.recipient.0,
            "AtBoundary",
            &Item(json!({"type":"message","role":"assistant","content":[{
                "type":"output_text","text":"boundary-two"
            }]})),
            None,
        )
        .expect("persist second envelope");
    inbox_tx.send(second).expect("signal second envelope");
    replay.release_next();

    let request = capture_request(&mut running, &replay, 4).await;
    assert_request_contains(&request, "boundary-two");
    assert_request_lacks(&request, "boundary-three");
    assert_eq!(cell.start_count(), 1);
    assert_eq!(cell.cancel_count(), 0);
    let third = envelope("/root/sender-three", "boundary-three", 3);
    store
        .add_envelope(
            &third.sender.0,
            &third.recipient.0,
            "AtBoundary",
            &Item(json!({"type":"message","role":"assistant","content":[{
                "type":"output_text","text":"boundary-three"
            }]})),
            None,
        )
        .expect("persist third envelope");
    inbox_tx.send(third).expect("signal third envelope");
    replay.release_next();

    let request = capture_request(&mut running, &replay, 5).await;
    assert_request_contains(&request, "boundary-three");
    assert_eq!(cell.start_count(), 1);
    assert_eq!(cell.cancel_count(), 0);
    assert!(
        !running.is_finished(),
        "cell must remain pending through the third-envelope request"
    );
    // Request 5 is already captured with the third envelope but its replay
    // response is still gated. Completing the cell now must not finish the
    // run until response 5 is released and request 6 strict-finalizes.
    cell.release(cell_output.clone());
    let operation = store
        .claims(&CallId("long-cell-call".into()))
        .expect("load cell claim")[0]
        .operation
        .clone();
    let retained_cell_output =
        before_exit(&mut running, "cell settlement", scheduler.wait(&operation))
            .await
            .expect("cell Job settles before releasing gated response 5");
    assert_eq!(
        retained_cell_output,
        JobOutput::Completed(Ok(
            serde_json::to_value(&cell_output).expect("encode CellOutput")
        )),
        "scheduler.wait observes settlement without consuming its retained output"
    );
    replay.release_next();

    let request = capture_request(&mut running, &replay, 6).await;
    assert_request_contains(&request, "boundary-one");
    assert_request_contains(&request, "boundary-two");
    assert_request_contains(&request, "boundary-three");
    assert_tool_strict(&request, "finalize");
    assert!(
        request
            .input
            .iter()
            .any(|item| item.0["type"] == "custom_tool_call_output"
                && item.0["call_id"] == "long-cell-call"
                && stored_cell_output_matches(item, &cell_output)),
        "finalize request must include the complete cell output"
    );
    assert_eq!(cell.start_count(), 1);
    assert_eq!(cell.cancel_count(), 0);
    replay.release_next();

    let (completion, reply) = bounded("typed completion", running)
        .await
        .expect("engine task joins")
        .expect("run_finalized succeeds");
    assert_eq!(
        reply,
        Reply {
            answer: "three boundaries observed".into()
        }
    );
    assert_eq!(completion.turn.items, vec![final_call.clone()]);
    assert_eq!(cell.start_count(), 1);
    assert_eq!(cell.cancel_count(), 0);
    assert!(completion.transcript.iter().any(|item| {
        item.0["type"] == "custom_tool_call_output"
            && item.0["call_id"] == "long-cell-call"
            && stored_cell_output_matches(item, &cell_output)
    }));
    drop(store);

    let reopened = Store::open(&db.0).expect("reopen file Store");
    assert_eq!(
        ReplayCellState::load(&reopened, &cell_key).expect("query durable cell state"),
        ReplayCellState {
            evaluations: 1,
            last_source: Some("long-running source".into()),
        }
    );
    let mut request_chain = vec![completion.head_request.clone()];
    loop {
        let request = reopened
            .request(request_chain.last().expect("request chain not empty"))
            .expect("load request")
            .expect("request exists");
        let Some(parent) = request.parent else {
            break;
        };
        request_chain.push(parent);
    }
    let root = request_chain.last().expect("root request exists");
    let stored_turns = reopened
        .replay_turns(root)
        .expect("load durable turn history");
    assert_eq!(stored_turns.len(), 6);
    assert!(stored_turns[5].model_response.items.contains(&final_call));
    let durable_items: Vec<_> = request_chain
        .iter()
        .flat_map(|request| reopened.items(request).expect("load request items"))
        .collect();
    assert!(durable_items.iter().any(|item| {
        item.0["type"] == "custom_tool_call_output"
            && item.0["call_id"] == "long-cell-call"
            && stored_cell_output_matches(item, &cell_output)
    }));
    assert_eq!(
        durable_items
            .iter()
            .filter(|item| {
                item.0["type"] == "custom_tool_call_output" && item.0["call_id"] == "long-cell-call"
            })
            .count(),
        1,
        "durable cell output must be recorded once"
    );
    assert!(durable_items.iter().any(|item| item == &final_call));

    drop(reopened);
    drop(cell);
}

#[tokio::test]
async fn cancelling_pending_cell_releases_execution_without_success_output() {
    let cell = Arc::new(CancelProbeCell::default());
    let store = Arc::new(Store::memory().expect("memory Store"));
    let agent = AgentPath("/root/cancel-barrier".into());
    let call_item = background_cell("cancelled-cell-call", "blocked source");
    let replay = Arc::new(ReplayTransport::scripted_public_standard_gated([
        turn("cell-admitted", vec![call_item]),
        turn("await-cell", vec![wait_call("await-cancel")]),
    ]));
    let scheduler = Arc::new(JobScheduler::new(1).expect("job scheduler"));
    let engine = Engine::<OfflineAuth, CellJobProvider<SharedCancelProbe>, _>::with_transport(
        SharedReplay(replay.clone()),
        store.clone(),
        scheduler.clone(),
        Arc::new(CellJobProvider::new(SharedCancelProbe(cell.clone()))),
        EngineConfig {
            instructions: "offline cancellation barrier".into(),
            tools: Vec::new(),
            model: "offline-replay".into(),
            effort: Effort::Low,
            session_id: "adapter-cancel-session".into(),
            agent,
        },
    );
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (inbox_tx, inbox_rx) = tokio::sync::mpsc::unbounded_channel();
    drop(inbox_tx);
    let mut running = tokio::spawn(async move {
        engine
            .run_finalized::<Reply>(None, vec![], cancel_rx, inbox_rx)
            .await
    });
    let call = CallId("cancelled-cell-call".into());

    capture_request(&mut running, &replay, 1).await;
    replay.release_next();
    before_exit(&mut running, "cell start", cell.wait_started()).await;
    capture_request(&mut running, &replay, 2).await;
    cancel_tx.send(true).expect("signal engine cancellation");
    assert!(matches!(
        bounded("engine cancellation", running)
            .await
            .expect("engine task joins"),
        Err(harness::engine::EngineError::Cancelled { .. })
    ));

    let claims = store.claims(&call).expect("load original call claims");
    assert_eq!(claims.len(), 1);
    assert_eq!(
        bounded(
            "cancelled cell settlement",
            scheduler.wait(&claims[0].operation)
        )
        .await
        .unwrap(),
        JobOutput::Cancelled
    );
    assert_eq!(
        scheduler.output(&claims[0].operation).await.unwrap(),
        Some(JobOutput::Cancelled)
    );
    bounded("cancelled cell drop", cell.wait_dropped()).await;
    assert_eq!(cell.drops.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        claims[0].state,
        harness::store::ClaimState::Settled,
        "confirmed cancellation retains a terminal output on the original claim"
    );
    let retained = store
        .get_item(claims[0].output.as_ref().expect("cancel output retained"))
        .unwrap()
        .unwrap();
    assert_eq!(retained.0["type"], "custom_tool_call_output");
    assert_eq!(retained.0["call_id"], call.0);
    assert_eq!(retained.0["output"], "{\"error\":\"job cancelled\"}");
    let original_request = store
        .items(&claims[0].request)
        .expect("read original claimed request");
    assert!(
        !original_request.iter().any(|item| {
            item.0["type"] == "custom_tool_call_output" && item.0["call_id"] == call.0
        }),
        "cancel-before-release must not append success to the original request"
    );
    assert!(
        !original_request
            .iter()
            .any(|item| item.0["name"] == "finalize"),
        "cancelled call cannot yield a typed final result"
    );
}

#[derive(Default)]
struct CancelProbeCell {
    started: Notify,
    dropped: Notify,
    drops: std::sync::atomic::AtomicUsize,
}

impl CancelProbeCell {
    async fn wait_started(&self) {
        self.started.notified().await;
    }

    async fn wait_dropped(&self) {
        self.dropped.notified().await;
    }
}

struct CancelDrop<'a>(&'a CancelProbeCell);

struct SharedCancelProbe(Arc<CancelProbeCell>);

impl Drop for CancelDrop<'_> {
    fn drop(&mut self) {
        self.0
            .drops
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.dropped.notify_one();
    }
}

#[async_trait]
impl CellJob for CancelProbeCell {
    async fn run(
        &self,
        _input: CellInput,
        _context: CallContext,
    ) -> Result<CellOutput, ProviderError> {
        self.started.notify_one();
        let _drop = CancelDrop(self);
        std::future::pending().await
    }
}

#[async_trait]
impl CellJob for SharedCancelProbe {
    async fn run(
        &self,
        input: CellInput,
        context: CallContext,
    ) -> Result<CellOutput, ProviderError> {
        self.0.run(input, context).await
    }
}

fn assert_request_contains(request: &ResponsesRequest, expected: &str) {
    assert!(
        request.input.iter().any(|item| {
            item.0["type"] == "message" && item.0["content"].to_string().contains(expected)
        }),
        "request did not include envelope {expected:?}"
    );
}

fn assert_request_lacks(request: &ResponsesRequest, unexpected: &str) {
    assert!(
        !request.input.iter().any(|item| {
            item.0["type"] == "message" && item.0["content"].to_string().contains(unexpected)
        }),
        "request unexpectedly contained envelope {unexpected:?}"
    );
}

fn assert_custom_cell_tool(request: &ResponsesRequest) {
    let tool = request
        .tools
        .iter()
        .find(|tool| tool["name"] == "cell")
        .expect("request has no cell tool schema");
    assert_eq!(tool["type"], "custom");
    assert_eq!(tool["format"], json!({"type":"text"}));
    assert_eq!(tool["async"], true);
    assert!(
        tool.get("strict").is_none(),
        "custom tools have no strict flag"
    );
    assert!(
        tool.get("parameters").is_none(),
        "custom tools have no JSON parameters"
    );
}

fn assert_tool_strict(request: &ResponsesRequest, name: &str) {
    let tool = request
        .tools
        .iter()
        .find(|tool| tool["name"] == name)
        .unwrap_or_else(|| panic!("request has no {name:?} tool schema"));
    assert_eq!(tool["strict"], json!(true), "{name} strict flag");
}

fn stored_cell_output_matches(item: &Item, expected: &CellOutput) -> bool {
    let Some(encoded) = item.0["output"].as_str() else {
        return false;
    };
    serde_json::from_str::<Value>(encoded)
        .is_ok_and(|output| output == serde_json::to_value(expected).unwrap())
}
