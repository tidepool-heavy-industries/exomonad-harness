use crate::{
    agents::{is_agent_verb, verb_tool_schemas},
    hooks::{BeforeRequestResult, RequestPlanView},
    model::{AgentPath, CallId, OperationId},
};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod activation;
pub use crate::turn::InvocationAdmission;
pub use activation::{
    InvocationAdmissionError, InvocationRole, InvocationState, InvocationTerminal,
    PendingInvocation, RequestActivation,
};

mod failure;
pub use failure::{MetadataOmission, ToolFailure};

/// A visible edit candidate tied to the exact durable hook selection.
/// Store qualifies the candidate before it can enter a prepared request.
#[derive(Clone)]
pub struct ModelVisibleItemCandidate {
    pub(crate) item: crate::item::Item,
    pub(crate) result_event: i64,
    pub(crate) annotation_event: i64,
}

/// An explicit choice of the Store's retained projection policy. The identity
/// check keeps one provider's output history from selecting another Store's rows.
pub struct RetainedModelOutputs<'a>(pub(crate) &'a crate::store::Store);

impl crate::store::Store {
    pub fn retained_model_outputs(&self) -> RetainedModelOutputs<'_> {
        RetainedModelOutputs(self)
    }
}

/// Maximum number of progress events retained while a provider call runs.
/// When full, the scheduler drops the newest event rather than blocking work.
pub const JOB_PROGRESS_CAPACITY: usize = 64;

/// Host policy pinned to the issuing tool installation and operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolScheduling {
    #[default]
    Async,
    BeforeNextInference,
}

/// Stable public identifier for asynchronous provider work.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct JobHandle(pub String);

/// Per-call metadata supplied by the harness. Progress is deliberately
/// out-of-band: it is never appended to the model-visible item list.
#[derive(Clone, Debug)]
pub struct CallContext {
    pub handle: JobHandle,
    /// Exact scheduler operation. Detached direct-provider probes have none.
    pub operation: Option<OperationId>,
    pub call_id: CallId,
    pub agent: AgentPath,
    /// Durable request that emitted this call, when dispatched by Engine.
    pub request: Option<crate::model::RequestId>,
    /// Cooperative cancellation signal. External work remains owned by its
    /// CancellationOwner until that owner confirms cleanup.
    pub cancel: CancellationToken,
    /// Scheduler-issued read-only request intent. Direct legacy contexts have
    /// none; the token alone supplies Unknown attribution.
    pub cancellation_intent: Option<crate::turn::CancellationIntentObservation>,
    /// Scheduler-created job authority. Providers cannot supply its identity.
    pub verbs: crate::agents::JobVerbs,
    /// Bounded, best-effort out-of-band progress; a full queue rejects sends.
    pub progress: mpsc::Sender<Value>,
    /// Store-issued prefix lease for this exact synchronous invocation. Async
    /// calls and detached probes never receive editing authority.
    pub context: Option<crate::context::ContextSnapshot>,
    /// Exact invocation-local publication metadata, available even if the
    /// native owner's terminal precedes the ordinary provider waiter.
    pub completion: InvocationCompletionAuthority,
    /// Exact request-scoped scheduler admission. Detached probes have none.
    pub invocations: Option<InvocationAdmission>,
}

/// The exact invocation owner supplies immutable publication metadata after
/// native settlement. Projection must not wait for the provider future or Store.
pub trait InvocationCompletionSource: Send + Sync {
    fn completion(&self, output: crate::turn::JobOutput) -> Option<ProviderCompletion>;
}

#[derive(Clone)]
pub struct InvocationCompletionAuthority {
    operation: Option<OperationId>,
    source: Arc<OnceLock<Arc<dyn InvocationCompletionSource>>>,
}

impl std::fmt::Debug for InvocationCompletionAuthority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InvocationCompletionAuthority")
            .field("operation", &self.operation)
            .field("registered", &self.source.get().is_some())
            .finish()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CompletionRegistrationError {
    #[error("completion authority belongs to another operation")]
    ForeignOperation,
    #[error("completion authority already has an invocation owner")]
    AlreadyRegistered,
}

impl InvocationCompletionAuthority {
    pub(crate) fn new(operation: Option<OperationId>) -> Self {
        Self {
            operation,
            source: Arc::new(OnceLock::new()),
        }
    }

    pub fn register(
        &self,
        operation: &OperationId,
        source: Arc<dyn InvocationCompletionSource>,
    ) -> Result<(), CompletionRegistrationError> {
        if self.operation.as_ref() != Some(operation) {
            return Err(CompletionRegistrationError::ForeignOperation);
        }
        self.source
            .set(source)
            .map_err(|_| CompletionRegistrationError::AlreadyRegistered)
    }

    pub(crate) fn project(&self, output: crate::turn::JobOutput) -> Option<ProviderCompletion> {
        self.source.get()?.completion(output)
    }
}

impl CallContext {
    /// Construct a detached context for provider tests and probes which call
    /// a provider directly, outside `JobScheduler`.
    ///
    /// This deliberately grants no agent-operation backend or request
    /// identity: `verbs.origin()` is `None`, and identity-dependent JobVerbs
    /// return typed refusals. Progress uses the same bounded channel policy
    /// as scheduled calls. Production jobs must receive their context from
    /// `JobScheduler`, which alone can mint job identity.
    pub fn detached_for_test(
        handle: JobHandle,
        call_id: CallId,
        agent: AgentPath,
    ) -> (Self, mpsc::Receiver<Value>) {
        let cancel = CancellationToken::new();
        let (progress, receiver) = mpsc::channel(JOB_PROGRESS_CAPACITY);
        let verbs = crate::agents::JobVerbs::from_scheduler(
            None,
            agent.clone(),
            None,
            cancel.clone(),
            progress.clone(),
        );
        (
            Self {
                handle,
                operation: None,
                call_id,
                agent,
                request: None,
                cancel,
                cancellation_intent: None,
                verbs,
                progress,
                context: None,
                completion: InvocationCompletionAuthority::new(None),
                invocations: None,
            },
            receiver,
        )
    }
}

#[derive(Debug)]
pub enum ProviderError {
    Tool(ToolFailure),
    NonValueTerminal(NonValueTerminal),
    /// The owning host permanently closed admission for the next request.
    RequestAdmissionClosed,
}

/// A value-only direct call cannot faithfully return these recorded terminals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NonValueTerminal {
    Cancelled,
    CancelledWithReceipt(Result<Value, ToolFailure>),
    Interrupted,
    CancellationUnconfirmed(String),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tool(failure) => failure.fmt_provider(output),
            Self::RequestAdmissionClosed => write!(output, "host request admission closed"),
            Self::NonValueTerminal(NonValueTerminal::Cancelled) => {
                write!(
                    output,
                    "recorded cancellation requires terminal-aware scheduling"
                )
            }
            Self::NonValueTerminal(NonValueTerminal::CancelledWithReceipt(_)) => {
                write!(
                    output,
                    "recorded cancellation receipt requires terminal-aware scheduling"
                )
            }
            Self::NonValueTerminal(NonValueTerminal::Interrupted) => {
                write!(
                    output,
                    "recorded interruption requires terminal-aware scheduling"
                )
            }
            Self::NonValueTerminal(NonValueTerminal::CancellationUnconfirmed(detail)) => {
                write!(
                    output,
                    "recorded unconfirmed cancellation requires terminal-aware scheduling: {detail}"
                )
            }
        }
    }
}

impl std::error::Error for ProviderError {}

impl ProviderError {
    pub fn into_tool_failure(self) -> ToolFailure {
        match self {
            Self::Tool(failure) => failure.with_tool_prefix(),
            error @ (Self::NonValueTerminal(_) | Self::RequestAdmissionClosed) => {
                error.to_string().into()
            }
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct WaitReplayBarrier {
    pub(crate) before: Vec<OperationId>,
    pub(crate) after: Vec<OperationId>,
}

impl WaitReplayBarrier {
    pub(crate) fn is_empty(&self) -> bool {
        self.before.is_empty() && self.after.is_empty()
    }
}

/// Exact retained terminal output. Only the replay owner can attach a sealed
/// builtin continuation; ordinary providers can supply terminal output alone.
#[derive(Debug)]
pub struct RetainedOutput {
    output: crate::turn::JobOutput,
    wait_operation: Option<OperationId>,
    continuation: Option<crate::store::RecordedWaitContinuation>,
    wait_barrier: WaitReplayBarrier,
    wait_commit: Option<crate::replay::ReplayWaitCommit>,
}

impl RetainedOutput {
    pub fn terminal(output: crate::turn::JobOutput) -> Self {
        Self {
            output,
            wait_operation: None,
            continuation: None,
            wait_barrier: WaitReplayBarrier::default(),
            wait_commit: None,
        }
    }

    pub fn output(&self) -> &crate::turn::JobOutput {
        &self.output
    }

    pub(crate) fn recorded_wait(
        operation: OperationId,
        output: crate::turn::JobOutput,
        continuation: Option<crate::store::RecordedWaitContinuation>,
        wait_barrier: WaitReplayBarrier,
        wait_commit: crate::replay::ReplayWaitCommit,
    ) -> Self {
        Self {
            output,
            wait_operation: Some(operation),
            continuation,
            wait_barrier,
            wait_commit: Some(wait_commit),
        }
    }

    pub(crate) fn into_parts(
        self,
        operation: &OperationId,
    ) -> Result<
        (
            crate::turn::JobOutput,
            Option<crate::store::RecordedWaitContinuation>,
            WaitReplayBarrier,
            Option<crate::replay::ReplayWaitCommit>,
        ),
        ProviderError,
    > {
        if self
            .wait_operation
            .as_ref()
            .is_some_and(|expected| expected != operation)
        {
            return Err(ProviderError::Tool(
                "retained builtin output belongs to another operation".into(),
            ));
        }
        Ok((
            self.output,
            self.continuation,
            self.wait_barrier,
            self.wait_commit,
        ))
    }
}

/// Evidence from the owner of work that can outlive the provider future.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum CancellationAcknowledgment {
    Stopped,
    /// Cancellation stopped unfinished work; the receipt describes its actual prefix.
    StoppedWithReceipt(Result<Value, ToolFailure>),
    /// The owner observed the operation's terminal result before cancellation won.
    Completed(Result<Value, ToolFailure>),
    Unconfirmed(ToolFailure),
}

/// Intent forwarded by the cleanup/request owner, not proof of a native winner.
/// A boundary with only a boolean signal must retain Unknown attribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancellationCause {
    DeliveredInput,
    ProviderFailureCleanup,
    RoundFailureCleanup,
    ExplicitCancellation,
    Retirement,
    Unknown,
}

#[async_trait]
pub trait CancellationOwner: Send + Sync {
    /// Inspect this exact native operation. This must not signal cancellation,
    /// acknowledge completion, or wait for work. Unsupported owners stay unknown.
    fn observe_operation(
        &self,
        _operation: &OperationId,
        _handle: &JobHandle,
    ) -> crate::operation_observation::NativeOperationObservation {
        Default::default()
    }

    /// Choose who owns the cancellation observation's lifetime. OwnerSettlement
    /// requires an independently retained terminal or owner-loss outcome and
    /// idempotent cancellation of the exact operation. Dropping this observer
    /// must not stop that owner or discard its eventual cleanup evidence.
    fn cancellation_wait(&self) -> CancellationWait {
        CancellationWait::ProviderGrace
    }

    /// Stop or reconcile the exact admitted operation. A signal alone is not Stopped.
    async fn cancel(
        &self,
        operation: &OperationId,
        handle: &JobHandle,
        cause: CancellationCause,
    ) -> CancellationAcknowledgment;
}

/// A provider observer may need a scheduler safeguard; supervised work already
/// has a lifecycle owner whose terminal includes cleanup and owner loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancellationWait {
    ProviderGrace,
    OwnerSettlement,
}

/// Draft disposition belongs to the complete invocation, never streamed output.
#[derive(Clone, Debug, PartialEq)]
pub enum ContextDisposition {
    Unedited,
    /// A context-authorized owner completed without its publication metadata.
    /// The terminal is retained, but staged state and children must be aborted.
    Unavailable,
    Draft(crate::context::ContextDraft),
    Transaction(crate::context::ContextTransactionDraft),
    /// A staged candidate whose invocation cannot publish context edits.
    Discarded(crate::context::ContextTransactionDraft),
    Replay(crate::context::ContextCommitEvidence),
}

/// Durable payload interpretation is issued by its completion owner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    #[default]
    LegacyOpaque,
    NativeReceiptV1,
}

/// Exact provider completion, including format and cleanup/context evidence.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderCompletion {
    /// Issued by the completion owner, independently of payload contents.
    pub output_format: OutputFormat,
    pub output: crate::turn::JobOutput,
    pub full_success: bool,
    pub context: ContextDisposition,
    /// Host-issued request-transfer authority, independent of the returned
    /// value and `full_success` context-edit eligibility. A consumed activation
    /// cannot infer again even when transfer intentionally discards edits.
    pub activation_terminal: Option<InvocationTerminal>,
}

impl ProviderCompletion {
    pub fn unedited(result: Result<Value, ToolFailure>) -> Self {
        Self {
            output_format: OutputFormat::LegacyOpaque,
            full_success: result.is_ok(),
            output: crate::turn::JobOutput::Completed(result),
            context: ContextDisposition::Unedited,
            activation_terminal: None,
        }
    }
}

/// A provider owns tool meaning; the harness owns scheduling and history.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Refuse an incompatible retained contract before recovery can reclaim
    /// operations. Inspection and cleanup do not pass through this gate.
    fn validate_resume(&self, _head: &crate::model::RequestId) -> Result<(), ProviderError> {
        Ok(())
    }
    /// Identity retained by this immutable host snapshot. Ordinary providers
    /// have no native request activation and receive no settlement authority.
    fn request_activation(&self) -> Option<RequestActivation> {
        None
    }

    /// Pin role alongside the operation before any sibling may execute.
    fn invocation_role(&self, _name: &str) -> InvocationRole {
        InvocationRole::Domain
    }

    /// Continuation bridges do not hold a scheduler slot while the host runs.
    fn holds_job_capacity(&self) -> bool {
        true
    }

    /// Read-only lookup of an exact retained call. Returning None permits live
    /// dispatch only after the scheduler or builtin owner rechecks cancellation.
    /// A retained cancellation is historical output, not new cleanup authority.
    async fn retained_output(
        &self,
        _name: &str,
        _input: &crate::item::ToolInput,
        _operation: &OperationId,
    ) -> Result<Option<RetainedOutput>, ProviderError> {
        Ok(None)
    }

    /// Select this provider's own retained Store for a whole history cut.
    /// Custom selection uses the item callback instead.
    fn retained_model_outputs(&self) -> Option<RetainedModelOutputs<'_>> {
        None
    }

    /// Optional projection of one durable item for model input. The durable
    /// request is the original issuing request for an authenticated operation
    /// output, even when its occurrence belongs to a successor request. Store
    /// validates any candidate against that exact output occurrence.
    fn model_visible_item(
        &self,
        request: &crate::model::RequestId,
        item: &crate::item::Item,
    ) -> Result<Option<ModelVisibleItemCandidate>, ProviderError> {
        let Some(source) = self.retained_model_outputs() else {
            return Ok(None);
        };
        source
            .0
            .model_output_for_item(request, item)
            .map_err(|error| ProviderError::Tool(error.to_string().into()))
    }

    /// The canonical result is durable, before ordinary history publication.
    /// This notification may publish a presentation; it grants no cleanup or
    /// execution authority and applies to every terminal kind.
    async fn output_retained(&self, _operation: &OperationId) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Acknowledge a provider-issued operation after its real terminal output is durable.
    /// Engine-owned waits settle without a provider completion notification.
    /// Recovery can repeat this notification; implementations must be idempotent.
    /// Failure leaves the retained output intact and never re-executes the call.
    async fn output_committed(&self, _operation: &OperationId) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Abort the unpublished editing boundary after retaining its terminal.
    /// Hosts discard deferred children and staged state without rerunning work.
    /// Recovery may repeat this exact operation notification.
    async fn output_aborted(&self, _operation: &OperationId) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Execution policy supplied by the host, independent of transport projection.
    fn tool_scheduling(&self, _name: &str) -> ToolScheduling {
        ToolScheduling::Async
    }

    /// Replay resolves the recorded operation policy instead of consulting a
    /// later installation. Ordinary providers use their immutable host policy.
    fn operation_scheduling(
        &self,
        _name: &str,
        _operation: &OperationId,
        declared: ToolScheduling,
    ) -> Result<ToolScheduling, ProviderError> {
        Ok(declared)
    }

    /// An installed host contract may specialize the transport default.
    fn tool_encoding_profile(&self) -> Option<crate::transport::ToolEncodingProfile> {
        None
    }

    /// Replay selects the contract of the issuing request, not the current route.
    fn operation_encoding_profile(
        &self,
        _operation: &OperationId,
        route: crate::transport::ToolEncodingProfile,
    ) -> Result<crate::transport::ToolEncodingProfile, ProviderError> {
        Ok(self.tool_encoding_profile().unwrap_or(route))
    }

    /// Resolve execution from the exact issuing declaration without editing wire items.
    fn operation_execution(
        &self,
        _operation: &OperationId,
        call: &crate::item::ToolCall,
        profile: crate::transport::ToolEncodingProfile,
    ) -> Result<crate::item::ToolExecution, ProviderError> {
        if profile == crate::transport::ToolEncodingProfile::Native {
            Ok(call.execution)
        } else {
            Err(ProviderError::Tool(
                "provider has no installed tool encoding".into(),
            ))
        }
    }
    async fn request_snapshot_with_encoding(
        &self,
        profile: crate::transport::ToolEncodingProfile,
    ) -> Result<Option<Arc<dyn Provider>>, ProviderError> {
        if profile == crate::transport::ToolEncodingProfile::Native {
            self.request_snapshot().await
        } else {
            Err(ProviderError::Tool(
                "provider has no installed tool encoding".into(),
            ))
        }
    }

    /// Pin the tool surface for the route and model that will receive it.
    async fn request_snapshot_for_model(
        &self,
        route: crate::transport::ResponsesRoute,
        _model: &str,
    ) -> Result<Option<Arc<dyn Provider>>, ProviderError> {
        self.request_snapshot_with_encoding(route.tool_encoding_profile())
            .await
    }

    fn tool_surface_evidence(&self) -> Option<Value> {
        self.tool_surface_version()
            .map(|version| serde_json::json!({"version":version}))
    }

    /// A stable view retained for an entire model request, including its later
    /// tool calls. Reloadable providers return an immutable snapshot here.
    async fn request_snapshot(
        &self,
    ) -> Result<Option<std::sync::Arc<dyn Provider>>, ProviderError> {
        Ok(None)
    }

    /// Exact instructions retained by this issued request snapshot. None uses
    /// EngineConfig's immutable fallback for generic providers.
    fn request_instructions(&self) -> Option<&str> {
        None
    }

    /// None means all work is owned by the call future and stops when it drops.
    /// Providers dispatching external work must supply its cancellation owner.
    fn cancellation_owner(&self) -> Option<std::sync::Arc<dyn CancellationOwner>> {
        None
    }

    /// Immutable host surface version retained with the issuing request.
    fn tool_surface_version(&self) -> Option<&str> {
        None
    }

    /// Validate a call before the Engine interprets any reserved operation.
    fn validate_call(
        &self,
        _name: &str,
        _kind: crate::item::ToolKind,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Optional runtime backend used by the scheduler to construct the
    /// call-scoped `JobVerbs`. Defaults to no job-side agent operations.
    fn job_agent_service(&self) -> Option<std::sync::Arc<dyn crate::agents::AgentToolService>> {
        None
    }

    /// Invoked once before an Engine transport attempt. Default is pass-through.
    async fn before_request(&self, _plan: &RequestPlanView<'_>) -> BeforeRequestResult {
        BeforeRequestResult::default()
    }

    /// Opt in on the issuing request snapshot. Disabled hooks never build a future.
    fn has_after_turn(&self) -> bool {
        false
    }

    /// Run once on live completion, after synchronous tools and before the
    /// next inference or final return. Recovery never replays this callback.
    /// Observe cancellation and settle owned work before returning. Handle
    /// isolated policy failures locally; return Err if continuation is unsafe.
    async fn after_turn(
        &self,
        _turn: crate::hooks::CompletedTurn<'_>,
        _cancellation: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn call(&self, name: &str, args: Value) -> Result<Value, ProviderError>;
    /// Context-aware entry point. Existing providers remain source-compatible;
    /// providers which emit progress may override this method.
    async fn call_with_context(
        &self,
        name: &str,
        args: Value,
        _context: CallContext,
    ) -> Result<Value, ProviderError> {
        self.call(name, args).await
    }

    /// Whole-invocation completion, returned before Store settlement. Hosts
    /// overriding this method must never await their own output acknowledgment.
    async fn complete_call(
        &self,
        name: &str,
        input: crate::item::ToolInput,
        context: CallContext,
    ) -> ProviderCompletion {
        let result = match input {
            crate::item::ToolInput::InvalidFunction { reason, .. } => {
                Err(ProviderError::Tool(reason.to_string().into()))
            }
            crate::item::ToolInput::Function(args) if is_harness_tool(name) => {
                self.call_agent_verb(name, args, context).await
            }
            crate::item::ToolInput::Function(args) => {
                self.call_with_context(name, args, context).await
            }
            crate::item::ToolInput::Custom(raw) => {
                self.call_custom_with_context(name, raw, context).await
            }
        };
        ProviderCompletion::unedited(result.map_err(ProviderError::into_tool_failure))
    }

    /// Invoke a freeform custom tool. The input is not JSON: callers must
    /// preserve its exact text rather than parsing or re-serializing it.
    /// Custom calls deliberately do not enter the function-only agent-verb
    /// path in `JobScheduler`.
    async fn call_custom_with_context(
        &self,
        name: &str,
        _input: String,
        _context: CallContext,
    ) -> Result<Value, ProviderError> {
        Err(ProviderError::Tool(
            format!("custom tool `{name}` is not supported by this provider").into(),
        ))
    }

    /// Runtime hook for crate-provided agent verbs. A provider integrating
    /// durable sessions should route this to `dispatch_agent_verb`.
    async fn call_agent_verb(
        &self,
        name: &str,
        _args: Value,
        _context: CallContext,
    ) -> Result<Value, ProviderError> {
        Err(ProviderError::Tool(
            format!("agent verb `{name}` has no AgentToolService runtime").into(),
        ))
    }

    /// Complete stable model tool list (harness verbs plus provider-owned
    /// tools). The provider's existing `tools` method remains unchanged.
    fn all_tools(&self) -> Vec<Value> {
        let mut tools = verb_tool_schemas();
        tools.extend(self.tools());
        for tool in &mut tools {
            if let Some(object) = tool.as_object_mut() {
                let is_wait_agent =
                    object.get("name").and_then(Value::as_str) == Some("wait_agent");
                if is_wait_agent {
                    object.remove("async");
                } else {
                    let name = object.get("name").and_then(Value::as_str).unwrap_or("");
                    let asynchronous = self.tool_scheduling(name) == ToolScheduling::Async;
                    object.insert("async".to_owned(), Value::Bool(asynchronous));
                }
            }
        }
        tools
    }

    /// Immutable advertised input for one request; pinned providers share it.
    fn tool_manifest(
        &self,
        _route: crate::transport::ResponsesRoute,
    ) -> crate::transport::ToolManifest {
        self.all_tools().into()
    }

    fn tools(&self) -> Vec<Value>;
}

pub fn is_harness_tool(name: &str) -> bool {
    is_agent_verb(name)
}
