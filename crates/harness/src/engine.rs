//! Single-agent, stateless Responses request loop.
//!
//! Each model request receives the full accumulated item history. Function
//! calls are started immediately. Synchronous calls settle before another
//! model request; asynchronous calls keep their original identities until settled.

mod embedded_round;
mod output;
pub use embedded_round::{
    EmbeddedRoundFailure, EmbeddedRoundReadiness, EmbeddedRoundSelection, EmbeddedRoundSettlement,
    EmbeddedRoundWait, EmbeddedRounds, InferenceObligation, RetainedFollowup, RoundAssessment,
    RoundCleanup, RoundExecution, RoundFailureSource, RoundFailureSourceRef, RoundFailureStage,
    RoundSecondaryFailure, RoundSecondaryFailureRef, StoreContinuation,
};
#[cfg(test)]
#[path = "engine/prepared_provider_tests.rs"]
mod prepared_provider_tests;
pub use output::{ModelOutput, ModelOutputObserver, ModelOutputUpdate};

use crate::{
    compaction::{
        CompactContext, CompactError, CompactionInput, Compactor, PlainText, Server,
        ServerCompactFuture, ToolName, TypedTurnFuture,
    },
    finalize::{FINALIZE_TOOL_NAME, FinalizeError, FinalizeParser},
    hooks::{CompletedTurn, TurnDisposition},
    item::{Item, ItemHash, ToolCall, ToolExecution, ToolInput, ToolKind},
    mailbox::{DurableMailboxWake, Envelope, MailboxSignal, MessageChannel},
    model::{AgentPath, CallId, ConversationIdentity, Effort, OperationId, RequestId},
    provider::{Provider, ToolScheduling},
    store::{ServerCompactionResponse, Store, StoreError, Usage as StoredUsage},
    transport::{
        Auth, PreparedProviderRequest, PreparedTransportSelection, ResponsesClient,
        ResponsesRequest, ResponsesTurn, TransportError, Usage,
        sse::{OutputChannel, StreamEvent},
    },
    turn::{
        JobError, JobScheduler, WaitAgentResultExact, WaitResumeExact, outputs_in_operation_order,
        wait_agent_and_drain_until_exact,
    },
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    sync::Arc,
};
use thiserror::Error;
use tokio::sync::watch;
use tracing::Instrument;

#[path = "engine/items.rs"]
mod items;

struct HistoryWindow {
    items: Vec<Item>,
    provenance: Vec<(RequestId, ItemHash)>,
    occurrences: Vec<Option<crate::context::Occurrence>>,
    model: Option<String>,
    contract: PreparedTransportSelection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingCompletion {
    BlocksCompletion,
    PreserveForFollowup,
}

#[derive(Default)]
struct SettledCalls {
    operations: Vec<OperationId>,
    requires_observation: bool,
}

impl SettledCalls {
    fn extend(&mut self, other: Self) {
        self.operations.extend(other.operations);
        self.requires_observation |= other.requires_observation;
    }
}

#[derive(Clone, Copy)]
enum WaitSelection {
    AllResults,
    BlockingResults,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingCustody {
    Unstarted,
    Producer,
    Observation,
}

#[derive(Clone)]
struct PendingCall {
    operation: OperationId,
    call_id: CallId,
    claim_request: RequestId,
    wait: Option<WaitKind>,
    tool_kind: ToolKind,
    execution: ToolExecution,
    persist_here_invocation_output: bool,
    custody: PendingCustody,
    foreign: Option<crate::turn::ForeignPublicationObservation>,
    scheduling: ToolScheduling,
    queued: bool,
    completion: PendingCompletion,
}

#[derive(Clone, Debug)]
enum WaitKind {
    Agent,
    Yield {
        deadline: Option<tokio::time::Instant>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolSettlementOwner {
    EngineYield,
    Provider,
}

impl ToolSettlementOwner {
    fn for_invocation(call: &ToolCall) -> Self {
        match call.name.as_str() {
            "yield" => Self::EngineYield,
            _ => Self::Provider,
        }
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum YieldReason {
    ToolResult,
    UserInput,
    WorkerInput,
    Timeout,
    Cancelled,
}

enum DispatchResult {
    NotCall,
    Refused {
        operation: OperationId,
    },
    Registered {
        operation: OperationId,
    },
    Settled {
        operation: OperationId,
        continuation: Option<crate::store::RecordedWaitContinuation>,
        barrier: crate::provider::WaitReplayBarrier,
        commit: Option<crate::replay::ReplayWaitCommit>,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ContextDispositionRecord {
    operation: OperationId,
    requires_context_commit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transaction: Option<crate::context::ContextTransactionDraft>,
}

enum ReplayBarrierStage {
    BeforeWait,
    AfterWait,
}

#[cfg(test)]
#[path = "engine/cancellation_gate_tests.rs"]
mod cancellation_gate_tests;
#[cfg(test)]
#[path = "engine/context_transaction_tests.rs"]
mod context_transaction_tests;
#[cfg(test)]
#[path = "engine/inference_gate_tests.rs"]
mod inference_gate_tests;
#[cfg(test)]
#[path = "engine/recovery_tests.rs"]
mod recovery_tests;
#[cfg(test)]
#[path = "engine/terminal_disposition_tests.rs"]
mod terminal_disposition_tests;

#[cfg(test)]
#[path = "engine/completion_tests.rs"]
mod completion_tests;

#[cfg(test)]
mod embedded_restart_tests;

#[cfg(test)]
#[path = "engine/activation_tests.rs"]
mod activation_tests;
#[cfg(test)]
mod context_restore_tests;
#[cfg(test)]
#[path = "engine/rejection_tests.rs"]
mod rejection_tests;
#[cfg(test)]
#[path = "engine/scheduling_tests.rs"]
mod scheduling_tests;

#[cfg(test)]
#[path = "engine/native_async_boundary_tests.rs"]
mod native_async_boundary_tests;

#[cfg(all(test, target_os = "linux"))]
mod performance_tests;

#[cfg(test)]
#[path = "engine/yield_tests.rs"]
mod yield_tests;

#[cfg(test)]
#[path = "engine/ownership_history_tests.rs"]
mod ownership_history_tests;

#[cfg(test)]
#[path = "engine/reused_call_recovery_tests.rs"]
mod reused_call_recovery_tests;

#[cfg(test)]
#[path = "engine/tool_execution_tests.rs"]
mod tool_execution_tests;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("local request preparation refused for {head_request:?} on {route:?}: {semantics}")]
    RequestPreparationRefused {
        head_request: RequestId,
        route: crate::transport::ResponsesRoute,
        semantics: crate::transport::UnsupportedSemantics,
    },
    #[error("inference is durably blocked: {block:?}")]
    InferenceBlocked {
        block: crate::embedding::InferenceBlock,
    },
    #[error("{primary}; additionally failed to persist the inference block: {persistence}")]
    InferenceBlockPersistence {
        primary: Box<EngineError>,
        persistence: StoreError,
    },
    #[error(transparent)]
    Secondary(EngineSecondaryFailure),
    #[error(transparent)]
    CompletionSettlement(EngineCompletionSettlement),
    #[error(transparent)]
    BlockedAction(EngineBlockedAction),
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// Stream completion is unknown, but every locally admitted outstanding
    /// call was cleaned up and the interruption was durably recorded. The
    /// pending request stays unresolved until deliberate recovery.
    #[error("model request {head_request:?} interrupted: {cause}")]
    InterruptedModelRound {
        head_request: RequestId,
        cause: crate::transport::StreamInterruption,
    },
    #[error("interrupted request lost its embedded agent head fence")]
    InterruptedHeadMismatch,
    /// A provider refused this exact request before starting a response, and
    /// all outstanding call cleanup and failure persistence succeeded.
    #[error("provider rejected request {head_request:?}: {error}")]
    RequestRejected {
        head_request: RequestId,
        error: TransportError,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Job(#[from] JobError),
    #[error("outstanding call cleanup failures: {0:?}")]
    CleanupFailures(Vec<EngineError>),
    #[error("cancellation of operation {operation:?} remains unconfirmed: {detail}")]
    UnconfirmedCancellation {
        operation: OperationId,
        detail: String,
    },
    #[error("rejected request lost its embedded agent head fence")]
    RejectedHeadMismatch,
    #[error("blocking store task failed")]
    StoreTask,
    #[error("engine cancelled")]
    Cancelled { head_request: Option<RequestId> },
    #[error("Responses turn did not contain a terminal assistant answer")]
    MissingFinal,
    #[error(transparent)]
    Finalize(#[from] FinalizeError),
    #[error("typed completion requires exactly one finalize call")]
    InvalidFinalizeCount,
    #[error("invalid restricted tool selection: {0}")]
    InvalidToolSelection(String),
    #[error("invalid before-request injected item")]
    InvalidInjectedItem,
    #[error("call refused by issuing provider: {0}")]
    ProviderCall(#[from] crate::provider::ProviderError),
    #[error("malformed Responses tool call item")]
    InvalidFunctionCall,
    #[error("durable output kind or call id does not match invocation {0}")]
    MismatchedToolOutput(String),
    #[error("request history has no harness-authored configuration_update")]
    MissingEffortPin,
    #[error("a model response contained more than one wait_agent call")]
    MultipleWaitAgents,
    #[error("tool name `yield` is reserved by the engine")]
    ReservedYieldTool,
    #[error("yield requires an object with optional nullable nonnegative finite `until` seconds")]
    InvalidYieldArguments,
    #[error(transparent)]
    Compact(#[from] CompactError),
    #[error("cannot resume a forked wait_agent call before its parent settles it")]
    UnresumableForkedWaitAgent,
    #[error("cannot recover unclaimed tool call {call:?} in request {request:?}")]
    UnclaimedInheritedCall { request: RequestId, call: CallId },
    #[error("recorded provider response is not fully present in request {0:?}")]
    IncompleteRecordedResponse(RequestId),
    #[error("inherited settled call {0} has no durable output item")]
    MissingInheritedOutput(String),
    #[error("completed operation {0:?} has no original invocation")]
    MissingOperationInvocation(OperationId),
    #[error("claim {0} changed during missing-job recovery and could not be reconciled")]
    ClaimRecoveryConflict(String),
    #[error("Here child has no durable snapshot request")]
    MissingHereSnapshot,
    #[error(
        "engine operation failed: {primary}; additionally failed to clean up outstanding calls: {cleanup}"
    )]
    Cleanup {
        primary: Box<EngineError>,
        cleanup: EngineCleanupError,
    },
}

/// A failure after the original action preserves both its cause and stage.
/// Only the Engine owner constructs this composition.
#[derive(Debug, Error)]
#[error("{primary}; additionally {stage:?} failed: {source}")]
pub struct EngineSecondaryFailure {
    primary: Box<EngineError>,
    stage: RoundFailureStage,
    source: Box<EngineError>,
    head_request: Option<RequestId>,
}
impl EngineSecondaryFailure {
    pub fn primary(&self) -> &EngineError {
        &self.primary
    }
    pub fn stage(&self) -> RoundFailureStage {
        self.stage
    }
    pub fn source_error(&self) -> &EngineError {
        &self.source
    }
    pub fn head_request(&self) -> Option<&RequestId> {
        self.head_request.as_ref()
    }
}
impl EngineError {
    fn with_secondary(
        self,
        stage: RoundFailureStage,
        head_request: Option<RequestId>,
        source: EngineError,
    ) -> Self {
        Self::Secondary(EngineSecondaryFailure {
            primary: Box::new(self),
            stage,
            source: Box::new(source),
            head_request,
        })
    }
}

/// Successful execution remains inspectable when a later owner settlement fails.
#[derive(Debug, Error)]
#[error("completed Engine action; {stage:?} failed: {source}")]
pub struct EngineCompletionSettlement {
    completion: Box<EngineCompletion>,
    stage: RoundFailureStage,
    source: Box<EngineError>,
}
impl EngineCompletionSettlement {
    pub fn completion(&self) -> &EngineCompletion {
        &self.completion
    }
    pub fn stage(&self) -> RoundFailureStage {
        self.stage
    }
    pub fn source_error(&self) -> &EngineError {
        &self.source
    }
}
fn retain_post_action_failure(
    result: Result<EngineCompletion, EngineError>,
    stage: RoundFailureStage,
    source: EngineError,
) -> Result<EngineCompletion, EngineError> {
    Err(match result {
        Ok(completion) => EngineError::CompletionSettlement(EngineCompletionSettlement {
            completion: Box::new(completion),
            stage,
            source: Box::new(source),
        }),
        Err(primary) => primary.with_secondary(stage, None, source),
    })
}

/// A successful durable block records an obligation without replacing the
/// action that required it. This is observation, never recovery authority.
#[derive(Debug, Error)]
#[error("{primary}; inference is durably blocked: {block:?}")]
pub struct EngineBlockedAction {
    primary: Box<EngineError>,
    block: crate::embedding::InferenceBlock,
    head_settlement: Option<crate::store::EmbeddedRoundSettlement>,
}
impl EngineBlockedAction {
    pub fn primary(&self) -> &EngineError {
        &self.primary
    }
    pub fn block(&self) -> &crate::embedding::InferenceBlock {
        &self.block
    }
}

/// Cleanup failures preserve their source independently of the action cause.
#[derive(Debug, Error)]
pub enum EngineCleanupError {
    #[error(transparent)]
    Engine(Box<EngineError>),
    #[error("{0}")]
    External(String),
}
impl From<EngineError> for EngineCleanupError {
    fn from(error: EngineError) -> Self {
        Self::Engine(Box::new(error))
    }
}
impl From<String> for EngineCleanupError {
    fn from(detail: String) -> Self {
        Self::External(detail)
    }
}
impl From<&str> for EngineCleanupError {
    fn from(detail: &str) -> Self {
        Self::External(detail.into())
    }
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub instructions: String,
    pub tools: Vec<serde_json::Value>,
    pub model: String,
    pub effort: Effort,
    /// Stable key shared for the conversation's request cache.
    pub session_id: crate::transport::SessionIdentity,
    /// Store branch and job claimant identity.
    pub agent: AgentPath,
}

/// Successful engine result, including the durable transcript through the
/// final model response.
#[derive(Clone, Debug)]
pub struct EngineCompletion {
    pub turn: ResponsesTurn,
    pub transcript: Vec<Item>,
    /// Durable request row whose history was supplied to the final response.
    pub head_request: RequestId,
}

/// Narrow transport seam: production uses `ResponsesClient`; tests can replay
/// recorded turns without credentials or live network access.
#[async_trait::async_trait]
pub trait ResponsesTransport: Send + Sync {
    fn prepare_submission(&self) -> Result<PreparedTransportSelection, TransportError> {
        Ok(PreparedTransportSelection::component(
            self.response_contract()?,
        ))
    }
    /// Exact transport selection, frozen before durable issuance and network dispatch.
    fn response_contract(
        &self,
    ) -> Result<
        (
            crate::transport::ResponsesRoute,
            crate::transport::ResponsesProtocol,
        ),
        TransportError,
    >;

    /// Completion releases the consumed prepared request and any diagnostic
    /// publisher. Diagnostic receipt closure is allowed for component clients;
    /// keeping an active producer after returning is not a settled request.
    async fn create(
        &self,
        request: PreparedProviderRequest,
    ) -> Result<ResponsesTurn, TransportError>;

    /// The same prepared-request/publisher lifetime contract as `create` applies.
    async fn create_streaming(
        &self,
        request: PreparedProviderRequest,
        sink: tokio::sync::mpsc::Sender<StreamEvent>,
    ) -> Result<ResponsesTurn, TransportError> {
        let turn = self.create(request).await?;
        for (index, item) in turn.items.iter().enumerate() {
            let done = crate::transport::sse::CompletedOutputItem::from_complete_response(
                item.clone(),
                index as u64,
            );
            let _ = sink.send(StreamEvent::CompletedItem(done)).await;
        }
        Ok(turn)
    }
}

#[async_trait::async_trait]
impl<A: Auth + Clone + 'static> ResponsesTransport for ResponsesClient<A> {
    fn prepare_submission(&self) -> Result<PreparedTransportSelection, TransportError> {
        Ok(PreparedTransportSelection::native(
            self.admission()?.clone(),
        ))
    }

    fn response_contract(
        &self,
    ) -> Result<
        (
            crate::transport::ResponsesRoute,
            crate::transport::ResponsesProtocol,
        ),
        TransportError,
    > {
        let contract = self.admission()?.contract();
        Ok((contract.route, contract.protocol))
    }
    async fn create(
        &self,
        request: PreparedProviderRequest,
    ) -> Result<ResponsesTurn, TransportError> {
        ResponsesClient::create(self, request).await
    }

    async fn create_streaming(
        &self,
        request: PreparedProviderRequest,
        sink: tokio::sync::mpsc::Sender<StreamEvent>,
    ) -> Result<ResponsesTurn, TransportError> {
        ResponsesClient::create_streaming(self, request, sink).await
    }
}

/// Owns one agent's model loop; clones share durable store and scheduler state.
pub struct Engine<A: Auth, P: Provider, C: ResponsesTransport = ResponsesClient<A>> {
    client: C,
    store: Arc<Store>,
    scheduler: Arc<JobScheduler>,
    provider: Arc<P>,
    config: EngineConfig,
    origin: ConversationIdentity,
    compact_at_input_tokens: Option<u64>,
    bounded_invocation: bool,
    output_observer: Option<Arc<dyn ModelOutputObserver>>,
    prompt_cache_comparison: Option<crate::transport::PromptCacheComparison>,
    compaction_strategy: CompactionStrategy,
    _auth: std::marker::PhantomData<fn() -> A>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompactionStrategy {
    Server,
    PlainText,
}

impl<A: Auth + Clone + 'static, P: Provider + 'static> Engine<A, P, ResponsesClient<A>> {
    pub fn new(
        auth: A,
        store: Arc<Store>,
        scheduler: Arc<JobScheduler>,
        provider: Arc<P>,
        config: EngineConfig,
    ) -> Self {
        Self::with_transport(
            ResponsesClient::new(auth),
            store,
            scheduler,
            provider,
            config,
        )
    }
}

fn parsed_call_id(item: &Item) -> Result<Option<CallId>, EngineError> {
    item.tool_call()
        .map(|call| call.map(|call| call.call_id))
        .map_err(|_| EngineError::InvalidFunctionCall)
}

fn conflicting_call(seen: &[(CallId, Item)], call_id: &CallId, item: &Item) -> bool {
    seen.iter()
        .find(|(seen_id, _)| seen_id == call_id)
        .is_some_and(|(_, previous)| previous.tool_call() != item.tool_call())
}

fn validate_tool_output(call_id: &CallId, kind: ToolKind, item: &Item) -> Result<(), EngineError> {
    let expected = match kind {
        ToolKind::Function => "function_call_output",
        ToolKind::Custom => "custom_tool_call_output",
    };
    if item.0["type"] == expected && item.0["call_id"].as_str() == Some(&call_id.0) {
        Ok(())
    } else {
        Err(EngineError::MismatchedToolOutput(call_id.0.clone()))
    }
}

impl<A: Auth, P: Provider + 'static, C: ResponsesTransport> Engine<A, P, C> {
    /// Alternate transport constructor, primarily for deterministic replay.
    pub fn with_transport(
        client: C,
        store: Arc<Store>,
        scheduler: Arc<JobScheduler>,
        provider: Arc<P>,
        config: EngineConfig,
    ) -> Self {
        let origin = store.standalone_identity(config.agent.clone());
        Self {
            client,
            store,
            scheduler,
            provider,
            config,
            origin,
            compact_at_input_tokens: None,
            bounded_invocation: false,
            output_observer: None,
            prompt_cache_comparison: None,
            compaction_strategy: CompactionStrategy::Server,
            _auth: std::marker::PhantomData,
        }
    }
    /// Compare inference requests with one fixed diagnostic baseline.
    pub fn with_prompt_cache_comparison(
        mut self,
        comparison: crate::transport::PromptCacheComparison,
    ) -> Self {
        self.prompt_cache_comparison = Some(comparison);
        self
    }
    pub fn with_output_observer(mut self, observer: Arc<dyn ModelOutputObserver>) -> Self {
        self.output_observer = Some(observer);
        self
    }
    fn observe_delta(
        &self,
        request: &RequestId,
        item_id: String,
        channel: OutputChannel,
        index: u64,
        text: String,
        tool_name: Option<String>,
    ) {
        if let Some(observer) = &self.output_observer {
            observer.observe(ModelOutput {
                origin: self.origin.clone(),
                request_id: request.clone(),
                update: ModelOutputUpdate::Delta {
                    item_id,
                    channel,
                    index,
                    text,
                    tool_name,
                },
            });
        }
    }
    pub(crate) fn with_origin(mut self, origin: ConversationIdentity) -> Self {
        self.origin = origin;
        self
    }

    fn embedded_identity(&self) -> Option<crate::embedding::HostIdentity> {
        match &self.origin {
            ConversationIdentity::Embedded {
                run,
                actor,
                incarnation,
            } => Some(crate::embedding::HostIdentity {
                run: run.clone(),
                actor: actor.clone(),
                incarnation: incarnation.clone(),
            }),
            ConversationIdentity::Standalone { .. } => None,
        }
    }

    /// Private program-driven profile: no mailbox, sequential cooperative callbacks.
    pub(crate) fn bounded_invocation(mut self) -> Self {
        self.bounded_invocation = true;
        self
    }

    pub(crate) async fn run_invocation(
        &self,
        initial: Vec<Item>,
        result_schema: Option<serde_json::Value>,
    ) -> Result<EngineCompletion, EngineError> {
        let schema = result_schema
            .map(crate::finalize::tool_schema_from_result_schema)
            .transpose()?;
        let (_cancel, cancellation) = watch::channel(false);
        let (_incoming, mut envelopes) = tokio::sync::mpsc::unbounded_channel();
        let span = tracing::debug_span!(target: "harness::runtime_cost", "engine_run",
            actor = %self.config.agent.0, recovering = false, initial_items = initial.len());
        self.run_loop(
            None,
            initial,
            cancellation,
            &mut envelopes,
            false,
            schema.as_ref(),
            false,
        )
        .instrument(span)
        .await
        .into_result()
    }

    /// Opt into explicit server compaction after a turn whose input usage
    /// reaches this threshold. No automatic API compaction is enabled.
    pub fn with_compaction_threshold(mut self, input_tokens: u64) -> Self {
        self.compact_at_input_tokens = (input_tokens > 0).then_some(input_tokens);
        self.compaction_strategy = CompactionStrategy::Server;
        self
    }

    /// Opt into plain-text handoffs at the reported input-token threshold.
    pub fn with_plain_text_compaction(mut self, input_tokens: NonZeroU64) -> Self {
        self.compact_at_input_tokens = Some(input_tokens.get());
        self.compaction_strategy = CompactionStrategy::PlainText;
        self
    }

    /// Run from a durable request head, appending only new items and admitting
    /// persisted mailbox envelopes before each model request. `incoming`
    /// carries standalone direct envelopes as content.
    pub async fn run(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<Envelope>,
    ) -> Result<EngineCompletion, EngineError> {
        self.run_with_finalize(head, new_items, cancellation, incoming, None)
            .await
    }

    /// Run an embedded conversation from Store-backed input. Hints carry only
    /// committed envelope IDs; Store remains the sole content and delivery owner.
    pub async fn run_embedded(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<DurableMailboxWake>,
    ) -> Result<EngineCompletion, EngineError> {
        self.run_with_finalize_mode(head, new_items, cancellation, incoming, None, false)
            .await
    }

    /// Resume an embedded conversation without replaying uncertain jobs.
    pub async fn run_recovering_embedded(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<DurableMailboxWake>,
    ) -> Result<EngineCompletion, EngineError> {
        self.run_with_finalize_mode(head, new_items, cancellation, incoming, None, true)
            .await
    }

    /// Recover after process restart from a durable request head.
    ///
    /// Claims follow the contiguous same-agent-branch ancestry of `head`,
    /// including foreign invocations attached by a Here snapshot. Missing
    /// in-memory jobs are durably interrupted unless settlement already won;
    /// provider calls are never replayed. Recovery also reconciles an unfinished
    /// embedded request. A durable block requires a journaled recovery grant;
    /// this entry point alone grants no authority to continue.
    pub async fn run_recovering(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<Envelope>,
    ) -> Result<EngineCompletion, EngineError> {
        self.run_with_finalize_mode(head, new_items, cancellation, incoming, None, true)
            .await
    }

    /// Require a strict typed `finalize` call instead of an assistant final
    /// message. The call is persisted as an item but never scheduled as a Job.
    pub async fn run_finalized<T: JsonSchema + DeserializeOwned>(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<Envelope>,
    ) -> Result<(EngineCompletion, T), EngineError> {
        let schema = crate::finalize::tool_schema::<T>()?;
        let completion = self
            .run_with_finalize(head, new_items, cancellation, incoming, Some(schema))
            .await?;
        let calls: Vec<_> = completion
            .turn
            .items
            .iter()
            .filter(|item| is_finalize_call(item))
            .collect();
        if calls.len() != 1 {
            return Err(EngineError::InvalidFinalizeCount);
        }
        let reply = FinalizeParser::new().parse_completed(calls[0])?;
        Ok((completion, reply))
    }

    /// Run an agent whose stored contract supplies a strict result schema.
    /// `result_schema` describes the value inside finalize's `result` field.
    /// Unlike `run_finalized<T>`, the result remains in `completion.turn` for
    /// the host to parse and route using its contract.
    pub async fn run_with_reply_schema(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<Envelope>,
        result_schema: serde_json::Value,
    ) -> Result<EngineCompletion, EngineError> {
        let schema = crate::finalize::tool_schema_from_result_schema(result_schema)?;
        self.run_with_finalize(head, new_items, cancellation, incoming, Some(schema))
            .await
    }

    async fn run_with_finalize(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<Envelope>,
        finalize_schema: Option<serde_json::Value>,
    ) -> Result<EngineCompletion, EngineError> {
        self.run_with_finalize_mode(
            head,
            new_items,
            cancellation,
            incoming,
            finalize_schema,
            false,
        )
        .await
    }

    async fn run_with_finalize_mode<I: Into<MailboxSignal> + Send + 'static>(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<I>,
        finalize_schema: Option<serde_json::Value>,
        recovering: bool,
    ) -> Result<EngineCompletion, EngineError> {
        self.run_with_finalize_receipt(
            head,
            new_items,
            cancellation,
            incoming,
            finalize_schema,
            recovering,
        )
        .await?
        .into_result()
    }

    async fn run_with_finalize_receipt<I: Into<MailboxSignal> + Send + 'static>(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<I>,
        finalize_schema: Option<serde_json::Value>,
        recovering: bool,
    ) -> Result<embedded_round::EngineRunReceipt, EngineError> {
        self.run_with_selected_receipt(
            head,
            new_items,
            cancellation,
            incoming,
            finalize_schema,
            recovering,
            None,
        )
        .await
    }

    async fn run_with_selected_receipt<I: Into<MailboxSignal> + Send + 'static>(
        &self,
        head: Option<RequestId>,
        new_items: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        mut incoming: tokio::sync::mpsc::UnboundedReceiver<I>,
        finalize_schema: Option<serde_json::Value>,
        recovering: bool,
        selected: Option<&crate::store::EmbeddedRoundSnapshot>,
    ) -> Result<embedded_round::EngineRunReceipt, EngineError> {
        let selection = self.client.prepare_submission()?;
        self.store.initialize_context_target(
            &self.origin,
            &crate::context::ContextProjectionTarget::for_transport(
                self.config.model.clone(),
                &selection,
            ),
        )?;
        let mut inference_attempt = match self.embedded_identity() {
            Some(identity) => match match selected {
                Some(snapshot) => self
                    .store
                    .begin_selected_embedded_inference(&identity, snapshot),
                None => self
                    .store
                    .begin_embedded_inference(&identity, head.as_ref()),
            } {
                Ok(attempt) => Some(attempt),
                Err(StoreError::InferenceBlocked { block }) => {
                    return Err(EngineError::InferenceBlocked { block });
                }
                Err(error) => return Err(error.into()),
            },
            None => None,
        };
        let recovering = recovering
            || inference_attempt
                .as_ref()
                .is_some_and(|attempt| attempt.recovering);
        let (envelope_tx, mut envelopes) = tokio::sync::mpsc::unbounded_channel();
        if let Some(envelope_id) = selected.and_then(|snapshot| snapshot.first_envelope) {
            envelope_tx
                .send(DurableMailboxWake { envelope_id }.into())
                .expect("newly owned mailbox receiver remains open");
        }
        let keepalive = envelope_tx.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(envelope) = incoming.recv().await {
                if envelope_tx.send(envelope.into()).is_err() {
                    break;
                }
            }
        });
        let span = tracing::debug_span!(target: "harness::runtime_cost", "engine_run",
            actor = %self.config.agent.0, recovering, initial_items = new_items.len());
        let mut current_head = head;
        let mut current_items = new_items;
        let mut recovering = recovering;
        let mut cancellation = cancellation;
        let receipt = loop {
            let mut receipt = self
                .run_loop(
                    current_head,
                    current_items,
                    cancellation.clone(),
                    &mut envelopes,
                    true,
                    finalize_schema.as_ref(),
                    recovering,
                )
                .instrument(span.clone())
                .await;
            if let Some(attempt) = &inference_attempt {
                self.settle_inference_attempt(attempt, &mut receipt);
            }
            let assessment = receipt.assessment();
            let safe = receipt.result.is_err()
                && assessment.execution() != RoundExecution::Cancelled
                && assessment.secondary_failure_stages().is_empty()
                && assessment.store_continuation() == StoreContinuation::NoReopenRequired
                && assessment.cleanup() == RoundCleanup::Confirmed
                && !*cancellation.borrow();
            let Some(attempt) = inference_attempt.as_ref().filter(|_| safe) else {
                break receipt;
            };
            let identity = self
                .embedded_identity()
                .expect("embedded inference attempt");
            let mut granted = match self.store.continue_queued_input(attempt) {
                Ok(granted) => granted,
                Err(source) => {
                    receipt
                        .add_failure(RoundFailureStage::InferenceAttemptSettlement, source.into());
                    break receipt;
                }
            };
            if !granted {
                let block = assessment
                    .inference_obligations()
                    .iter()
                    .find_map(|obligation| match obligation {
                        InferenceObligation::RecoverBlock { block }
                            if matches!(
                                block.reason,
                                crate::embedding::InferenceBlockReason::StreamInterrupted { .. }
                            ) =>
                        {
                            Some(block)
                        }
                        _ => None,
                    });
                let retry = match block
                    .map(|block| self.store.reserve_automatic_retry(&identity, block))
                    .transpose()
                {
                    Ok(retry) => retry.flatten(),
                    Err(source) => {
                        receipt.add_failure(
                            RoundFailureStage::InferenceAttemptSettlement,
                            source.into(),
                        );
                        break receipt;
                    }
                };
                let Some(retry) = retry else {
                    break receipt;
                };
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(u64::from(retry.delay_ms))) => {},
                    _ = cancellation.changed() => {
                        if let Err(source) = self.store.cancel_automatic_retry(&identity, &retry) { receipt.add_failure(RoundFailureStage::InferenceAttemptSettlement, source.into()); }
                        break receipt;
                    }
                }
                if *cancellation.borrow() {
                    if let Err(source) = self.store.cancel_automatic_retry(&identity, &retry) {
                        receipt.add_failure(
                            RoundFailureStage::InferenceAttemptSettlement,
                            source.into(),
                        );
                    }
                    break receipt;
                }
                granted = match self.store.activate_automatic_retry(&identity, &retry) {
                    Ok(granted) => granted,
                    Err(source) => {
                        receipt.add_failure(
                            RoundFailureStage::InferenceAttemptSettlement,
                            source.into(),
                        );
                        break receipt;
                    }
                };
            }
            if !granted {
                break receipt;
            }
            let frontier = match self.store.embedded_round_frontier(&identity) {
                Ok(frontier) => frontier,
                Err(source) => {
                    receipt
                        .add_failure(RoundFailureStage::InferenceAttemptSettlement, source.into());
                    break receipt;
                }
            };
            current_head = frontier.settled_head;
            inference_attempt = match self
                .store
                .begin_embedded_inference(&identity, current_head.as_ref())
            {
                Ok(attempt) => Some(attempt),
                Err(source) => {
                    receipt
                        .add_failure(RoundFailureStage::InferenceAttemptSettlement, source.into());
                    break receipt;
                }
            };
            current_items = Vec::new();
            recovering = true;
        };
        drop(keepalive);
        forwarder.abort();
        Ok(receipt)
    }

    fn settle_inference_attempt(
        &self,
        attempt: &crate::store::InferenceAttempt,
        receipt: &mut embedded_round::EngineRunReceipt,
    ) {
        let assessment = receipt.assessment();
        let released = matches!(
            assessment.cleanup(),
            RoundCleanup::Confirmed | RoundCleanup::ReleasedWithFollowup
        );
        if let Err(EngineError::RequestPreparationRefused {
            head_request,
            route,
            semantics,
        }) = &receipt.result
        {
            if assessment.cleanup() == RoundCleanup::Confirmed
                && assessment.store_continuation() == StoreContinuation::NoReopenRequired
                && assessment.secondary_failure_stages().is_empty()
            {
                let identity = self.embedded_identity().expect("embedded attempt");
                match self.store.block_embedded_inference(
                    &identity,
                    head_request,
                    crate::embedding::InferenceBlockReason::RequestPreparationRefused {
                        route: *route,
                        semantics: *semantics,
                    },
                ) {
                    Ok(block) => receipt
                        .inference
                        .push(InferenceObligation::RecoverBlock { block }),
                    Err(source) => receipt
                        .add_failure(RoundFailureStage::InferenceBlockRecording, source.into()),
                }
            }
        } else if assessment.continuity_refused() {
            let identity = self.embedded_identity().expect("embedded attempt");
            let recording = (|| {
                let frontier = self.store.embedded_round_frontier(&identity)?;
                frontier
                    .pending_head
                    .or(frontier.settled_head)
                    .map(|request| {
                        self.store.block_embedded_inference(
                            &identity,
                            &request,
                            crate::embedding::InferenceBlockReason::ContinuityUnproven,
                        )
                    })
                    .transpose()
            })();
            match recording {
                Ok(Some(block)) => {
                    receipt
                        .inference
                        .push(InferenceObligation::RecoverBlock { block });
                }
                Ok(None) => {}
                Err(source) => {
                    receipt.add_failure(RoundFailureStage::InferenceBlockRecording, source.into());
                }
            }
        } else if released
            && (receipt.result.is_ok() || assessment.execution() == RoundExecution::Cancelled)
        {
            if let Err(source) = self.store.finish_embedded_inference(
                attempt,
                if receipt.result.is_ok() {
                    crate::store::InferenceAttemptDisposition::Completed
                } else {
                    crate::store::InferenceAttemptDisposition::Cancelled
                },
            ) {
                receipt.add_failure(RoundFailureStage::InferenceAttemptSettlement, source.into());
            } else {
                return;
            }
        }
        let assessment = receipt.assessment();
        if !assessment
            .inference_obligations()
            .iter()
            .any(|obligation| matches!(obligation, InferenceObligation::RecoverBlock { .. }))
        {
            // The privately issued attempt remains unsettled. Preserve that
            // responsibility independently of action, cleanup and reopening.
            receipt.inference.push(match receipt.head.clone() {
                Some(request) => InferenceObligation::PreserveUnsettled { request },
                None => InferenceObligation::Reconcile { head: None },
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_loop(
        &self,
        head: Option<RequestId>,
        initial: Vec<Item>,
        cancellation: watch::Receiver<bool>,
        envelopes: &mut tokio::sync::mpsc::UnboundedReceiver<MailboxSignal>,
        admit_inbox: bool,
        finalize_schema: Option<&serde_json::Value>,
        recovering: bool,
    ) -> embedded_round::EngineRunReceipt {
        use embedded_round::{CleanupReceipt, EngineRunReceipt};
        let mut pending = Vec::new();
        let mut recovery_cleanup = Vec::new();
        let mut observed_head = head.clone();
        let mut ordered_cleanup = None;
        let result = self
            .run_loop_inner(
                head,
                initial,
                cancellation,
                envelopes,
                admit_inbox,
                finalize_schema,
                recovering,
                &mut pending,
                &mut recovery_cleanup,
                &mut observed_head,
                &mut ordered_cleanup,
            )
            .await;
        pending.extend(recovery_cleanup);
        let operations = pending.iter().map(|call| call.operation.clone()).collect();
        let retained = pending
            .iter()
            .filter_map(|call| call.foreign.clone())
            .collect();
        let mut receipt = EngineRunReceipt {
            result,
            head: observed_head,
            cleanup: CleanupReceipt::Unobserved,
            secondary: Vec::new(),
            inference: Vec::new(),
            retained,
            head_settlements: Vec::new(),
        };
        if let Some(cleanup) = ordered_cleanup {
            assert!(
                pending.is_empty(),
                "ordered provider cleanup consumes the round's obligations"
            );
            receipt.cleanup = cleanup.receipt;
            receipt.retained = cleanup.retained;
        } else if receipt.result.is_err() {
            match self
                .cancel_pending(&pending, receipt.cleanup_cancellation_intent())
                .await
            {
                Ok(()) => receipt.cleanup = CleanupReceipt::Confirmed,
                Err(source) => {
                    receipt.cleanup = CleanupReceipt::Outstanding(operations);
                    receipt.add_failure(RoundFailureStage::NativeCleanup, source);
                }
            }
        } else {
            receipt.cleanup = if pending.iter().all(|call| {
                call.custody == PendingCustody::Observation
                    && call.completion == PendingCompletion::PreserveForFollowup
                    && call.foreign.is_some()
            }) {
                CleanupReceipt::Confirmed
            } else {
                CleanupReceipt::Outstanding(operations)
            };
        }
        for observation in std::mem::take(&mut receipt.retained) {
            match observation.observe_retained().await {
                Ok(retained) => receipt.retained.push(retained),
                Err(source) => {
                    receipt.retained.push(observation.retain_unconfirmed());
                    receipt.add_failure(RoundFailureStage::FollowupObservation, source.into());
                }
            }
        }
        receipt
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_loop_inner(
        &self,
        head: Option<RequestId>,
        initial: Vec<Item>,
        mut cancellation: watch::Receiver<bool>,
        envelopes: &mut tokio::sync::mpsc::UnboundedReceiver<MailboxSignal>,
        admit_inbox: bool,
        finalize_schema: Option<&serde_json::Value>,
        recovering: bool,
        pending: &mut Vec<PendingCall>,
        recovery_cleanup: &mut Vec<PendingCall>,
        observed_head: &mut Option<RequestId>,
        ordered_cleanup: &mut Option<embedded_round::ConsumedCleanup>,
    ) -> Result<EngineCompletion, EngineError> {
        let settled_head = head.clone();
        {
            let store = self.store.clone();
            let identity = self.origin.clone();
            let model = self.config.model.clone();
            blocking(move || store.initialize_context_model(&identity, &model)).await?;
        }
        let identity = self.embedded_identity();
        let pending_head = if let Some(identity) = &identity {
            let frontier = self.store.embedded_round_frontier(identity)?;
            if frontier.settled_head != head || (!recovering && frontier.pending_head.is_some()) {
                return Err(StoreError::InvalidEmbeddedFrontier.into());
            }
            frontier.pending_head
        } else {
            None
        };
        let resuming = pending_head.is_some();
        let head = pending_head.or(head);
        *observed_head = head.clone();
        if let Some(head) = &head {
            self.provider.validate_resume(head)?;
        }
        let recorded_response = if resuming {
            self.store
                .recorded_response(head.as_ref().expect("pending request"))?
        } else {
            None
        };
        if let Some(response) = &recorded_response {
            let request = head.as_ref().expect("pending request");
            let local = self.store.items(request)?;
            let mut expected = response.items.iter();
            let mut next = expected.next();
            for item in &local {
                if next == Some(item) {
                    next = expected.next();
                }
            }
            if next.is_some() {
                return Err(EngineError::IncompleteRecordedResponse(request.clone()));
            }
        }
        self.await_here_invocation_output(&head, &mut cancellation)
            .await?;
        let inherited_records = match &head {
            Some(head) => self.read_recovery_history(head).await?,
            None => Vec::new(),
        };
        let inherited_history = inherited_records
            .iter()
            .map(|record| record.item.clone())
            .collect::<Vec<_>>();
        let inherited_claims = match &head {
            Some(head) => {
                let store = self.store.clone();
                let request = head.clone();
                let branch = self.config.agent.0.clone();
                let origin = self.origin.clone();
                blocking(move || {
                    let mut claims = store.claims_on_branch_lineage(&request, &branch)?;
                    // Ordinary continuation carries foreign attachments across
                    // its own branch. Previously completed local boundaries
                    // remain represented by history instead of being reattached.
                    if !recovering {
                        claims.retain(|claim| {
                            claim.operation.origin != origin || claim.request == request
                        });
                    }
                    Ok(claims)
                })
                .await?
            }
            None => Vec::new(),
        };
        if resuming {
            for record in &inherited_records {
                // Engine-owned completion is sealed against its exact source
                // occurrence and schema; it has no scheduler operation claim.
                if matches!(
                    record.kind,
                    crate::store::RecoveryItemKind::ValidatedCompletion
                ) {
                    continue;
                }
                let request = &record.source_request;
                if matches!(
                    record.item.0["type"].as_str(),
                    Some("function_call" | "custom_tool_call")
                ) {
                    self.provider
                        .tool_encoding_profile()
                        .unwrap_or(self.client.response_contract()?.0.tool_encoding_profile())
                        .validate_invocation_item(&record.item)?;
                }
                let Some(call) = record
                    .item
                    .tool_call()
                    .map_err(|_| EngineError::InvalidFunctionCall)?
                else {
                    continue;
                };
                if self
                    .store
                    .request(request)?
                    .is_some_and(|row| row.branch != self.config.agent.0)
                {
                    continue;
                }
                if !inherited_claims.iter().any(|claim| {
                    claim.call_id == call.call_id && &claim.operation.request == request
                }) {
                    return Err(EngineError::UnclaimedInheritedCall {
                        request: request.clone(),
                        call: call.call_id,
                    });
                }
            }
        }
        let mut replay_items = Vec::<(OperationId, RequestId)>::new();
        let mut replay_outputs =
            Vec::<(OperationId, crate::turn::JobOutput, ToolKind, RequestId)>::new();
        let mut attachable = Vec::new();
        for claim in inherited_claims {
            let invocation = self
                .store
                .invocation_item(&claim.operation.request, &claim.call_id)?
                .ok_or_else(|| EngineError::MissingOperationInvocation(claim.operation.clone()))?;
            let tool_kind = invocation.input.kind();
            let execution = if ToolSettlementOwner::for_invocation(&invocation)
                == ToolSettlementOwner::EngineYield
            {
                invocation.execution
            } else {
                self.provider.operation_execution(
                    &claim.operation,
                    &invocation,
                    self.client.response_contract()?.0.tool_encoding_profile(),
                )?
            };
            let same_call = |item: &Item| {
                item.tool_call()
                    .ok()
                    .flatten()
                    .is_some_and(|call| call.call_id == claim.call_id)
            };
            let invocation_count = inherited_records
                .iter()
                .filter(|record| {
                    record.source_request == claim.operation.request && same_call(&record.item)
                })
                .count();
            if invocation_count == 0 {
                return Err(EngineError::MissingInheritedOutput(claim.call_id.0.clone()));
            }
            if invocation_count > 1 && claim.state != crate::store::ClaimState::Pending {
                return Err(EngineError::MismatchedToolOutput(claim.call_id.0.clone()));
            }
            // An older async result can arrive after a newer invocation reuses
            // its wire call ID. Only the Store-issued occurrence selects its owner.
            let already_output = inherited_records
                .iter()
                .filter_map(|record| {
                    record
                        .output
                        .as_ref()
                        .filter(|output| output.operation == claim.operation)
                        .map(|output| &output.item)
                })
                .collect::<Vec<_>>();
            for item in &already_output {
                validate_tool_output(&claim.call_id, tool_kind, item)?;
            }
            if !already_output.is_empty() {
                if already_output.len() != 1 {
                    return Err(EngineError::MismatchedToolOutput(claim.call_id.0.clone()));
                }
                let expected = match claim.state {
                    crate::store::ClaimState::Pending => {
                        return Err(EngineError::ClaimRecoveryConflict(claim.call_id.0.clone()));
                    }
                    crate::store::ClaimState::Interrupted => Item::tool_output(
                        &claim.call_id,
                        tool_kind,
                        &crate::turn::JobOutput::Interrupted,
                    ),
                    crate::store::ClaimState::Settled => {
                        self.read_settled_output(&claim.operation, &claim.request)
                            .await?
                    }
                };
                if already_output[0] != &expected {
                    return Err(EngineError::MismatchedToolOutput(claim.call_id.0.clone()));
                }
                if claim.state == crate::store::ClaimState::Settled {
                    self.acknowledge_output(&claim.operation).await?;
                }
                continue;
            }
            if claim.state == crate::store::ClaimState::Settled {
                self.read_settled_output(&claim.operation, &claim.request)
                    .await?;
                self.acknowledge_output(&claim.operation).await?;
                replay_items.push((claim.operation, claim.request));
                continue;
            }
            if claim.state == crate::store::ClaimState::Interrupted {
                replay_items.push((claim.operation, claim.request));
                continue;
            }
            if invocation.name == "yield"
                || (invocation.name == "wait_agent"
                    && self.provider.tool_encoding_profile()
                        != Some(crate::transport::ToolEncodingProfile::FunctionResults))
            {
                return Err(EngineError::UnresumableForkedWaitAgent);
            }
            // Validate every pending job before claiming any of them. The
            // scheduler retains jobs for the lifetime of this shared runtime.
            match self.scheduler.output(&claim.operation).await {
                Ok(_) => {}
                // A pending durable claim with no in-memory job can only be
                // resumed after process loss by replaying the external call,
                // which is unsafe: it may already have had side effects.
                // Persist an interruption before appending its synthetic output;
                // if settlement won the race, recover that durable output instead.
                Err(JobError::UnknownCall) => {
                    self.recover_missing_job(&claim).await?;
                    replay_items.push((claim.operation, claim.request));
                    continue;
                }
                Err(error) => return Err(EngineError::Job(error)),
            }
            attachable.push((claim, tool_kind, execution));
        }
        for (claim, tool_kind, execution) in attachable {
            let issued = self
                .scheduler
                .fork_owned_attachment(&claim.operation, self.origin.clone())
                .await?;
            let completion = if issued.publication.is_some() {
                PendingCompletion::PreserveForFollowup
            } else {
                PendingCompletion::BlocksCompletion
            };
            let attachment = PendingCall {
                operation: claim.operation.clone(),
                call_id: claim.call_id,
                claim_request: claim.request.clone(),
                wait: None,
                tool_kind,
                execution,
                persist_here_invocation_output: false,
                custody: PendingCustody::Observation,
                foreign: issued.publication,
                scheduling: ToolScheduling::Async,
                queued: false,
                completion,
            };
            match issued.settlement {
                Some(output) => {
                    recovery_cleanup.push(attachment);
                    replay_outputs.push((claim.operation, output, tool_kind, claim.request));
                }
                None => pending.push(attachment),
            }
        }
        if let Some(turn) = &recorded_response {
            let finality = match self
                .store
                .provider_response_selection(head.as_ref().expect("pending request"))?
            {
                Some((route, _, crate::store::ProviderResponseState::Completed)) => {
                    Some(route.response_finality())
                }
                Some(_) => None,
                None => Some(crate::transport::ResponseFinality::ExplicitPhase),
            };
            if finality.is_some_and(|profile| is_final(turn, finalize_schema.is_some(), profile))
                && initial.is_empty()
                && !pending
                    .iter()
                    .any(|call| call.completion == PendingCompletion::BlocksCompletion)
                && replay_items.is_empty()
                && replay_outputs.is_empty()
            {
                return Ok(EngineCompletion {
                    turn: turn.clone(),
                    transcript: inherited_history,
                    head_request: head.expect("pending request"),
                });
            }
        }
        let mut previous_usage = match (&head, self.compact_at_input_tokens) {
            (Some(head), Some(_)) => {
                let store = self.store.clone();
                let request = head.clone();
                let branch = self.config.agent.0.clone();
                blocking(move || store.prior_inference_usage(&request, &branch)).await?
            }
            _ => None,
        };
        let direct_inputs = initial
            .iter()
            .filter(|item| !item.is_configuration_update())
            .count();
        let id = RequestId(uuid::Uuid::new_v4().to_string());
        let store = self.store.clone();
        let request = id.clone();
        let branch = self.config.agent.0.clone();
        let parent = head.clone();
        let identity_for_write = identity.clone();
        blocking(move || match identity_for_write {
            Some(identity) => store.write_embedded_request(
                &identity,
                &request,
                parent.as_ref(),
                &initial,
                StoredUsage::default(),
            ),
            None => store.write_request(
                &request,
                parent.as_ref(),
                &branch,
                &initial,
                StoredUsage::default(),
            ),
        })
        .await?;
        *observed_head = Some(id.clone());
        if !inherited_history.iter().any(Item::is_configuration_update) {
            let store = self.store.clone();
            let request = id.clone();
            let initial_effort = self.config.effort;
            blocking(move || store.set_effort(&request, initial_effort)).await?;
        }
        {
            let store = self.store.clone();
            let request = id.clone();
            let agent = self.config.agent.clone();
            blocking(move || store.apply_pending_effort(&agent, &request)).await?;
        }
        for (operation, output, kind, claim_request) in replay_outputs {
            self.persist_output(&operation, kind, &output, &id, &claim_request)
                .await?;
        }
        for (operation, claimant) in replay_items {
            self.publish_operation_output(&id, &operation, &claimant)
                .await?;
        }
        recovery_cleanup.clear();
        let mut parent = id.clone();
        let mut request_tools: Option<(
            (
                crate::transport::ResponsesRoute,
                crate::transport::ToolManifest,
            ),
            crate::transport::ToolManifest,
        )> = None;
        loop {
            if *cancellation.borrow() {
                return Err(EngineError::Cancelled {
                    head_request: Some(parent.clone()),
                });
            }
            if let Err(error) = self
                .settle_synchronous_calls(pending, &parent, &mut cancellation)
                .await
            {
                return Err(error);
            }
            // Only completed inference establishes usage. Consume that fact
            // once, even if a request hook restarts preparation.
            let mut did_compact = false;
            if let Some(usage) = previous_usage.take().filter(|usage| {
                usage
                    .input_tokens
                    .zip(self.compact_at_input_tokens)
                    .is_some_and(|(input, threshold)| input >= threshold)
            }) {
                let history = self.read_model_history_window(&parent).await?;
                if let Some(request) = self
                    .compact_window(
                        &parent,
                        history,
                        pending,
                        &usage,
                        if parent == id { direct_inputs } else { 0 },
                        cancellation.clone(),
                    )
                    .await?
                {
                    did_compact = true;
                    parent = request;
                    *observed_head = Some(parent.clone());
                }
            }
            // Mark fresh mail delivered only on the window that will receive
            // inference. It must never be consumed by a bounded handoff.
            if admit_inbox {
                self.append_unread_envelopes(&parent).await?;
            }
            let request_preparation_started =
                tracing::enabled!(target: "harness::runtime_cost", tracing::Level::DEBUG)
                    .then(std::time::Instant::now);
            let history = self.read_model_history_window(&parent).await?;
            let pinned_effort = history
                .items
                .iter()
                .find_map(Item::configuration_effort)
                .ok_or(EngineError::MissingEffortPin)?;
            let snapshot = tokio::select! {
                result = self.provider.request_snapshot_with_encoding(history.contract.response_contract().0.tool_encoding_profile()) => result,
                changed = cancellation.changed() => {
                    if changed.is_err() || *cancellation.borrow() {
                        return Err(EngineError::Cancelled { head_request: Some(parent.clone()) });
                    }
                    continue;
                }
            };
            let snapshot = match snapshot {
                Ok(snapshot) => snapshot,
                Err(crate::provider::ProviderError::RequestAdmissionClosed) => {
                    return Err(EngineError::Cancelled {
                        head_request: Some(parent.clone()),
                    });
                }
                Err(error) => return Err(error.into()),
            };
            let request_provider: Arc<dyn Provider> =
                snapshot.unwrap_or_else(|| self.provider.clone());
            let route = history.contract.response_contract().0;
            let provider_tools = request_provider.tool_manifest(route);
            if request_tools
                .as_ref()
                .is_none_or(|((selected, previous), _)| {
                    *selected != route || previous != &provider_tools
                })
            {
                let tools = match self.compose_tools(finalize_schema, &provider_tools, route) {
                    Ok(tools) => tools,
                    Err(error) => return Err(error),
                };
                request_tools = Some(((route, provider_tools), tools));
            }
            let request_scheduling = request_tools
                .as_ref()
                .expect("request tools installed")
                .1
                .iter()
                .filter_map(|tool| {
                    tool["name"]
                        .as_str()
                        .map(|name| (name.to_owned(), request_provider.tool_scheduling(name)))
                })
                .collect::<HashMap<_, _>>();
            let contract = history.contract.clone();
            let response_finality = contract.response_contract().0.response_finality();
            let continuing_model = history
                .model
                .clone()
                .unwrap_or_else(|| self.config.model.clone());
            let mut input_occurrences = history.occurrences;
            let mut model_input = history.items;
            let projected = self
                .project_model_history(
                    request_provider.as_ref(),
                    &mut model_input,
                    &mut input_occurrences,
                    Some(&history.provenance),
                    &parent,
                )
                .await?;
            let mut input_hashes = history
                .provenance
                .into_iter()
                .zip(projected)
                .map(|((_, hash), changed)| (!changed).then_some(hash))
                .collect::<Vec<_>>();
            let mut req = ResponsesRequest {
                input: model_input,
                instructions: self
                    .request_instructions(request_provider.as_ref())
                    .to_owned(),
                tools: request_tools
                    .as_ref()
                    .expect("request tools installed")
                    .1
                    .clone(),
                tools_allowed: None,
                model: continuing_model,
                // The request-level field is only the cache-preserving mirror
                // of the first positional update in the exact history sent.
                pinned_effort,
                session_id: self.config.session_id.clone(),
                prompt_cache_comparison: self.prompt_cache_comparison.clone(),
            };
            if let Some(evidence) = request_provider.tool_surface_evidence() {
                let store = self.store.clone();
                let request = parent.clone();
                if let Err(error) =
                    blocking(move || store.record_event(Some(&request), "tool_surface", &evidence))
                        .await
                {
                    return Err(error);
                }
            }
            let plan = crate::hooks::RequestPlanView {
                items: &req.input,
                tools_allowed: &req.tools,
                effort: req.pinned_effort,
            };
            let started = std::time::Instant::now();
            let before_request = tokio::select! {
                result = request_provider.before_request(&plan) => result,
                changed = cancellation.changed() => {
                    if changed.is_err() || *cancellation.borrow() {
                        return Err(EngineError::Cancelled { head_request: Some(parent.clone()) });
                    }
                    continue;
                }
            };
            let event_refs = plan
                .items
                .iter()
                .zip(&input_hashes)
                .map(|(item, hash)| {
                    hash.as_ref().map(|hash| hash.0.clone()).unwrap_or_else(|| {
                        blake3::hash(
                            &serde_json::to_vec(item).expect("Item serialization is infallible"),
                        )
                        .to_hex()
                        .to_string()
                    })
                })
                .collect();
            let selected_tools = match &before_request.decision {
                crate::hooks::BeforeRequestDecision::Send => None,
                crate::hooks::BeforeRequestDecision::SendRestricted { tools_allowed } => {
                    let mut seen = std::collections::HashSet::new();
                    let available = req
                        .tools
                        .iter()
                        .filter_map(|tool| tool.get("name").and_then(serde_json::Value::as_str))
                        .collect::<std::collections::HashSet<_>>();
                    let invalid = tools_allowed.iter().find(|name| {
                        !seen.insert(name.as_str()) || !available.contains(name.as_str())
                    });
                    if let Some(name) = invalid {
                        return Err(EngineError::InvalidToolSelection(name.clone()));
                    }
                    if finalize_schema.is_some() && !seen.contains(FINALIZE_TOOL_NAME) {
                        return Err(EngineError::InvalidToolSelection(
                            "required typed completion tool excluded".into(),
                        ));
                    }
                    Some(tools_allowed.clone())
                }
                crate::hooks::BeforeRequestDecision::Inject {
                    item,
                    tools_allowed,
                } => {
                    let valid = item.0.as_object().is_some_and(|object| {
                        object.len() == 3
                            && object.get("type").and_then(serde_json::Value::as_str)
                                == Some("message")
                            && object.get("role").and_then(serde_json::Value::as_str)
                                == Some("user")
                            && object
                                .get("content")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|content| !content.is_empty())
                    });
                    if !valid {
                        return Err(EngineError::InvalidInjectedItem);
                    }
                    if let Some(names) = tools_allowed {
                        let mut seen = std::collections::HashSet::new();
                        let available = req
                            .tools
                            .iter()
                            .filter_map(|tool| tool.get("name").and_then(serde_json::Value::as_str))
                            .collect::<std::collections::HashSet<_>>();
                        if let Some(name) = names.iter().find(|name| {
                            !seen.insert(name.as_str()) || !available.contains(name.as_str())
                        }) {
                            return Err(EngineError::InvalidToolSelection(name.clone()));
                        }
                        if finalize_schema.is_some() && !seen.contains(FINALIZE_TOOL_NAME) {
                            return Err(EngineError::InvalidToolSelection(
                                "required typed completion tool excluded".into(),
                            ));
                        }
                    }
                    req.input.push(item.clone());
                    input_hashes.push(None);
                    input_occurrences.push(None);
                    tools_allowed.clone()
                }
            };
            req.tools_allowed = selected_tools;
            let decision = crate::store::Decision {
                hook: "before-request".into(),
                event_refs,
                decision: serde_json::to_value(&before_request.decision)
                    .expect("typed hook decision serializes"),
                evidence: before_request
                    .evidence
                    .clone()
                    .unwrap_or(serde_json::Value::Null),
                latency_ms: Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64),
            };
            let store = self.store.clone();
            let decision_request = parent.clone();
            if let Err(error) =
                blocking(move || store.record_decision(Some(&decision_request), &decision)).await
            {
                return Err(error);
            }
            let store = self.store.clone();
            let seal_head = parent.clone();
            let (mut req, provider_request) = match blocking(move || {
                let instructions = store.intern_replay_instructions(&req.instructions)?;
                let route = contract.response_contract().0;
                let prepared = store
                    .prepare_provider_request(
                        &seal_head,
                        &seal_head,
                        req,
                        &input_occurrences,
                        Some(&instructions),
                        contract,
                        crate::store::ProviderRequestPurpose::Inference,
                    )
                    .map_err(|error| match error {
                        crate::store::PrepareProviderError::Transport(
                            TransportError::UnsupportedSemantics(semantics),
                        ) => EngineError::RequestPreparationRefused {
                            head_request: seal_head,
                            route,
                            semantics,
                        },
                        other => EngineError::from(StoreError::from(other)),
                    });
                Ok(prepared.map(|prepared| {
                    let provider_request = prepared.issuer().clone();
                    (prepared, provider_request)
                }))
            })
            .await
            {
                Ok(Ok(sealed)) => sealed,
                Ok(Err(error)) | Err(error) => return Err(error),
            };
            if let Some(started) = request_preparation_started {
                tracing::debug!(target: "harness::runtime_cost", request_id = %parent.0,
                    elapsed_ns = started.elapsed().as_nanos() as u64,
                    input_items = req.request().input.len(), tool_count = req.request().tools.len(),
                    did_compact, "successor request prepared");
            }
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(32);
            // Retain completed calls while the provider is streaming. Their
            // output enters model history after this response, without changing
            // the already-issued request or delaying the host acknowledgment.
            let mut settlements = self.scheduler.operation_settlements();
            let mut retained_in_stream = HashSet::new();
            let mut settlements_open = true;
            if let Err(error) = self
                .retain_pending_outputs(pending, &mut retained_in_stream)
                .await
            {
                return Err(error);
            }
            let mut output_lifetime = output::OutputLifetime {
                observer: self.output_observer.clone(),
                origin: self.origin.clone(),
                request_id: parent.clone(),
            };
            if let Some(observer) = &self.output_observer {
                observer.observe(ModelOutput {
                    origin: self.origin.clone(),
                    request_id: parent.clone(),
                    update: ModelOutputUpdate::Started,
                });
            }
            let mut transport_observation = req
                .take_transport_observation()
                .expect("fresh prepared request receipt");
            let mut create = Box::pin(self.client.create_streaming(req, event_tx));
            let mut turn_call_ids = Vec::<CallId>::new();
            let mut turn_call_items = Vec::<(CallId, Item)>::new();
            let mut inline_refused = Vec::new();
            let mut inline_settled = Vec::<(
                OperationId,
                Option<crate::store::RecordedWaitContinuation>,
                crate::provider::WaitReplayBarrier,
                Option<crate::replay::ReplayWaitCommit>,
            )>::new();
            let mut wait_call = None;
            let mut persisted_items = Vec::<Item>::new();
            let mut event_stream_open = true;
            let mut deferred_dispatch_error = None;
            let turn = loop {
                tokio::select! {
                    settlement = settlements.recv(), if settlements_open => {
                        match settlement {
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                if let Err(error) = self.retain_pending_outputs(pending, &mut retained_in_stream).await {
                                    return Err(error);
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => settlements_open = false,
                        }
                    }
                    result = &mut create => match result {
                        Ok(turn) => break turn,
                        Err(error) => {
                            output_lifetime.stop();
                            // Drop the actual producer before reading its diagnostic
                            // receipt; dropping a Pin<&mut _> is insufficient.
                            drop(create);
                            let retained_tail = self.retain_provider_tail(&provider_request, &parent, &mut event_rx).await;
                            let retained_observation = self.retain_transport_receipt(&parent, &mut transport_observation).await;
                            let state = error.failure_kind().provider_response_state();
                            let store = self.store.clone();
                            let stopped_request = parent.clone();
                            let stopped = blocking(move || store.stop_provider_response(&stopped_request, state)).await;
                            let failure = self.reject_or_cleanup(error, settled_head.as_ref(),
                                &parent, std::mem::take(pending)).await;
                            *ordered_cleanup = Some(embedded_round::ConsumedCleanup {
                                receipt: failure.cleanup, retained: failure.retained,
                            });
                            let mut cause = failure.cause;
                            if let Err(source) = retained_tail {
                                cause = cause.with_secondary(RoundFailureStage::ProviderTailRecording,
                                    Some(parent.clone()), source);
                            }
                            if let Err(source) = retained_observation {
                                cause = cause.with_secondary(RoundFailureStage::ProviderTailRecording,
                                    Some(parent.clone()), source);
                            }
                            if let Err(source) = stopped {
                                cause = cause.with_secondary(RoundFailureStage::ProviderResponseSettlement,
                                    Some(parent.clone()), source);
                            }
                            return Err(cause);
                        }
                    },
                    changed = cancellation.changed() => {
                        if changed.is_err() || *cancellation.borrow() {
                            output_lifetime.stop();
                            drop(create);
                            let retained_tail = self.retain_provider_tail(&provider_request, &parent, &mut event_rx).await;
                            let retained_observation = self.retain_transport_receipt(&parent, &mut transport_observation).await;
                            let store = self.store.clone();
                            let stopped = parent.clone();
                            let stopped = blocking(move || store.stop_provider_response(&stopped, crate::store::ProviderResponseState::Interrupted)).await;
                            let mut cause = EngineError::Cancelled { head_request: Some(parent.clone()) };
                            if let Err(source) = retained_observation {
                                cause = cause.with_secondary(RoundFailureStage::ProviderTailRecording,
                                    Some(parent.clone()), source);
                            }
                            if let Err(source) = retained_tail {
                                cause = cause.with_secondary(RoundFailureStage::ProviderTailRecording,
                                    Some(parent.clone()), source);
                            }
                            if let Err(source) = stopped {
                                cause = cause.with_secondary(RoundFailureStage::ProviderResponseSettlement,
                                    Some(parent.clone()), source);
                            }
                            return Err(cause);
                        }
                    }
                    event = event_rx.recv(), if event_stream_open => {
                        match event {
                            Some(StreamEvent::CompletedItem(done)) => {
                                let (item, inserted) = match self.retain_provider_item(&provider_request, done).await {
                                    Ok(retained) => retained,
                                    Err(error) => return Err(error),
                                };
                                let call_id = match parsed_call_id(&item) {
                                    Ok(call_id) => call_id,
                                    Err(error) => return Err(error),
                                };
                                if let Some(call_id) = call_id {
                                    if turn_call_ids.contains(&call_id) {
                                        if conflicting_call(&turn_call_items, &call_id, &item) {
                                            return Err(EngineError::InvalidFunctionCall);
                                        }
                                        continue;
                                    }
                                }
                                persisted_items.push(item.clone());
                                if !inserted { continue; }
                                // Bounded callbacks are sequential continuations. Finish
                                // receiving the provider round before awaiting one, so
                                // its stream keeps progressing while items are retained.
                                if self.bounded_invocation {
                                    continue;
                                }
                                if deferred_dispatch_error.is_some() {
                                    continue;
                                }
                                if finalize_schema.is_some() && is_finalize_call(&item) {
                                    continue;
                                }
                                let call_item = item.clone();
                                match self.dispatch_with_provider(item, &parent, request_provider.clone(), Some(&request_scheduling), &mut cancellation, pending).await {
                                    Ok(DispatchResult::Registered { operation }) => {
                                        let call = pending.iter().find(|call| call.operation == operation)
                                            .expect("dispatch registered its exact operation").clone();
                                        if !turn_call_ids.contains(&call.call_id) {
                                            if call.wait.is_some() && (wait_call.is_some() || !inline_settled.is_empty()) {
                                                deferred_dispatch_error = Some(EngineError::MultipleWaitAgents);
                                                continue;
                                            }
                                            if call.wait.is_some() { wait_call = Some(call.call_id.clone()); }
                                            turn_call_ids.push(call.call_id.clone());
                                            turn_call_items.push((call.call_id.clone(), call_item));
                                        }
                                    }
                                    Ok(DispatchResult::Settled { operation, continuation, barrier, commit }) => {
                                        if wait_call.is_some() || !inline_settled.is_empty() {
                                            deferred_dispatch_error = Some(EngineError::MultipleWaitAgents);
                                            continue;
                                        }
                                        turn_call_ids.push(operation.call.clone());
                                        turn_call_items.push((operation.call.clone(), call_item));
                                        inline_settled.push((operation, continuation, barrier, commit));
                                    }
                                    Ok(DispatchResult::Refused { operation }) => {
                                        turn_call_ids.push(operation.call.clone());
                                        turn_call_items.push((operation.call.clone(), call_item));
                                        inline_refused.push(operation);
                                    }
                                    Ok(DispatchResult::NotCall) => {}
                                    Err(error) => deferred_dispatch_error = Some(error),
                                }
                            }
                            Some(StreamEvent::Delta {item_id, channel, index, text, tool_name}) => {
                                self.observe_delta(&parent, item_id, channel, index, text, tool_name);
                            }
                            None => event_stream_open = false,
                        }
                    }
                }
            };
            drop(create);
            // Once transport completed, its exact request/response pair is
            // durable even if a subsequent dispatch or output step fails.
            let (turn, replay_event) = {
                let store = self.store.clone();
                let provider_request = provider_request.clone();
                match blocking(move || {
                    let event = store.record_provider_turn(&provider_request, &turn)?;
                    Ok((turn, event))
                })
                .await
                {
                    Ok(turn) => turn,
                    Err(error) => return Err(error),
                }
            };
            // Legacy SQL aggregates retain only known token subtotals. The
            // versioned responses_usage event below owns completeness/raw facts;
            // its absent counters and absent bill must never be inferred here.
            let usage_for_store = StoredUsage {
                input_tokens: i64::try_from(turn.usage.input_tokens.unwrap_or(0))
                    .unwrap_or(i64::MAX),
                output_tokens: i64::try_from(turn.usage.output_tokens.unwrap_or(0))
                    .unwrap_or(i64::MAX),
                cost_micros: 0,
            };
            let store = self.store.clone();
            let request = parent.clone();
            if let Err(error) = blocking(move || store.set_usage(&request, usage_for_store)).await {
                return Err(error);
            }
            #[derive(serde::Serialize)]
            struct ResponseUsage<'a> {
                response_id: &'a str,
                #[serde(flatten)]
                usage: &'a Usage,
            }
            let usage = json!(ResponseUsage {
                response_id: &turn.response_id,
                usage: &turn.usage,
            });
            let store = self.store.clone();
            let request = parent.clone();
            if let Err(error) =
                blocking(move || store.record_event(Some(&request), "responses_usage", &usage))
                    .await
            {
                return Err(error);
            }
            self.retain_transport_receipt(&parent, &mut transport_observation)
                .await?;
            // A completed response can race the buffered final item events.
            while let Ok(event) = event_rx.try_recv() {
                if let StreamEvent::Delta {
                    item_id,
                    channel,
                    index,
                    text,
                    tool_name,
                } = event
                {
                    self.observe_delta(&parent, item_id, channel, index, text, tool_name);
                    continue;
                }
                if let StreamEvent::CompletedItem(done) = event {
                    let (item, _) = match self.retain_provider_item(&provider_request, done).await {
                        Ok(retained) => retained,
                        Err(error) => return Err(error),
                    };
                    let call_id = match parsed_call_id(&item) {
                        Ok(call_id) => call_id,
                        Err(error) => return Err(error),
                    };
                    if let Some(call_id) = call_id {
                        if turn_call_ids.contains(&call_id) {
                            if conflicting_call(&turn_call_items, &call_id, &item) {
                                return Err(EngineError::InvalidFunctionCall);
                            }
                            continue;
                        }
                    }
                    persisted_items.push(item.clone());
                    if self.bounded_invocation {
                        continue;
                    }
                    if deferred_dispatch_error.is_some() {
                        continue;
                    }
                    if finalize_schema.is_some() && is_finalize_call(&item) {
                        continue;
                    }
                    let call_item = item.clone();
                    match self
                        .dispatch_with_provider(
                            item,
                            &parent,
                            request_provider.clone(),
                            Some(&request_scheduling),
                            &mut cancellation,
                            pending,
                        )
                        .await
                    {
                        Ok(DispatchResult::Registered { operation }) => {
                            let call = pending
                                .iter()
                                .find(|call| call.operation == operation)
                                .expect("dispatch registered its exact operation")
                                .clone();
                            if !turn_call_ids.contains(&call.call_id) {
                                if call.wait.is_some()
                                    && (wait_call.is_some() || !inline_settled.is_empty())
                                {
                                    return Err(EngineError::MultipleWaitAgents);
                                }
                                if call.wait.is_some() {
                                    wait_call = Some(call.call_id.clone());
                                }
                                turn_call_ids.push(call.call_id.clone());
                                turn_call_items.push((call.call_id.clone(), call_item));
                            }
                        }
                        Ok(DispatchResult::Settled {
                            operation,
                            continuation,
                            barrier,
                            commit,
                        }) => {
                            if wait_call.is_some() || !inline_settled.is_empty() {
                                return Err(EngineError::MultipleWaitAgents);
                            }
                            turn_call_ids.push(operation.call.clone());
                            turn_call_items.push((operation.call.clone(), call_item));
                            inline_settled.push((operation, continuation, barrier, commit));
                        }
                        Ok(DispatchResult::Refused { operation }) => {
                            turn_call_ids.push(operation.call.clone());
                            turn_call_items.push((operation.call.clone(), call_item));
                            inline_refused.push(operation);
                        }
                        Ok(DispatchResult::NotCall) => {}
                        Err(error) => {
                            return Err(error);
                        }
                    }
                }
            }
            drop(output_lifetime);
            // Some injected transports may only return a turn, without emitting
            // item events. The production client emits every completed item.
            for item in &turn.items {
                if let Some(call_id) = match parsed_call_id(item) {
                    Ok(call_id) => call_id,
                    Err(error) => return Err(error),
                } {
                    if conflicting_call(&turn_call_items, &call_id, item)
                        || (self.bounded_invocation
                            && persisted_items.iter().any(|retained| {
                                parsed_call_id(retained).ok().flatten().as_ref() == Some(&call_id)
                                    && retained != item
                            }))
                    {
                        return Err(EngineError::InvalidFunctionCall);
                    }
                }
                remove_matching_item(&mut persisted_items, item);
                if deferred_dispatch_error.is_some() {
                    continue;
                }
                if item.0["type"] == "function_call" || item.0["type"] == "custom_tool_call" {
                    if finalize_schema.is_some() && is_finalize_call(item) {
                        continue;
                    }
                    let call_id = match parsed_call_id(item) {
                        Ok(Some(call_id)) => call_id,
                        Ok(None) => {
                            return Err(EngineError::InvalidFunctionCall);
                        }
                        Err(error) => return Err(error),
                    };
                    if !turn_call_ids.contains(&call_id) {
                        match self
                            .dispatch_with_provider(
                                item.clone(),
                                &parent,
                                request_provider.clone(),
                                Some(&request_scheduling),
                                &mut cancellation,
                                pending,
                            )
                            .await
                        {
                            Ok(DispatchResult::Registered { operation }) => {
                                let call = pending
                                    .iter()
                                    .find(|call| call.operation == operation)
                                    .expect("dispatch registered its exact operation")
                                    .clone();
                                if call.wait.is_some()
                                    && (wait_call.is_some() || !inline_settled.is_empty())
                                {
                                    return Err(EngineError::MultipleWaitAgents);
                                }
                                if call.wait.is_some() {
                                    wait_call = Some(call_id.clone());
                                }
                                turn_call_ids.push(call_id.clone());
                                turn_call_items.push((call_id.clone(), item.clone()));
                            }
                            Ok(DispatchResult::Settled {
                                operation,
                                continuation,
                                barrier,
                                commit,
                            }) => {
                                if wait_call.is_some() || !inline_settled.is_empty() {
                                    return Err(EngineError::MultipleWaitAgents);
                                }
                                turn_call_ids.push(operation.call.clone());
                                turn_call_items.push((operation.call.clone(), item.clone()));
                                inline_settled.push((operation, continuation, barrier, commit));
                            }
                            Ok(DispatchResult::Refused { operation }) => {
                                turn_call_ids.push(operation.call.clone());
                                turn_call_items.push((operation.call.clone(), item.clone()));
                                inline_refused.push(operation);
                            }
                            Ok(DispatchResult::NotCall) => {
                                return Err(EngineError::InvalidFunctionCall);
                            }
                            Err(error) => {
                                return Err(error);
                            }
                        }
                    }
                }
            }
            if let Some(error) = deferred_dispatch_error {
                return Err(error);
            }
            previous_usage = Some(turn.usage.clone());

            // Typed completion belongs to Engine, not the job scheduler. Seal
            // its validated occurrence before a synchronous context copy needs
            // to distinguish it from unclaimed provider tool calls.
            if let Some(schema) = finalize_schema {
                let calls = turn
                    .items
                    .iter()
                    .filter(|item| is_finalize_call(item))
                    .collect::<Vec<_>>();
                if !calls.is_empty() {
                    if calls.len() != 1 {
                        return Err(EngineError::InvalidFinalizeCount);
                    }
                    let completion =
                        match crate::finalize::ValidatedFinalize::parse(calls[0], schema) {
                            Ok(completion) => completion,
                            Err(error) => {
                                return Err(error.into());
                            }
                        };
                    let store = self.store.clone();
                    let request = parent.clone();
                    if let Err(error) = blocking(move || {
                        store.record_validated_finalize(replay_event, &request, &completion)
                    })
                    .await
                    {
                        return Err(error);
                    }
                }
            }

            for operation in inline_refused {
                self.publish_operation_output(&parent, &operation, &operation.request)
                    .await?;
            }

            // Every response item and original invocation is now durable. Serial
            // calls run in response order, and each terminal is committed before
            // the next call can inspect the canonical prefix.
            let had_sync_calls = pending.iter().any(|call| call.queued);
            let activation_terminal = match self
                .execute_sync_calls(pending, &mut parent, &turn.items, &mut cancellation)
                .await
            {
                Ok(terminal) => terminal,
                Err(error) => return Err(error),
            };
            let disposition = 'settlement: {
                if activation_terminal {
                    // The native request owner already settled this exact
                    // activation. Retain ready output, but leave successor-activation
                    // inbox envelopes for the next owner-issued request snapshot.
                    self.persist_settled(pending, &parent).await?;
                    break 'settlement TurnDisposition::Finish;
                }

                let had_inline_wait = !inline_settled.is_empty();
                for (_, _, barrier, _) in &inline_settled {
                    if let Err(error) = self
                        .await_replay_barrier(
                            barrier,
                            ReplayBarrierStage::BeforeWait,
                            pending,
                            &parent,
                            &mut cancellation,
                        )
                        .await
                    {
                        return Err(error);
                    }
                }

                let mut settled_this_turn = match self.persist_settled(pending, &parent).await {
                    Ok(settled) => settled,
                    Err(error) => return Err(error),
                };

                // Retained builtin output follows every model Item and the ready
                // job drain, matching the live wait boundary's history order.
                for (operation, continuation, barrier, commit) in inline_settled {
                    if commit.is_some() && settled_this_turn.operations != barrier.before {
                        return Err(EngineError::ClaimRecoveryConflict(operation.call.0.clone()));
                    }
                    let item = self
                        .publish_wait_output(&parent, &operation, continuation)
                        .await?;
                    let recorded_wait = commit.is_some();
                    if let Some(commit) = commit {
                        commit.commit(&operation, &item)?;
                    }
                    if let Err(error) = self.acknowledge_output(&operation).await {
                        return Err(error);
                    }
                    if let Err(error) = self
                        .await_replay_barrier(
                            &barrier,
                            ReplayBarrierStage::AfterWait,
                            pending,
                            &parent,
                            &mut cancellation,
                        )
                        .await
                    {
                        return Err(error);
                    }
                    match self.persist_settled(pending, &parent).await {
                        Ok(settled) => {
                            if recorded_wait && settled.operations != barrier.after {
                                return Err(EngineError::ClaimRecoveryConflict(
                                    operation.call.0.clone(),
                                ));
                            }
                            settled_this_turn.extend(settled)
                        }
                        Err(error) => return Err(error),
                    }
                }

                if let Some(wait_call_id) = wait_call {
                    let result = if let Some(call_id) = settled_this_turn.operations.first() {
                        WaitAgentResultExact {
                            call_outputs: Vec::new(),
                            resumed_by: WaitResumeExact::Job(call_id.clone()),
                        }
                    } else {
                        match self
                            .wait_for_resume(
                                pending,
                                envelopes,
                                &mut cancellation,
                                WaitSelection::AllResults,
                            )
                            .await
                        {
                            Ok(result) => result,
                            Err(error) => return Err(error),
                        }
                    };
                    let cancelled = matches!(&result.resumed_by, WaitResumeExact::Cancelled);
                    let wait_operation = OperationId {
                        origin: self.origin.clone(),
                        request: parent.clone(),
                        call: wait_call_id,
                    };
                    if let Err(error) = self
                        .persist_wait_result(
                            pending,
                            &parent,
                            Some(&wait_operation),
                            result,
                            &settled_this_turn.operations,
                            admit_inbox,
                        )
                        .await
                    {
                        return Err(error);
                    }
                    if cancelled {
                        return Err(EngineError::Cancelled {
                            head_request: Some(parent.clone()),
                        });
                    }
                } else if !had_inline_wait
                    && is_final(&turn, finalize_schema.is_some(), response_finality)
                    && pending
                        .iter()
                        .any(|call| call.completion == PendingCompletion::BlocksCompletion)
                    && !settled_this_turn.requires_observation
                {
                    let result = match self
                        .wait_for_resume(
                            pending,
                            envelopes,
                            &mut cancellation,
                            WaitSelection::BlockingResults,
                        )
                        .await
                    {
                        Ok(result) => result,
                        Err(error) => return Err(error),
                    };
                    if matches!(&result.resumed_by, WaitResumeExact::Cancelled) {
                        return Err(EngineError::Cancelled {
                            head_request: Some(parent.clone()),
                        });
                    }
                    if let Err(error) = self
                        .persist_wait_result(pending, &parent, None, result, &[], admit_inbox)
                        .await
                    {
                        return Err(error);
                    }
                } else if !had_inline_wait
                    && !had_sync_calls
                    && !settled_this_turn.requires_observation
                    && is_final(&turn, finalize_schema.is_some(), response_finality)
                    && !pending
                        .iter()
                        .any(|call| call.completion == PendingCompletion::BlocksCompletion)
                {
                    if let Some(schema) = finalize_schema {
                        let calls: Vec<_> = turn
                            .items
                            .iter()
                            .filter(|item| is_finalize_call(item))
                            .collect();
                        if calls.len() != 1 {
                            return Err(EngineError::InvalidFinalizeCount);
                        }
                        FinalizeParser::new().parse_completed_with_result_schema(
                            calls[0],
                            &schema["parameters"]["properties"]["result"],
                        )?;
                    }
                    break 'settlement TurnDisposition::Finish;
                } else if turn_call_ids.is_empty()
                    && pending.is_empty()
                    && !settled_this_turn.requires_observation
                {
                    return Err(EngineError::MissingFinal);
                }
                TurnDisposition::Continue
            };

            if !self.bounded_invocation && request_provider.has_after_turn() {
                // Synchronous calls with async scheduling normally settle at
                // the next inference barrier. The hook observes them too.
                self.settle_synchronous_calls(pending, &parent, &mut cancellation)
                    .await?;
                if *cancellation.borrow() {
                    return Err(EngineError::Cancelled {
                        head_request: Some(parent),
                    });
                }
                request_provider
                    .after_turn(
                        CompletedTurn {
                            origin: &self.origin,
                            request: provider_request.request_id(),
                            items: &turn.items,
                            disposition,
                        },
                        cancellation.clone(),
                    )
                    .await?;
                if *cancellation.borrow() {
                    return Err(EngineError::Cancelled {
                        head_request: Some(parent),
                    });
                }
            }
            if disposition == TurnDisposition::Finish {
                let transcript = self.read_history(&parent).await?;
                return Ok(EngineCompletion {
                    turn,
                    transcript,
                    head_request: parent,
                });
            }

            let next_id = RequestId(uuid::Uuid::new_v4().to_string());
            let store = self.store.clone();
            let branch = self.config.agent.0.clone();
            let parent_for_write = parent.clone();
            let request = next_id.clone();
            let identity = identity.clone();
            if let Err(error) = blocking(move || match identity {
                Some(identity) => store.write_embedded_request(
                    &identity,
                    &request,
                    Some(&parent_for_write),
                    &[],
                    StoredUsage::default(),
                ),
                None => store.write_request(
                    &request,
                    Some(&parent_for_write),
                    &branch,
                    &[],
                    StoredUsage::default(),
                ),
            })
            .await
            {
                return Err(error);
            }
            {
                let store = self.store.clone();
                let agent = self.config.agent.clone();
                let request = next_id.clone();
                if let Err(error) =
                    blocking(move || store.apply_pending_effort(&agent, &request)).await
                {
                    return Err(error);
                }
            }
            parent = next_id;
            *observed_head = Some(parent.clone());
            // Outputs were appended individually as their jobs settled; next
            // iteration sends the full ordered transcript to the model.
        }
    }

    async fn append(&self, id: &RequestId, items: Vec<Item>) -> Result<(), EngineError> {
        self.append_retaining_items(id, items).await.map(drop)
    }

    async fn publish_operation_output(
        &self,
        id: &RequestId,
        operation: &OperationId,
        claimant: &RequestId,
    ) -> Result<(), EngineError> {
        let span = tracing::debug_span!(target: "harness::runtime_cost", "publish_operation_output",
            request_id = %id.0, origin_request_id = %operation.request.0,
            call_id = %operation.call.0, claimant_request_id = %claimant.0);
        async {
            let store = self.store.clone();
            let request = id.clone();
            let operation = operation.clone();
            let claimant = claimant.clone();
            let observing = self.output_observer.is_some();
            let (output, origin) = blocking(move || {
                let output = store.append_operation_output(&operation, &claimant, &request)?;
                let origin = if observing && output.appended {
                    Some(store.request_output_origin(&request)?)
                } else {
                    None
                };
                Ok((output, origin))
            })
            .await?;
            if let (Some(observer), Some(origin)) = (&self.output_observer, origin) {
                observer.observe(ModelOutput {
                    origin,
                    request_id: id.clone(),
                    update: ModelOutputUpdate::Committed {
                        item_id: output.item.0["id"].as_str().map(str::to_owned),
                        hash: output.hash,
                    },
                });
            }
            Ok(())
        }
        .instrument(span)
        .await
    }

    async fn publish_wait_output(
        &self,
        request: &RequestId,
        operation: &OperationId,
        continuation: Option<crate::store::RecordedWaitContinuation>,
    ) -> Result<Item, EngineError> {
        let store = self.store.clone();
        let target = request.clone();
        let call = operation.clone();
        let observing = self.output_observer.is_some();
        let (item, published, origin) = blocking(move || {
            let (item, published) =
                store.append_wait_output(&call, &call.request, &target, continuation)?;
            let origin = if observing {
                Some(store.request_output_origin(&target)?)
            } else {
                None
            };
            Ok((item, published, origin))
        })
        .await?;
        if let (Some(observer), Some(origin)) = (&self.output_observer, origin) {
            for (item, hash) in published {
                observer.observe(ModelOutput {
                    origin: origin.clone(),
                    request_id: request.clone(),
                    update: ModelOutputUpdate::Committed {
                        item_id: item.0["id"].as_str().map(str::to_owned),
                        hash,
                    },
                });
            }
        }
        Ok(item)
    }

    async fn append_retaining_items(
        &self,
        id: &RequestId,
        items: Vec<Item>,
    ) -> Result<Vec<Item>, EngineError> {
        let store = self.store.clone();
        let request = id.clone();
        let observing = self.output_observer.is_some();
        let (items, hashes, origin) = blocking(move || {
            let hashes = store.append_items(&request, &items)?;
            let origin = if observing {
                Some(store.request_output_origin(&request)?)
            } else {
                None
            };
            Ok((items, hashes, origin))
        })
        .await?;
        if let (Some(observer), Some(origin)) = (&self.output_observer, origin) {
            for (item, hash) in items
                .iter()
                .filter(|i| !i.is_configuration_update())
                .zip(hashes)
            {
                observer.observe(ModelOutput {
                    origin: origin.clone(),
                    request_id: id.clone(),
                    update: ModelOutputUpdate::Committed {
                        item_id: item.0["id"].as_str().map(str::to_owned),
                        hash,
                    },
                });
            }
        }
        Ok(items)
    }

    async fn append_unread_envelopes(&self, request: &RequestId) -> Result<(), EngineError> {
        let store = self.store.clone();
        let recipient = self.config.agent.clone();
        let request = request.clone();
        blocking(move || {
            store
                .append_unread_envelopes(&recipient, &request)
                .map(|_| ())
        })
        .await
    }

    /// Turn a missing in-memory job into a durable interruption, unless a
    /// concurrent settlement already won and supplied the actual output.
    async fn recover_missing_job(&self, claim: &crate::store::Claim) -> Result<Item, EngineError> {
        let tool_kind = self
            .store
            .tool_invocation_kind(&claim.operation.request, &claim.call_id)?
            .ok_or_else(|| EngineError::MissingInheritedOutput(claim.call_id.0.clone()))?;
        let store = self.store.clone();
        let call = claim.operation.clone();
        let request = claim.request.clone();
        let interrupted =
            blocking(move || store.interrupt_operation_claim(&call, &request)).await?;
        if interrupted > 0 {
            return Ok(Item::tool_output(
                &claim.call_id,
                tool_kind,
                &crate::turn::JobOutput::Interrupted,
            ));
        }

        // A settlement may race the missing-job check. Never replace its
        // durable output with a synthetic interruption.
        let store = self.store.clone();
        let call = claim.operation.clone();
        let request = claim.request.clone();
        let current = blocking(move || {
            store
                .claims_for_operation(&call)
                .map(|claims| claims.into_iter().find(|c| c.request == request))
        })
        .await?;
        match current {
            Some(current) if current.state == crate::store::ClaimState::Settled => {
                self.read_settled_output(&current.operation, &current.request)
                    .await
            }
            Some(current) if current.state == crate::store::ClaimState::Interrupted => {
                Ok(Item::tool_output(
                    &claim.call_id,
                    tool_kind,
                    &crate::turn::JobOutput::Interrupted,
                ))
            }
            _ => Err(EngineError::ClaimRecoveryConflict(claim.call_id.0.clone())),
        }
    }

    async fn read_settled_output(
        &self,
        operation: &OperationId,
        claimant: &RequestId,
    ) -> Result<Item, EngineError> {
        self.provider.output_retained(operation).await?;
        let store = self.store.clone();
        let operation = operation.clone();
        let call_id = operation.call.0.clone();
        let claimant = claimant.clone();
        blocking(move || store.replay_tool_output_claim(&operation, &claimant))
            .await?
            .map(|recorded| recorded.item)
            .ok_or(EngineError::MissingInheritedOutput(call_id))
    }

    fn request_instructions<'a>(&'a self, provider: &'a dyn Provider) -> &'a str {
        provider
            .request_instructions()
            .unwrap_or(&self.config.instructions)
    }

    async fn snapshot_provider(&self) -> Result<Arc<dyn Provider>, EngineError> {
        Ok(self
            .provider
            .request_snapshot_with_encoding(
                self.client.response_contract()?.0.tool_encoding_profile(),
            )
            .await?
            .unwrap_or_else(|| self.provider.clone()))
    }

    fn compose_tools(
        &self,
        finalize_schema: Option<&serde_json::Value>,
        manifest: &crate::transport::ToolManifest,
        route: crate::transport::ResponsesRoute,
    ) -> Result<crate::transport::ToolManifest, EngineError> {
        if self
            .config
            .tools
            .iter()
            .chain(manifest.iter())
            .any(|tool| tool["name"] == "yield")
        {
            return Err(EngineError::ReservedYieldTool);
        }
        if self.config.tools.is_empty()
            && finalize_schema.is_none()
            && !manifest.has_duplicate_names()
            && self.embedded_identity().is_none()
        {
            return Ok(manifest.clone());
        }
        let mut tools = self.config.tools.clone();
        if let Some(schema) = finalize_schema {
            // Typed completion owns this name for this run. A caller may have
            // supplied a non-strict or differently-shaped finalize tool;
            // advertising both would make the reply contract ambiguous.
            tools.retain(|tool| {
                tool.get("name").and_then(serde_json::Value::as_str) != Some(FINALIZE_TOOL_NAME)
            });
            tools.push(schema.clone());
        }
        for tool in manifest.iter() {
            let name = tool.get("name").and_then(serde_json::Value::as_str);
            if name.is_none_or(|name| {
                !tools.iter().any(|existing| {
                    existing.get("name").and_then(serde_json::Value::as_str) == Some(name)
                })
            }) {
                tools.push(tool.clone());
            }
        }
        if self.embedded_identity().is_some() {
            tools.push(yield_tool_schema(route));
        }
        Ok(tools.into())
    }

    #[cfg(test)]
    async fn dispatch_completed_item(
        &self,
        item: Item,
        request: &RequestId,
        pending: &mut Vec<PendingCall>,
    ) -> Result<DispatchResult, EngineError> {
        if item.0["type"] != "function_call" && item.0["type"] != "custom_tool_call" {
            return Ok(DispatchResult::NotCall);
        }
        let (_cancel, mut cancellation) = watch::channel(false);
        self.dispatch_with_provider(
            item,
            request,
            self.provider.clone(),
            None,
            &mut cancellation,
            pending,
        )
        .await
    }

    async fn dispatch_with_provider(
        &self,
        item: Item,
        request: &RequestId,
        provider: Arc<dyn Provider>,
        scheduling: Option<&HashMap<String, ToolScheduling>>,
        cancellation: &mut watch::Receiver<bool>,
        pending: &mut Vec<PendingCall>,
    ) -> Result<DispatchResult, EngineError> {
        if item.0["type"] != "function_call" && item.0["type"] != "custom_tool_call" {
            return Ok(DispatchResult::NotCall);
        }
        let route_encoding = self.client.response_contract()?.0.tool_encoding_profile();
        route_encoding.validate_invocation_item(&item)?;
        let call = item
            .tool_call()
            .map_err(|_| EngineError::InvalidFunctionCall)?
            .ok_or(EngineError::InvalidFunctionCall)?;
        let encoding = provider.operation_encoding_profile(
            &OperationId {
                origin: self.origin.clone(),
                request: request.clone(),
                call: call.call_id.clone(),
            },
            route_encoding,
        )?;
        encoding.validate_invocation_item(&item)?;
        let settlement_owner = ToolSettlementOwner::for_invocation(&call);
        let execution = if settlement_owner == ToolSettlementOwner::EngineYield {
            call.execution
        } else {
            provider.operation_execution(
                &OperationId {
                    origin: self.origin.clone(),
                    request: request.clone(),
                    call: call.call_id.clone(),
                },
                &call,
                encoding,
            )?
        };
        let call_id = call.call_id;
        let operation = OperationId {
            origin: self.origin.clone(),
            request: request.clone(),
            call: call_id.clone(),
        };
        let name = call.name;
        let input = call.input;
        let tool_kind = input.kind();
        let is_yield = settlement_owner == ToolSettlementOwner::EngineYield;
        let wait = if is_yield {
            if self.embedded_identity().is_none() || tool_kind != ToolKind::Function {
                return Err(EngineError::InvalidFunctionCall);
            }
            let route = self.client.response_contract()?.0;
            self.compose_tools(None, &provider.tool_manifest(route), route)?;
            match yield_deadline(&input) {
                Ok(deadline) => Some(WaitKind::Yield { deadline }),
                Err(EngineError::InvalidYieldArguments) => {
                    let store = self.store.clone();
                    let claim = operation.clone();
                    let request_id = request.clone();
                    blocking(move || store.claim_operation(&claim, &request_id)).await?;
                    self.retain_settled_output(
                        &operation,
                        tool_kind,
                        &crate::turn::JobOutput::Completed(Err(
                            "yield expects an object with only an optional nonnegative `until` duration".into(),
                        )),
                        request,
                    ).await?;
                    return Ok(DispatchResult::Refused { operation });
                }
                Err(error) => return Err(error),
            }
        } else {
            provider.validate_call(&name, tool_kind)?;
            (name == "wait_agent"
                && encoding != crate::transport::ToolEncodingProfile::FunctionResults)
                .then_some(WaitKind::Agent)
        };
        if tool_kind == ToolKind::Custom
            && (crate::provider::is_harness_tool(&name) || name == FINALIZE_TOOL_NAME)
        {
            return Err(EngineError::InvalidFunctionCall);
        }
        let declared = scheduling
            .and_then(|policies| policies.get(&name))
            .copied()
            .unwrap_or_else(|| provider.tool_scheduling(&name));
        let scheduling = provider.operation_scheduling(&name, &operation, declared)?;
        if provider.request_activation().is_some()
            && provider.invocation_role(&name) == crate::provider::InvocationRole::Settlement
            && scheduling != ToolScheduling::BeforeNextInference
        {
            // Native request settlement needs the completed-response context
            // boundary; it cannot run while its issuing response is streaming.
            return Err(EngineError::InvalidFunctionCall);
        }
        let is_here_spawn = name == "spawn_agent"
            && matches!(&input, ToolInput::Function(args) if args["from"]["kind"].as_str() == Some("here"));
        if wait.is_some() {
            pending.reserve(1);
            let obligation = PendingCall {
                operation: operation.clone(),
                call_id,
                claim_request: request.clone(),
                wait,
                tool_kind,
                execution,
                persist_here_invocation_output: false,
                custody: PendingCustody::Observation,
                foreign: None,
                scheduling: ToolScheduling::Async,
                queued: false,
                completion: PendingCompletion::BlocksCompletion,
            };
            let store = self.store.clone();
            let call = operation.clone();
            let request_id = request.clone();
            blocking(move || store.claim_operation(&call, &request_id)).await?;
            pending.push(obligation);
            let retained = tokio::select! {
                biased;
                _ = await_cancellation(cancellation) => Err(EngineError::Cancelled { head_request: Some(request.clone()) }),
                result = async {
                    if is_yield {
                        return Ok(None);
                    }
                    provider.retained_output(&name, &input, &operation).await?
                        .map(|retained| retained.into_parts(&operation)).transpose()
                } => result.map_err(EngineError::from),
            };
            let retained = retained?;
            if let Some((output, continuation, barrier, commit)) = retained {
                self.retain_output(&operation, tool_kind, &output, request)
                    .await?;
                let index = pending
                    .iter()
                    .position(|call| call.operation == operation)
                    .expect("registered wait obligation");
                pending.remove(index);
                return Ok(DispatchResult::Settled {
                    operation,
                    continuation,
                    barrier,
                    commit,
                });
            }
            if *cancellation.borrow() || cancellation.has_changed().is_err() {
                return Err(EngineError::Cancelled {
                    head_request: Some(request.clone()),
                });
            }
            return Ok(DispatchResult::Registered { operation });
        }
        // The round owns the unstarted durable claim before policy recording;
        // scheduler issuance upgrades that same obligation to producer custody.
        pending.reserve(1);
        let obligation = PendingCall {
            operation: operation.clone(),
            call_id,
            claim_request: request.clone(),
            wait,
            tool_kind,
            execution,
            persist_here_invocation_output: is_here_spawn,
            custody: PendingCustody::Unstarted,
            foreign: None,
            scheduling,
            queued: scheduling == ToolScheduling::BeforeNextInference,
            completion: PendingCompletion::BlocksCompletion,
        };
        let store = self.store.clone();
        let call = operation.clone();
        let request_id = request.clone();
        blocking(move || store.claim_operation(&call, &request_id)).await?;
        pending.push(obligation);
        let index = pending.len() - 1;
        let policy_store = self.store.clone();
        let policy_request = request.clone();
        let policy = json!({"operation":operation,"scheduling":scheduling,
            "surface":provider.tool_surface_evidence(),
            "execution": match execution { ToolExecution::Synchronous => "wait", ToolExecution::Asynchronous => "background" }});
        blocking(move || {
            policy_store.record_event(Some(&policy_request), "tool_scheduling", &policy)
        })
        .await?;
        self.scheduler
            .register_engine_operation(
                provider,
                operation.clone(),
                self.config.agent.clone(),
                Some(request.clone()),
                name,
                input,
                scheduling == ToolScheduling::BeforeNextInference,
            )
            .await?;
        // The issuer has no suspension after insertion. This mutation therefore
        // precedes any fallible operation or await after actual issuance.
        pending[index].custody = PendingCustody::Producer;
        self.scheduler
            .claim_exact(&operation, self.origin.clone())
            .await?;
        if scheduling != ToolScheduling::BeforeNextInference {
            self.scheduler.release_operation(&operation, None).await?;
        }
        if self.bounded_invocation && scheduling == ToolScheduling::Async {
            let output = self.scheduler.wait(&operation).await?;
            self.persist_output(&operation, tool_kind, &output, request, request)
                .await?;
        }
        Ok(DispatchResult::Registered { operation })
    }

    async fn await_replay_barrier(
        &self,
        barrier: &crate::provider::WaitReplayBarrier,
        stage: ReplayBarrierStage,
        pending: &[PendingCall],
        request: &RequestId,
        cancellation: &mut watch::Receiver<bool>,
    ) -> Result<(), EngineError> {
        let mut seen = HashSet::new();
        for operation in barrier.before.iter().chain(&barrier.after) {
            if operation.origin != self.origin || !seen.insert(operation) {
                return Err(EngineError::ClaimRecoveryConflict(operation.call.0.clone()));
            }
        }
        let (first, second, wait): (&[OperationId], &[OperationId], &[OperationId]) = match stage {
            ReplayBarrierStage::BeforeWait => (&barrier.before, &barrier.after, &barrier.before),
            ReplayBarrierStage::AfterWait => (&[], &barrier.after, &barrier.after),
        };
        for operation in first.iter().chain(second) {
            if !pending
                .iter()
                .any(|call| call.operation == *operation && call.wait.is_none())
            {
                return Err(EngineError::ClaimRecoveryConflict(operation.call.0.clone()));
            }
        }
        for operation in wait {
            tokio::select! {
                biased;
                _ = await_cancellation(cancellation) => return Err(EngineError::Cancelled { head_request: Some(request.clone()) }),
                output = self.scheduler.wait(operation) => { output?; }
            }
        }
        Ok(())
    }

    async fn cancel_pending(
        &self,
        pending: &[PendingCall],
        cause: crate::provider::CancellationCause,
    ) -> Result<(), EngineError> {
        let mut failures = Vec::new();
        for call in pending {
            let mut persisted_terminal = false;
            match self.store.operation_cleanup_evidence(&call.operation) {
                Ok(
                    crate::store::OperationCleanupEvidence::NotStarted
                    | crate::store::OperationCleanupEvidence::Terminal(_),
                ) => continue,

                Err(error) => {
                    failures.push(EngineError::Store(error));
                }
                _ => {}
            }
            if call.custody == PendingCustody::Producer && call.wait.is_none() {
                if let Err(error) = self
                    .scheduler
                    .cancel_with_cause(&call.operation, cause)
                    .await
                {
                    failures.push(match error {
                        JobError::UnknownCall => EngineError::UnconfirmedCancellation {
                            operation: call.operation.clone(),
                            detail: "scheduler has no owner for the operation".into(),
                        },
                        other => EngineError::Job(other),
                    });
                }
                match self.scheduler.unpublished_output(&call.operation).await {
                    Ok(Some(output)) => {
                        if let crate::turn::JobOutput::CancellationUnconfirmed(detail) = &output {
                            failures.push(EngineError::UnconfirmedCancellation {
                                operation: call.operation.clone(),
                                detail: detail.message().to_owned(),
                            });
                        }
                        let retention = async {
                            // A caller-round abort before Store settlement cannot
                            // release this synchronous boundary's deferred work,
                            // even when the native owner returned without edits.
                            if call.scheduling == ToolScheduling::BeforeNextInference
                                && matches!(output, crate::turn::JobOutput::Completed(_))
                                && !self.store.has_completed_output(&call.operation)?
                            {
                                self.retain_context_requirement(&call.operation, true)
                                    .await?;
                            }
                            self.retain_settled_output(
                                &call.operation,
                                call.tool_kind,
                                &output,
                                &call.claim_request,
                            )
                            .await
                        }
                        .await;
                        match retention {
                            Ok(()) => persisted_terminal = true,
                            Err(error) => {
                                failures.push(error);
                            }
                        }
                    }
                    Err(JobError::UnknownCall) | Ok(None) => {
                        failures.push(EngineError::UnconfirmedCancellation {
                            operation: call.operation.clone(),
                            detail: "no terminal owner acknowledgment was retained".into(),
                        });
                    }
                    Err(error) => {
                        failures.push(EngineError::Job(error));
                    }
                }
            }
            if !persisted_terminal {
                let store = self.store.clone();
                let operation = call.operation.clone();
                let request = call.claim_request.clone();
                let not_started = call.wait.is_some() || call.custody == PendingCustody::Unstarted;
                if !not_started && call.operation.origin.actor() == self.origin.actor() {
                    failures.push(EngineError::UnconfirmedCancellation {
                        operation: call.operation.clone(),
                        detail: "started local operation has no retained terminal outcome".into(),
                    });
                }

                let owned_producer = call.custody != PendingCustody::Observation;
                match blocking(move || {
                    if not_started {
                        store.interrupt_unstarted_operation_claim(&operation, &request)?;
                    } else {
                        store.interrupt_operation_claim(&operation, &request)?;
                    }
                    if owned_producer || not_started {
                        store.operation_cleanup_evidence(&operation).map(Some)
                    } else {
                        Ok(None)
                    }
                })
                .await
                {
                    Ok(Some(crate::store::OperationCleanupEvidence::Uncertain)) => {
                        failures.push(EngineError::UnconfirmedCancellation {
                            operation: call.operation.clone(),
                            detail: "claim settlement retained no affirmative operation cleanup evidence".into(),
                        });
                    }
                    Ok(Some(
                        crate::store::OperationCleanupEvidence::NotStarted
                        | crate::store::OperationCleanupEvidence::Terminal(_),
                    ))
                    | Ok(None) => {}
                    Err(error) => failures.push(error),
                }
            }
        }
        match failures.len() {
            0 => Ok(()),
            1 => Err(failures.remove(0)),
            _ => Err(EngineError::CleanupFailures(failures)),
        }
    }

    async fn reject_or_cleanup(
        &self,
        error: TransportError,
        expected_head: Option<&RequestId>,
        request: &RequestId,
        pending: Vec<PendingCall>,
    ) -> embedded_round::OrderedProviderFailure {
        use crate::store::history::ModelRequestRecording;
        use crate::transport::TransportFailureKind;
        use embedded_round::{CleanupReceipt, OrderedProviderFailure};
        let kind = error.failure_kind();
        let primary = match &kind {
            TransportFailureKind::Rejected(_) => EngineError::RequestRejected {
                head_request: request.clone(),
                error,
            },
            TransportFailureKind::Interrupted(_)
            | TransportFailureKind::ProviderIncomplete { .. }
            | TransportFailureKind::ProviderFailed { .. }
            | TransportFailureKind::Other => EngineError::Transport(error),
        };
        let operations = pending.iter().map(|call| call.operation.clone()).collect();
        let retained = pending
            .iter()
            .filter_map(|call| call.foreign.clone())
            .collect();
        if let Err(cleanup) = self
            .cancel_pending(&pending, primary.cleanup_cancellation_intent())
            .await
        {
            return OrderedProviderFailure {
                cause: EngineError::Cleanup {
                    primary: Box::new(primary),
                    cleanup: cleanup.into(),
                },
                cleanup: CleanupReceipt::Outstanding(operations),
                retained,
            };
        }
        let cause = match kind {
            TransportFailureKind::ProviderIncomplete {
                response_id,
                reason,
            } => match self.embedded_identity() {
                Some(identity) => match self.store.block_embedded_inference(
                    &identity,
                    request,
                    crate::embedding::InferenceBlockReason::ResponseIncomplete {
                        response_id,
                        reason,
                    },
                ) {
                    Ok(block) => EngineError::BlockedAction(EngineBlockedAction {
                        primary: Box::new(primary),
                        block,
                        head_settlement: None,
                    }),
                    Err(persistence) => EngineError::InferenceBlockPersistence {
                        primary: Box::new(primary),
                        persistence,
                    },
                },
                None => primary,
            },
            TransportFailureKind::ProviderFailed { event, diagnostic } => {
                match self.embedded_identity() {
                    Some(identity) => match self.store.block_embedded_inference(
                        &identity,
                        request,
                        crate::embedding::InferenceBlockReason::ProviderStreamFailure {
                            event,
                            diagnostic,
                        },
                    ) {
                        Ok(block) => EngineError::BlockedAction(EngineBlockedAction {
                            primary: Box::new(primary),
                            block,
                            head_settlement: None,
                        }),
                        Err(persistence) => EngineError::InferenceBlockPersistence {
                            primary: Box::new(primary),
                            persistence,
                        },
                    },
                    None => primary,
                }
            }
            TransportFailureKind::Interrupted(cause) => {
                let store = self.store.clone();
                let request = request.clone();
                let head_request = request.clone();
                let expected = expected_head.cloned();
                let identity = self.embedded_identity();
                match blocking(move || {
                    store.record_interrupted_model_request(
                        &request,
                        cause,
                        identity
                            .as_ref()
                            .map(|identity| (identity, expected.as_ref())),
                    )
                })
                .await
                {
                    Ok(ModelRequestRecording::RecordedStandalone) => {
                        EngineError::InterruptedModelRound {
                            head_request,
                            cause,
                        }
                    }
                    Ok(ModelRequestRecording::RecordedEmbedded(recording)) => {
                        let block = recording.into_block();
                        EngineError::BlockedAction(EngineBlockedAction {
                            primary: Box::new(EngineError::InterruptedModelRound {
                                head_request,
                                cause,
                            }),
                            block,
                            head_settlement: None,
                        })
                    }
                    Ok(ModelRequestRecording::StaleFrontier) => primary.with_secondary(
                        RoundFailureStage::InterruptedRequestRecording,
                        Some(head_request),
                        EngineError::InterruptedHeadMismatch,
                    ),
                    Err(error) => primary.with_secondary(
                        RoundFailureStage::InterruptedRequestRecording,
                        Some(head_request),
                        error,
                    ),
                }
            }
            TransportFailureKind::Rejected(failure) => {
                let store = self.store.clone();
                let request = request.clone();
                let head_request = request.clone();
                let expected = expected_head.cloned();
                let identity = self.embedded_identity();
                match blocking(move || {
                    store.record_failed_model_request(
                        &request,
                        &failure,
                        identity
                            .as_ref()
                            .map(|identity| (identity, expected.as_ref())),
                    )
                })
                .await
                {
                    Ok(ModelRequestRecording::RecordedStandalone) => primary,
                    Ok(ModelRequestRecording::RecordedEmbedded(recording)) => {
                        let (block, settlement) = recording.into_parts();
                        EngineError::BlockedAction(EngineBlockedAction {
                            primary: Box::new(primary),
                            block,
                            head_settlement: Some(settlement),
                        })
                    }
                    Ok(ModelRequestRecording::StaleFrontier) => primary.with_secondary(
                        RoundFailureStage::RejectedRequestRecording,
                        Some(head_request),
                        EngineError::RejectedHeadMismatch,
                    ),
                    Err(error) => primary.with_secondary(
                        RoundFailureStage::RejectedRequestRecording,
                        Some(head_request),
                        error,
                    ),
                }
            }
            TransportFailureKind::Other => match self.embedded_identity() {
                Some(identity) => match self.store.block_embedded_inference(
                    &identity,
                    request,
                    crate::embedding::InferenceBlockReason::ContinuityUnproven,
                ) {
                    Ok(block) => EngineError::BlockedAction(EngineBlockedAction {
                        primary: Box::new(primary),
                        block,
                        head_settlement: None,
                    }),
                    Err(persistence) => EngineError::InferenceBlockPersistence {
                        primary: Box::new(primary),
                        persistence,
                    },
                },
                None => primary,
            },
        };
        OrderedProviderFailure {
            cause,
            cleanup: CleanupReceipt::Confirmed,
            retained,
        }
    }

    async fn execute_sync_calls(
        &self,
        pending: &mut Vec<PendingCall>,
        request: &mut RequestId,
        response: &[Item],
        cancellation: &mut watch::Receiver<bool>,
    ) -> Result<bool, EngineError> {
        let operations = response
            .iter()
            .filter_map(|item| {
                item.tool_call().ok().flatten().map(|call| OperationId {
                    origin: self.origin.clone(),
                    request: request.clone(),
                    call: call.call_id,
                })
            })
            .collect::<Vec<_>>();
        if pending
            .iter()
            .any(|call| call.queued && !operations.contains(&call.operation))
        {
            return Err(EngineError::InvalidFunctionCall);
        }
        let mut activation_terminal = false;
        for operation in operations {
            let Some(index) = pending
                .iter()
                .position(|call| call.operation == operation && call.queued)
            else {
                continue;
            };
            if *cancellation.borrow() {
                return Err(EngineError::Cancelled {
                    head_request: Some(request.clone()),
                });
            }
            let snapshot = {
                let store = self.store.clone();
                let invocation = operation.clone();
                let head = request.clone();
                blocking(move || store.begin_context(&invocation, &head)).await?
            };
            pending[index].queued = false;
            self.scheduler
                .release_operation(&operation, Some(snapshot.clone()))
                .await?;
            let mut settlements = self.scheduler.operation_settlements();
            let output = loop {
                tokio::select! {
                    biased;
                    _ = await_cancellation(cancellation) => return Err(EngineError::Cancelled { head_request: Some(request.clone()) }),
                    result = self.scheduler.wait(&operation) => break result?,
                    event = settlements.recv() => {
                        if event.is_ok() || matches!(event, Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) {
                            self.persist_settled(pending, request).await?;
                        }
                    }
                }
            };
            if *cancellation.borrow() {
                return Err(EngineError::Cancelled {
                    head_request: Some(request.clone()),
                });
            }
            let call = pending
                .iter()
                .find(|call| call.operation == operation)
                .expect("sync call retained");
            let completion = self.scheduler.invocation_completion(&operation).await?;
            self.retain_context_requirement(&operation, false).await?;
            let terminal = completion
                .as_ref()
                .is_some_and(|completion| completion.activation_terminal.is_some());
            if terminal {
                // Native request transfer and context-edit eligibility are
                // separate authorities. A consumed request cannot infer again
                // even when its transfer intentionally discards context edits.
                match &output {
                    crate::turn::JobOutput::Completed(_) => {}
                    crate::turn::JobOutput::Cancelled
                    | crate::turn::JobOutput::CancelledWithReceipt(_) => {
                        return Err(EngineError::Cancelled {
                            head_request: Some(request.clone()),
                        });
                    }
                    crate::turn::JobOutput::CancellationUnconfirmed(detail) => {
                        return Err(EngineError::UnconfirmedCancellation {
                            operation: operation.clone(),
                            detail: detail.message().to_owned(),
                        });
                    }
                    crate::turn::JobOutput::Interrupted => {
                        return Err(EngineError::UnconfirmedCancellation {
                            operation: operation.clone(),
                            detail: "native request transfer settlement is interrupted".into(),
                        });
                    }
                }
            }
            let completion_format = completion
                .as_ref()
                .map(|completion| completion.output_format)
                .unwrap_or_default();
            let transaction =
                completion
                    .as_ref()
                    .and_then(|completion| match &completion.context {
                        crate::provider::ContextDisposition::Transaction(draft) => {
                            Some((draft.clone(), !completion.full_success))
                        }
                        crate::provider::ContextDisposition::Discarded(draft) => {
                            Some((draft.clone(), true))
                        }
                        _ => None,
                    });
            let disposition = completion
                .and_then(|completion| completion.full_success.then_some(completion.context))
                .filter(|context| {
                    !matches!(context, crate::provider::ContextDisposition::Unedited)
                });
            if let Some((draft, discarded)) = transaction {
                if matches!(
                    output,
                    crate::turn::JobOutput::Interrupted
                        | crate::turn::JobOutput::CancellationUnconfirmed(_)
                ) {
                    self.retain_output(&operation, call.tool_kind, &output, &call.claim_request)
                        .await?;
                    let detail = match &output {
                        crate::turn::JobOutput::CancellationUnconfirmed(failure) => {
                            failure.message().to_owned()
                        }
                        _ => "context invocation settlement is interrupted".into(),
                    };
                    return Err(EngineError::UnconfirmedCancellation {
                        operation: operation.clone(),
                        detail,
                    });
                }
                let store = self.store.clone();
                let pending_operations = pending
                    .iter()
                    .filter(|call| call.operation != operation)
                    .map(|call| call.operation.clone())
                    .collect::<Vec<_>>();
                let terminal_output = output.clone();
                let cancelled = cancellation.clone();
                let invocation = operation.clone();
                let current_head = request.clone();
                let head = blocking(move || {
                    if discarded {
                        store.discard_context_transaction_at_formatted(
                            &snapshot,
                            &current_head,
                            &draft,
                            &terminal_output,
                            completion_format,
                        )?;
                    } else {
                        store.commit_context_transaction_at_guarded_formatted(
                            &snapshot,
                            &current_head,
                            &draft,
                            &terminal_output,
                            &pending_operations,
                            completion_format,
                            || *cancelled.borrow() || cancelled.has_changed().is_err(),
                        )?;
                    }
                    store.context_transaction_head(&invocation)?.ok_or_else(|| {
                        StoreError::Context(crate::context::ContextError::UnsupportedState)
                    })
                })
                .await;
                let head = match head {
                    Err(EngineError::Store(StoreError::Context(
                        crate::context::ContextError::Cancelled,
                    ))) => {
                        return Err(EngineError::Cancelled {
                            head_request: Some(request.clone()),
                        });
                    }
                    other => other?,
                };
                *request = head;
                self.provider.output_retained(&operation).await?;
                self.scheduler.mark_output_committed(&operation).await?;
                self.acknowledge_output(&operation).await?;
            } else if let Some(disposition) =
                disposition.filter(|_| matches!(output, crate::turn::JobOutput::Completed(Ok(_))))
            {
                let store = self.store.clone();
                let pending_operations = pending
                    .iter()
                    .filter(|call| call.operation != operation)
                    .map(|call| call.operation.clone())
                    .collect::<Vec<_>>();
                let terminal = output.clone();
                let cancelled = cancellation.clone();
                let receipt = blocking(move || {
                    let is_cancelled = || *cancelled.borrow() || cancelled.has_changed().is_err();
                    match disposition {
                        crate::provider::ContextDisposition::Draft(draft) => store
                            .commit_context_guarded_formatted(
                                crate::context::ContextCommit {
                                    snapshot: &snapshot,
                                    draft: &draft,
                                    output: &terminal,
                                    pending: &pending_operations,
                                },
                                completion_format,
                                is_cancelled,
                            ),
                        crate::provider::ContextDisposition::Replay(evidence) => store
                            .restore_context_commit_guarded(
                                &snapshot,
                                &evidence,
                                &terminal,
                                &pending_operations,
                                is_cancelled,
                            ),
                        crate::provider::ContextDisposition::Unedited
                        | crate::provider::ContextDisposition::Transaction(_)
                        | crate::provider::ContextDisposition::Discarded(_) => {
                            unreachable!("unedited and targeted dispositions handled separately")
                        }
                        crate::provider::ContextDisposition::Unavailable => Err(
                            StoreError::Context(crate::context::ContextError::Ineligible),
                        ),
                    }
                })
                .await;
                let receipt = match receipt {
                    Err(EngineError::Store(StoreError::Context(
                        crate::context::ContextError::Cancelled,
                    ))) => {
                        return Err(EngineError::Cancelled {
                            head_request: Some(request.clone()),
                        });
                    }
                    other => other?,
                };
                *request = receipt.head;
                self.provider.output_retained(&operation).await?;
                self.scheduler.mark_output_committed(&operation).await?;
                // Context, model and exact terminal are durable together. Even
                // cancellation or a lost acknowledgment now reconciles that
                // receipt instead of executing the invocation again.
                self.acknowledge_output(&operation).await?;
            } else {
                self.persist_output(
                    &operation,
                    call.tool_kind,
                    &output,
                    request,
                    &call.claim_request,
                )
                .await?;
            }
            pending.retain(|call| call.operation != operation);
            activation_terminal |= terminal;
        }
        Ok(activation_terminal)
    }

    /// A synchronous fallback must finish before another model request or
    /// compaction. Other calls remain independently scheduled and owned.
    async fn settle_synchronous_calls(
        &self,
        pending: &mut Vec<PendingCall>,
        request: &RequestId,
        cancellation: &mut watch::Receiver<bool>,
    ) -> Result<(), EngineError> {
        let operations = pending
            .iter()
            .filter(|call| {
                call.wait.is_none()
                    && call.operation.origin == self.origin
                    && call.scheduling == ToolScheduling::Async
                    && call.execution == ToolExecution::Synchronous
            })
            .map(|call| call.operation.clone())
            .collect::<Vec<_>>();
        if operations.is_empty() {
            return Ok(());
        }
        let mut settlements = self.scheduler.operation_settlements();
        for operation in operations {
            loop {
                tokio::select! {
                    biased;
                    _ = await_cancellation(cancellation) => {
                        return Err(EngineError::Cancelled { head_request: Some(request.clone()) });
                    }
                    output = self.scheduler.wait(&operation) => { output?; break; }
                    event = settlements.recv() => {
                        if event.is_ok() || matches!(event, Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) {
                            self.persist_settled(pending, request).await?;
                        }
                    }
                }
            }
        }
        self.persist_settled(pending, request).await?;
        Ok(())
    }

    async fn persist_settled(
        &self,
        pending: &mut Vec<PendingCall>,
        request: &RequestId,
    ) -> Result<SettledCalls, EngineError> {
        let calls: Vec<_> = pending
            .iter()
            .filter(|call| call.wait.is_none() && call.scheduling == ToolScheduling::Async)
            .map(|call| call.operation.clone())
            .collect();
        let outputs = outputs_in_operation_order(&self.scheduler, &calls).await?;
        let mut settled = SettledCalls {
            operations: Vec::with_capacity(outputs.len()),
            requires_observation: false,
        };
        for (operation, output) in outputs {
            let call = pending
                .iter()
                .find(|call| call.operation == operation)
                .expect("scheduler output belongs to a pending call");
            let output_request = if call.persist_here_invocation_output {
                call.claim_request.clone()
            } else {
                request.clone()
            };
            if !self.bounded_invocation {
                self.persist_output(
                    &operation,
                    call.tool_kind,
                    &output,
                    &output_request,
                    &call.claim_request,
                )
                .await?;
            }
            settled.requires_observation |= call.completion == PendingCompletion::BlocksCompletion;
            pending.retain(|call| call.operation != operation);
            settled.operations.push(operation);
        }
        Ok(settled)
    }

    async fn retain_pending_outputs(
        &self,
        pending: &[PendingCall],
        retained: &mut HashSet<OperationId>,
    ) -> Result<(), EngineError> {
        let operations = pending
            .iter()
            .filter(|call| {
                call.wait.is_none()
                    && call.scheduling == ToolScheduling::Async
                    && !retained.contains(&call.operation)
            })
            .map(|call| call.operation.clone())
            .collect::<Vec<_>>();
        for (operation, output) in outputs_in_operation_order(&self.scheduler, &operations).await? {
            let call = pending
                .iter()
                .find(|call| call.operation == operation)
                .expect("scheduler output belongs to a pending call");
            self.retain_settled_output(&operation, call.tool_kind, &output, &call.claim_request)
                .await?;
            retained.insert(operation);
        }
        Ok(())
    }

    async fn persist_output(
        &self,
        operation: &OperationId,
        kind: ToolKind,
        output: &crate::turn::JobOutput,
        request: &RequestId,
        claim_request: &RequestId,
    ) -> Result<(), EngineError> {
        self.retain_context_requirement(operation, false).await?;
        let call_id = &operation.call;
        let output_format = match self.scheduler.invocation_completion(operation).await {
            Ok(Some(completion)) if completion.output == *output => completion.output_format,
            Ok(_) | Err(JobError::UnknownCall) => crate::provider::OutputFormat::LegacyOpaque,
            Err(error) => return Err(error.into()),
        };
        let item = Item::tool_output_with_format(call_id, kind, output, output_format);
        let store = self.store.clone();
        let call = operation.clone();
        let request = request.clone();
        let claimed_at = claim_request.clone();
        let terminal_output = output.clone();
        let transaction = self.retained_context_transaction(operation)?;
        let terminal = blocking(move || {
            if let Some(draft) = transaction {
                store.retain_context_transaction_output(
                    &call,
                    &draft,
                    &terminal_output,
                    &claimed_at,
                    output_format,
                )?;
            } else {
                store.write_job_output_with_format(&call, kind, &terminal_output, output_format)?;
            }
            let claim = store
                .claims_for_operation(&call)?
                .into_iter()
                .find(|claim| claim.request == claimed_at);
            let retained = match claim.as_ref().and_then(|claim| claim.output.as_ref()) {
                Some(hash) => store.get_item(hash)?,
                None => None,
            };
            Ok((claim, retained, item))
        })
        .await?;
        let (claim, retained, item) = terminal;
        if !matches!(
            claim.as_ref().map(|claim| claim.state),
            Some(crate::store::ClaimState::Settled)
        ) || retained.as_ref() != Some(&item)
        {
            return Err(EngineError::ClaimRecoveryConflict(call_id.0.clone()));
        }
        self.provider.output_retained(operation).await?;
        self.publish_operation_output(&request, operation, claim_request)
            .await?;
        if operation.origin == self.origin {
            match self.scheduler.mark_output_committed(operation).await {
                Ok(()) | Err(JobError::UnknownCall) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if matches!(output, crate::turn::JobOutput::Completed(_)) {
            self.acknowledge_output(operation).await?;
        }
        Ok(())
    }

    /// Record terminal evidence without attaching it to an ancestor request.
    /// A later Engine resume replays this durable claim output into its own
    /// request history, avoiding mutation of a parent branch during cleanup.
    async fn retain_settled_output(
        &self,
        operation: &OperationId,
        kind: ToolKind,
        output: &crate::turn::JobOutput,
        claim_request: &RequestId,
    ) -> Result<(), EngineError> {
        self.retain_output(operation, kind, output, claim_request)
            .await?;
        if matches!(output, crate::turn::JobOutput::Completed(_)) {
            self.acknowledge_output(operation).await?;
        }
        Ok(())
    }

    async fn retain_output(
        &self,
        operation: &OperationId,
        kind: ToolKind,
        output: &crate::turn::JobOutput,
        claim_request: &RequestId,
    ) -> Result<(), EngineError> {
        // Persist the refusal fence before the terminal: recovery must never
        // acknowledge a completed editing operation as an unedited success.
        self.retain_context_requirement(operation, false).await?;
        let call_id = &operation.call;
        let output_format = match self.scheduler.invocation_completion(operation).await {
            Ok(Some(completion)) if completion.output == *output => completion.output_format,
            Ok(_) | Err(JobError::UnknownCall) => crate::provider::OutputFormat::LegacyOpaque,
            Err(error) => return Err(error.into()),
        };
        let item = Item::tool_output_with_format(call_id, kind, output, output_format);
        let store = self.store.clone();
        let call = operation.clone();
        let claimed_at = claim_request.clone();
        let terminal_output = output.clone();
        let transaction = self.retained_context_transaction(operation)?;
        let terminal = blocking(move || {
            if let Some(draft) = transaction {
                store.retain_context_transaction_output(
                    &call,
                    &draft,
                    &terminal_output,
                    &claimed_at,
                    output_format,
                )?;
            } else {
                store.write_job_output_with_format(&call, kind, &terminal_output, output_format)?;
            }
            let claim = store
                .claims_for_operation(&call)?
                .into_iter()
                .find(|claim| claim.request == claimed_at);
            let retained = match claim.as_ref().and_then(|claim| claim.output.as_ref()) {
                Some(hash) => store.get_item(hash)?,
                None => None,
            };
            Ok((claim, retained, item))
        })
        .await?;
        let (claim, retained, item) = terminal;
        if !matches!(
            claim.as_ref().map(|claim| claim.state),
            Some(crate::store::ClaimState::Settled)
        ) || retained.as_ref() != Some(&item)
        {
            return Err(EngineError::ClaimRecoveryConflict(call_id.0.clone()));
        }
        self.provider.output_retained(operation).await?;
        if operation.origin == self.origin {
            match self.scheduler.mark_output_committed(operation).await {
                Ok(()) | Err(JobError::UnknownCall) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    async fn retain_context_requirement(
        &self,
        operation: &OperationId,
        abort_unpublished: bool,
    ) -> Result<bool, EngineError> {
        if operation.origin != self.origin {
            return Ok(false);
        }
        let records = self
            .store
            .events(Some(&operation.request))?
            .into_iter()
            .filter(|event| event.kind == "context_disposition")
            .map(|event| serde_json::from_str::<ContextDispositionRecord>(&event.payload))
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)?;
        let required = records
            .iter()
            .any(|record| record.requires_context_commit && record.operation == *operation);
        let retained_transaction = records
            .iter()
            .filter(|record| record.operation == *operation)
            .find_map(|record| record.transaction.as_ref());
        let completion = self
            .scheduler
            .invocation_completion(operation)
            .await
            .ok()
            .flatten();
        let scheduled_draft = completion.as_ref().is_some_and(|completion| {
            !matches!(
                completion.context,
                crate::provider::ContextDisposition::Unedited
            )
        });
        let transaction = completion
            .as_ref()
            .and_then(|completion| match &completion.context {
                crate::provider::ContextDisposition::Transaction(draft)
                | crate::provider::ContextDisposition::Discarded(draft) => Some(draft.clone()),
                _ => None,
            });
        if retained_transaction.is_some()
            && transaction
                .as_ref()
                .is_some_and(|draft| Some(draft) != retained_transaction)
        {
            return Err(StoreError::ConflictingReplayOutcome {
                operation: operation.clone(),
            }
            .into());
        }
        if ((scheduled_draft || abort_unpublished) && !required)
            || (transaction.is_some() && retained_transaction.is_none())
        {
            let required = serde_json::to_value(ContextDispositionRecord {
                operation: operation.clone(),
                requires_context_commit: true,
                transaction,
            })
            .map_err(StoreError::from)?;
            self.store
                .record_event(Some(&operation.request), "context_disposition", &required)?;
        }
        Ok(required || scheduled_draft || abort_unpublished)
    }

    fn retained_context_transaction(
        &self,
        operation: &OperationId,
    ) -> Result<Option<crate::context::ContextTransactionDraft>, EngineError> {
        let mut retained = None;
        for event in self
            .store
            .events(Some(&operation.request))?
            .into_iter()
            .filter(|event| event.kind == "context_disposition")
        {
            let record: ContextDispositionRecord =
                serde_json::from_str(&event.payload).map_err(StoreError::from)?;
            if record.operation == *operation {
                if let Some(draft) = record.transaction {
                    if retained.as_ref().is_some_and(|previous| previous != &draft) {
                        return Err(StoreError::ConflictingReplayOutcome {
                            operation: operation.clone(),
                        }
                        .into());
                    }
                    retained = Some(draft);
                }
            }
        }
        Ok(retained)
    }

    async fn acknowledge_output(&self, operation: &OperationId) -> Result<(), EngineError> {
        let span = tracing::debug_span!(target: "harness::runtime_cost", "acknowledge_output",
            origin_request_id = %operation.request.0, call_id = %operation.call.0,
            provider_callback = "none", callback_completed = false);
        async {
            // A fork replays its ancestor's result; only the issuing conversation
            // can acknowledge the owner's live execution boundary.
            if operation.origin == self.origin {
                let Some(outcome) = self.store.completed_outcome(operation)? else {
                    return Ok(());
                };
                let invocation = self
                    .store
                    .invocation_item(&operation.request, &operation.call)?
                    .ok_or_else(|| EngineError::MissingOperationInvocation(operation.clone()))?;
                // The reserved Engine wait has no provider-issued operation. Read
                // its original invocation so recovery uses the same settlement owner.
                if ToolSettlementOwner::for_invocation(&invocation) == ToolSettlementOwner::EngineYield
                    || matches!(outcome, crate::store::TerminalOutcome::Failure(ref error) if error.dispatch_was_refused(operation))
                {
                    return Ok(());
                }
                let required = self.retain_context_requirement(operation, false).await?;
                if required && self.store.context_receipt(operation)?.is_none() {
                    tracing::Span::current().record("provider_callback", "aborted");
                    self.provider.output_aborted(operation).await?;
                } else {
                    tracing::Span::current().record("provider_callback", "committed");
                    self.provider.output_committed(operation).await?;
                }
                tracing::Span::current().record("callback_completed", true);
            }
            Ok(())
        }
        .instrument(span)
        .await
    }

    async fn wait_for_resume(
        &self,
        pending: &[PendingCall],
        envelopes: &mut tokio::sync::mpsc::UnboundedReceiver<MailboxSignal>,
        cancellation: &mut watch::Receiver<bool>,
        selection: WaitSelection,
    ) -> Result<WaitAgentResultExact, EngineError> {
        let calls: Vec<_> = pending
            .iter()
            .filter(|call| {
                call.wait.is_none()
                    && call.scheduling == ToolScheduling::Async
                    && (matches!(selection, WaitSelection::AllResults)
                        || call.completion == PendingCompletion::BlocksCompletion)
            })
            .map(|call| call.operation.clone())
            .collect();
        let deadline = pending.iter().find_map(|call| match &call.wait {
            Some(WaitKind::Yield { deadline }) => *deadline,
            _ => None,
        });
        loop {
            let result = wait_agent_and_drain_until_exact(
                envelopes,
                &self.scheduler,
                cancellation,
                &calls,
                deadline,
            )
            .await?;
            match &result.resumed_by {
                WaitResumeExact::Job(operation) if calls.contains(operation) => return Ok(result),
                WaitResumeExact::Envelope(_)
                | WaitResumeExact::TimedOut
                | WaitResumeExact::Cancelled => return Ok(result),
                WaitResumeExact::DurableWake(envelope_id) => {
                    let store = self.store.clone();
                    let recipient = self.config.agent.0.clone();
                    let envelope_id = *envelope_id;
                    let pending = blocking(move || {
                        Ok(store.envelope(envelope_id)?.is_some_and(|envelope| {
                            envelope.recipient == recipient && envelope.delivered_request.is_none()
                        }))
                    })
                    .await?;
                    if pending {
                        return Ok(result);
                    }
                }
                WaitResumeExact::Job(_) => continue,
            }
        }
    }

    async fn persist_wait_result(
        &self,
        pending: &mut Vec<PendingCall>,
        request: &RequestId,
        wait_call: Option<&OperationId>,
        result: WaitAgentResultExact,
        ready_before_wait: &[OperationId],
        durable_mailbox: bool,
    ) -> Result<(), EngineError> {
        let yield_wait = wait_call.is_some_and(|operation| {
            pending.iter().any(|call| {
                call.operation == *operation && matches!(call.wait, Some(WaitKind::Yield { .. }))
            })
        });
        let yield_reason = match &result.resumed_by {
            WaitResumeExact::Job(_) => YieldReason::ToolResult,
            WaitResumeExact::Envelope(envelope) if envelope.sender.0 == "/operator" => {
                YieldReason::UserInput
            }
            WaitResumeExact::Envelope(_) => YieldReason::WorkerInput,
            WaitResumeExact::DurableWake(id) => {
                let store = self.store.clone();
                let id = *id;
                if blocking(move || {
                    Ok(store.envelope(id)?.is_some_and(|envelope| {
                        envelope.sender == "operator" || envelope.sender == "/operator"
                    }))
                })
                .await?
                {
                    YieldReason::UserInput
                } else {
                    YieldReason::WorkerInput
                }
            }
            WaitResumeExact::TimedOut => YieldReason::Timeout,
            WaitResumeExact::Cancelled => YieldReason::Cancelled,
        };
        let mut operations: Vec<_> = ready_before_wait.to_vec();
        operations.extend(
            result
                .call_outputs
                .iter()
                .map(|(operation, _)| operation.clone())
                .filter(|operation| !ready_before_wait.contains(operation)),
        );
        if let WaitResumeExact::Job(operation) = &result.resumed_by {
            if !operations.contains(operation) {
                operations.insert(0, operation.clone());
            }
        }
        for (operation, output) in result.call_outputs {
            let call = pending
                .iter()
                .find(|call| call.operation == operation)
                .expect("wait result belongs to a pending call");
            let output_request = if call.persist_here_invocation_output {
                call.claim_request.clone()
            } else {
                request.clone()
            };
            self.persist_output(
                &operation,
                call.tool_kind,
                &output,
                &output_request,
                &call.claim_request,
            )
            .await?;
            pending.retain(|call| call.operation != operation);
        }
        let (agent_envelope, user_envelope, output) = match result.resumed_by {
            WaitResumeExact::Job(operation) => {
                (None, None, json!({"resumed_by":{"job":operation.call.0}}))
            }
            WaitResumeExact::Envelope(envelope) => {
                let (channel, content) = envelope.render();
                let role = match channel {
                    MessageChannel::Assistant => "assistant",
                    MessageChannel::User => "user",
                    MessageChannel::Developer => "developer",
                };
                let item = Item(json!({"type":"message","role":role,"content":content}));
                let resumed = if envelope.sender.0 == "/operator" {
                    json!({"resumed_by":"user_input"})
                } else {
                    json!({"resumed_by":{"agent":envelope.sender.0}})
                };
                if channel == MessageChannel::User {
                    (None, Some(item), resumed)
                } else {
                    (Some(item), None, resumed)
                }
            }
            WaitResumeExact::DurableWake(_) => {
                // The next request atomically attaches the stored envelope.
                // A wake never supplies or appends a second copy of its content.
                (None, None, json!({"resumed_by":"user_input"}))
            }
            WaitResumeExact::TimedOut => (None, None, json!({"resumed_by":"timeout"})),
            WaitResumeExact::Cancelled if yield_wait => {
                (None, None, json!({"resumed_by":"cancelled"}))
            }
            WaitResumeExact::Cancelled => {
                return Err(EngineError::Cancelled {
                    head_request: Some(request.clone()),
                });
            }
        };
        let output = if yield_wait {
            json!({"reason": yield_reason, "ready_results": operations})
        } else {
            output
        };
        if let Some(wait_call) = wait_call {
            self.persist_output(
                wait_call,
                ToolKind::Function,
                &crate::turn::JobOutput::Completed(Ok(output)),
                request,
                request,
            )
            .await?;
            pending.retain(|call| call.operation != *wait_call);
        }
        if !durable_mailbox {
            // Legacy ephemeral envelopes have no durable inbox row. Durable
            // wakes remain hints; the inference boundary attaches their rows
            // only after all synchronous response operations have settled.
            if let Some(item) = agent_envelope {
                self.append(request, vec![item]).await?;
            }
            if let Some(item) = user_envelope {
                self.append(request, vec![item]).await?;
            }
        }
        Ok(())
    }

    /// A stopped stream retains buffered facts and settles undispatched calls;
    /// it never starts effects. Retention failure does not hide later buffered facts.
    async fn retain_provider_tail(
        &self,
        issued: &crate::store::provider_response::IssuedProviderRequest,
        request: &RequestId,
        events: &mut tokio::sync::mpsc::Receiver<StreamEvent>,
    ) -> Result<(), EngineError> {
        let mut failure = None;
        while let Ok(event) = events.try_recv() {
            let result = match event {
                StreamEvent::CompletedItem(done) => {
                    async {
                        let (item, inserted) = self.retain_provider_item(issued, done).await?;
                        if inserted
                            && issued.purpose() == crate::store::ProviderRequestPurpose::Inference
                        {
                            if let Some(call) = parsed_call_id(&item)? {
                                let store = self.store.clone();
                                let request = request.clone();
                                blocking(move || match store.claim(&call, &request) {
                                    Ok(operation) => store
                                        .interrupt_unstarted_operation_claim(&operation, &request)
                                        .map(|_| ()),
                                    Err(StoreError::DuplicateClaim) => Ok(()),
                                    Err(error) => Err(error),
                                })
                                .await?;
                            }
                        }
                        Ok(())
                    }
                    .await
                }
                StreamEvent::Delta {
                    item_id,
                    channel,
                    index,
                    text,
                    tool_name,
                } => {
                    if issued.purpose() == crate::store::ProviderRequestPurpose::Inference {
                        self.observe_delta(request, item_id, channel, index, text, tool_name);
                    }
                    Ok(())
                }
            };
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Read only after the producer has completed or been dropped. Component
    /// transports may publish no receipt; closure is not evidence of success.
    async fn retain_transport_receipt(
        &self,
        request: &RequestId,
        receipt: &mut tokio::sync::oneshot::Receiver<crate::transport::TransportObservation>,
    ) -> Result<(), EngineError> {
        match receipt.try_recv() {
            Ok(observation) => {
                self.retain_transport_observation(request, observation)
                    .await
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => Ok(()),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Err(TransportError::Stream(
                "transport observation producer did not settle".into(),
            )
            .into()),
        }
    }

    async fn retain_transport_observation(
        &self,
        request: &RequestId,
        summary: crate::transport::TransportObservation,
    ) -> Result<(), EngineError> {
        let store = self.store.clone();
        let request = request.clone();
        blocking(move || {
            store
                .record_event(
                    Some(&request),
                    "responses_transport",
                    &serde_json::to_value(summary)?,
                )
                .map(|_| ())
        })
        .await
    }

    async fn retain_provider_item(
        &self,
        issued: &crate::store::provider_response::IssuedProviderRequest,
        done: crate::transport::sse::CompletedOutputItem,
    ) -> Result<(Item, bool), EngineError> {
        let store = self.store.clone();
        let issued = issued.clone();
        let item = done.item().clone();
        let observing = self.output_observer.is_some()
            && issued.purpose() == crate::store::ProviderRequestPurpose::Inference;
        let request_id = issued.request_id().clone();
        let (inserted, publication) = blocking(move || {
            let inserted = store.append_provider_done(&issued, &done)?;
            let publication = if inserted && observing {
                Some((
                    store.request_output_origin(issued.request_id())?,
                    Store::put_item_tx_hash(done.item())?,
                ))
            } else {
                None
            };
            Ok((inserted, publication))
        })
        .await?;
        if let (Some(observer), Some((origin, hash))) = (&self.output_observer, publication) {
            observer.observe(ModelOutput {
                origin,
                request_id,
                update: ModelOutputUpdate::Committed {
                    item_id: item.0["id"].as_str().map(str::to_owned),
                    hash,
                },
            });
        }
        Ok((item, inserted))
    }

    async fn read_model_history_window(
        &self,
        id: &RequestId,
    ) -> Result<HistoryWindow, EngineError> {
        let span = tracing::debug_span!(target: "harness::runtime_cost", "read_model_history_window",
            request_id = %id.0, output_items = tracing::field::Empty);
        let store = self.store.clone();
        let request = id.clone();
        let identity = self.origin.clone();
        let contract = self.client.prepare_submission()?;
        blocking(move || {
            let state =
                store.context_request_state_for_transport(&request, &identity, &contract)?;
            tracing::Span::current().record("output_items", state.history.len());
            let mut items = Vec::with_capacity(state.history.len());
            let mut provenance = Vec::with_capacity(state.history.len());
            for (request, hash, item) in state.history {
                items.push(item);
                provenance.push((request, hash));
            }
            Ok(HistoryWindow {
                items,
                provenance,
                occurrences: state.occurrences,
                model: state.model,
                contract,
            })
        })
        .instrument(span)
        .await
    }

    async fn read_history(&self, id: &RequestId) -> Result<Vec<Item>, EngineError> {
        load_history(self.store.clone(), id.clone()).await
    }

    async fn read_recovery_history(
        &self,
        id: &RequestId,
    ) -> Result<Vec<crate::store::RecoveryItem>, EngineError> {
        let span = tracing::debug_span!(target: "harness::runtime_cost", "read_recovery_history", request_id = %id.0);
        let store = self.store.clone();
        let head = id.clone();
        blocking(move || store.recovery_history(&head))
            .instrument(span)
            .await
    }

    /// A model-facing Here child is admitted before its spawn tool returns.
    /// Do not send the child's first model request until the parent's actual
    /// function_call_output Item is durable in request history, then copy that
    /// exact Item (not the earlier claim-settlement record) into the snapshot.
    async fn await_here_invocation_output(
        &self,
        snapshot: &Option<RequestId>,
        cancellation: &mut watch::Receiver<bool>,
    ) -> Result<(), EngineError> {
        let agent_path = self.config.agent.clone();
        let store = self.store.clone();
        let Some(agent) = blocking(move || store.agent(&agent_path)).await? else {
            return Ok(());
        };
        if agent.fork_source["kind"] != "here" {
            return Ok(());
        }
        let Some(source_request) = agent.fork_source["invocation_request"].as_str() else {
            return Ok(());
        };
        let Some(call_id) = agent.fork_source["invocation_call_id"].as_str() else {
            return Ok(());
        };
        let Some(snapshot) = snapshot.clone().or(agent.head_request) else {
            return Err(EngineError::MissingHereSnapshot);
        };
        let source_request = RequestId(source_request.to_owned());
        let call_id = CallId(call_id.to_owned());
        loop {
            let store = self.store.clone();
            let source = source_request.clone();
            let target = snapshot.clone();
            let call = call_id.clone();
            if blocking(move || store.copy_call_output_if_persisted(&source, &target, &call))
                .await?
            {
                return Ok(());
            }
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                changed = cancellation.changed() => {
                    if changed.is_err() || *cancellation.borrow() {
                        return Err(EngineError::Cancelled { head_request: Some(snapshot.clone()) });
                    }
                }
            }
        }
    }

    async fn project_model_history(
        &self,
        provider: &dyn Provider,
        items: &mut [Item],
        occurrences: &mut [Option<crate::context::Occurrence>],
        provenance: Option<&[(RequestId, ItemHash)]>,
        source: &RequestId,
    ) -> Result<Vec<bool>, EngineError> {
        let mut changed = vec![false; items.len()];
        let mut selected = Vec::new();
        if provider
            .retained_model_outputs()
            .is_some_and(|policy| std::ptr::eq(policy.0, self.store.as_ref()))
            && items.iter().enumerate().all(|(index, item)| {
                if !crate::store::is_tool_output(item) {
                    return true;
                }
                let Some(operation) = occurrences
                    .get(index)
                    .and_then(Option::as_ref)
                    .and_then(|occurrence| occurrence.output_operation.as_ref())
                else {
                    return false;
                };
                selected.push(index);
                item.0["call_id"] == operation.call.0
            })
        {
            if !selected.is_empty() {
                let batch = selected
                    .iter()
                    .map(|&index| occurrences[index].take().unwrap())
                    .collect::<Vec<_>>();
                let store = self.store.clone();
                let (batch, projections) = blocking(move || {
                    let projections = store.project_retained_outputs(&batch)?;
                    Ok((batch, projections))
                })
                .await
                .map_err(|error| match error {
                    EngineError::Store(error) => EngineError::from(
                        crate::provider::ProviderError::Tool(error.to_string().into()),
                    ),
                    error => error,
                })?;
                for ((index, original), projection) in
                    selected.into_iter().zip(batch).zip(projections)
                {
                    occurrences[index] = Some(if let Some(projection) = projection {
                        let (item, occurrence) = projection.into_parts();
                        items[index] = item;
                        changed[index] = true;
                        occurrence
                    } else {
                        original
                    });
                }
            }
            return Ok(changed);
        }

        // A custom provider may select any item and name a specific annotation.
        // Preserve callback order, including refusal before the next callback.
        for (index, (item, occurrence)) in items.iter_mut().zip(occurrences).enumerate() {
            let request = provenance
                .map(|rows| &rows[index].0)
                .or_else(|| occurrence.as_ref().map(|row| &row.request))
                .unwrap_or(source);
            let issuing_request = occurrence
                .as_ref()
                .and_then(|occurrence| occurrence.output_operation.as_ref())
                .map_or(request, |operation| &operation.request);
            if occurrence
                .as_ref()
                .is_some_and(|row| row.has_tool_text_edit())
            {
                continue;
            }
            let Some(candidate) = provider.model_visible_item(issuing_request, item)? else {
                continue;
            };
            let original = occurrence.take().ok_or_else(|| {
                StoreError::Context(crate::context::ContextError::Replay(
                    crate::context::ContextReplayRejection::InvalidMembership,
                ))
            })?;
            let store = self.store.clone();
            let projected =
                blocking(move || store.qualify_model_visible_item(&original, &candidate)).await?;
            let (projected_item, projected_occurrence) = projected.into_parts();
            *item = projected_item;
            *occurrence = Some(projected_occurrence);
            changed[index] = true;
        }
        Ok(changed)
    }

    async fn compact_window(
        &self,
        source: &RequestId,
        mut window: HistoryWindow,
        pending: &[PendingCall],
        usage: &Usage,
        direct_inputs: usize,
        cancellation: watch::Receiver<bool>,
    ) -> Result<Option<RequestId>, EngineError> {
        let issued_occurrences = window.occurrences.clone();
        // Direct inputs were already committed atomically with this request.
        // Keep their exact occurrences outside the earlier history, including
        // when their bytes equal a message that the handoff also retains.
        let mut direct = Vec::with_capacity(direct_inputs);
        if direct_inputs != 0 {
            let items = std::mem::take(&mut window.items);
            let occurrences = std::mem::take(&mut window.occurrences);
            for (item, occurrence) in items.into_iter().zip(occurrences) {
                match occurrence {
                    Some(occurrence)
                        if occurrence.request == *source
                            && (occurrence.position as usize) < direct_inputs =>
                    {
                        direct.push((item, occurrence));
                    }
                    other => {
                        window.items.push(item);
                        window.occurrences.push(other);
                    }
                }
            }
            if direct.len() != direct_inputs {
                return Err(StoreError::InvalidProviderEvidence(source.clone()).into());
            }
        }
        let history = &window.items;
        let model = window.model.as_deref().unwrap_or(&self.config.model);
        if self.compaction_strategy == CompactionStrategy::PlainText {
            let store = self.store.clone();
            let request = source.clone();
            let attempted =
                blocking(move || store.last_text_compaction_attempt_bytes(&request)).await?;
            if attempted.is_some_and(|previous| {
                serde_json::to_vec(history)
                    .expect("Item serialization is infallible")
                    .len()
                    < previous.saturating_add(previous / 4)
            }) {
                return Ok(None);
            }
        }
        let pending_operations = pending
            .iter()
            .map(|call| call.operation.clone())
            .collect::<Vec<_>>();
        let selected = self
            .store
            .select_operation_occurrences(&window.occurrences, &pending_operations)?;
        let pending_positions = selected
            .iter()
            .map(|(position, _)| *position)
            .collect::<Vec<_>>();
        let pending_occurrences = selected
            .into_iter()
            .map(|(_, occurrence)| occurrence)
            .collect::<Vec<_>>();
        let pending_items = pending_occurrences
            .iter()
            .map(|occurrence| occurrence.item.clone())
            .collect::<Vec<_>>();
        let effective_effort = history
            .iter()
            .rev()
            .find_map(Item::configuration_effort)
            .ok_or(EngineError::MissingEffortPin)?;
        let server_response = std::sync::Mutex::new(None::<ServerCompactionResponse>);
        let route = window.contract.response_contract().0;
        let server_compact = |input: CompactionInput| -> ServerCompactFuture<'_> {
            let server_response = &server_response;
            let cancellation = cancellation.clone();
            Box::pin(async move {
                let request_provider = self
                    .snapshot_provider()
                    .await
                    .map_err(|error| CompactError::Failed(error.to_string()))?;
                let request = ResponsesRequest {
                    input: input.items,
                    instructions: self
                        .request_instructions(request_provider.as_ref())
                        .to_owned(),
                    tools: self
                        .compose_tools(None, &request_provider.tool_manifest(route), route)
                        .map_err(|error| CompactError::Failed(error.to_string()))?,
                    tools_allowed: None,
                    model: model.to_owned(),
                    pinned_effort: effective_effort,
                    session_id: self.config.session_id.clone(),
                    prompt_cache_comparison: None,
                };
                let prepared = self
                    .prepare_compaction_submission(
                        source,
                        request,
                        input.occurrences,
                        crate::store::ProviderRequestPurpose::ServerCompaction,
                    )
                    .await
                    .map_err(|error| CompactError::Failed(error.to_string()))?;
                let provider_request = prepared.request_id().clone();
                let turn = self
                    .execute_compaction_submission(prepared, cancellation, source)
                    .await
                    .map_err(|error| CompactError::Failed(error.to_string()))?;
                if !turn.items.iter().any(|item| item.0["type"] == "compaction") {
                    return Err(CompactError::Failed(
                        "server response lacks compaction item".into(),
                    ));
                }
                *server_response
                    .lock()
                    .expect("server response lock poisoned") =
                    Some(ServerCompactionResponse { provider_request });
                Ok(turn.items)
            })
        };
        let summary_response = std::sync::Mutex::new(None::<(String, Usage)>);
        let text_turn = |mut input: CompactionInput| -> ServerCompactFuture<'_> {
            let summary_response = &summary_response;
            let cancellation = cancellation.clone();
            Box::pin(async move {
                let request_provider = self
                    .snapshot_provider()
                    .await
                    .map_err(|error| CompactError::Failed(error.to_string()))?;
                self.project_model_history(
                    request_provider.as_ref(),
                    &mut input.items,
                    &mut input.occurrences,
                    None,
                    source,
                )
                .await
                .map_err(|error| CompactError::Failed(error.to_string()))?;
                let prepared = self
                    .prepare_compaction_submission(
                        source,
                        ResponsesRequest {
                            input: input.items,
                            instructions: self
                                .request_instructions(request_provider.as_ref())
                                .to_owned(),
                            tools: vec![].into(),
                            tools_allowed: Some(vec![]),
                            model: model.to_owned(),
                            pinned_effort: effective_effort,
                            session_id: self.config.session_id.clone(),
                            prompt_cache_comparison: None,
                        },
                        input.occurrences,
                        crate::store::ProviderRequestPurpose::TextSummary,
                    )
                    .await
                    .map_err(|error| CompactError::Failed(error.to_string()))?;
                let turn = self
                    .execute_compaction_submission(prepared, cancellation, source)
                    .await
                    .map_err(|error| CompactError::Failed(error.to_string()))?;
                *summary_response
                    .lock()
                    .expect("summary response lock poisoned") =
                    Some((turn.response_id.clone(), turn.usage.clone()));
                Ok(turn.items)
            })
        };
        // Server does not request typed turns; the capability is reserved for
        // other strategies and must not silently call an unforced model turn.
        let typed_turn = |_instructions: String,
                          _tool: ToolName,
                          _schema: serde_json::Value|
         -> TypedTurnFuture<'_> {
            Box::pin(async {
                Err(CompactError::Failed(
                    "typed turn requires a forced-tool transport".into(),
                ))
            })
        };
        let context = CompactContext {
            items: history,
            usage,
            pending_calls: &pending_items,
            pending_positions: &pending_positions,
            pending_occurrences: &pending_occurrences,
            occurrences: &window.occurrences,
            effort: effective_effort,
            server_compact: &server_compact,
            typed_turn: &typed_turn,
            text_turn: &text_turn,
        };
        let result = match self.compaction_strategy {
            CompactionStrategy::Server => Server.compact(context).await,
            CompactionStrategy::PlainText => PlainText.compact(context).await,
        };
        if *cancellation.borrow() || cancellation.has_changed().is_err() {
            return Err(EngineError::Cancelled {
                head_request: Some(source.clone()),
            });
        }
        let mut window = match self.compaction_strategy {
            CompactionStrategy::Server => result?,
            CompactionStrategy::PlainText => match result {
                Ok(window) => window,
                Err(error) => {
                    let detail: String = error.to_string().chars().take(256).collect();
                    self.record_text_compaction_attempt(
                        source,
                        "failed",
                        history,
                        None,
                        &summary_response,
                        Some(&detail),
                    )
                    .await?;
                    return Ok(None);
                }
            },
        };
        if self.compaction_strategy == CompactionStrategy::PlainText {
            let old_bytes = serde_json::to_vec(history)
                .expect("Item serialization is infallible")
                .len();
            let new_bytes = serde_json::to_vec(&window.items)
                .expect("Item serialization is infallible")
                .len();
            if new_bytes.saturating_mul(5) > old_bytes.saturating_mul(4) {
                self.record_text_compaction_attempt(
                    source,
                    "no_progress",
                    history,
                    Some(new_bytes),
                    &summary_response,
                    None,
                )
                .await?;
                return Ok(None);
            }
        }
        let request = RequestId(uuid::Uuid::new_v4().to_string());
        let window_bytes = (self.compaction_strategy == CompactionStrategy::PlainText).then(|| {
            serde_json::to_vec(&window.items)
                .expect("Item serialization is infallible")
                .len()
        });
        for (item, occurrence) in direct {
            window.retained.push((window.items.len(), occurrence));
            window.items.push(item);
        }
        let store = self.store.clone();
        let source_for_write = source.clone();
        let successor = request.clone();
        let branch = self.config.agent.0.clone();
        let pending_operations = pending
            .iter()
            .filter(|call| call.wait.is_none() && call.scheduling == ToolScheduling::Async)
            .map(|call| call.operation.clone())
            .collect::<Vec<_>>();
        let identity = self.embedded_identity();
        let server_response = server_response
            .into_inner()
            .expect("server response lock poisoned");
        blocking(move || {
            store.write_compaction_request_with_evidence(
                &successor,
                &source_for_write,
                &branch,
                &window.items,
                &window.retained,
                &window.generated,
                &issued_occurrences,
                &pending_operations,
                identity.as_ref(),
                server_response.as_ref(),
            )
        })
        .await?;
        if self.compaction_strategy == CompactionStrategy::PlainText {
            self.record_text_compaction_attempt(
                source,
                "applied",
                history,
                window_bytes,
                &summary_response,
                None,
            )
            .await?;
        }
        Ok(Some(request))
    }

    async fn prepare_compaction_submission(
        &self,
        source: &RequestId,
        request: ResponsesRequest,
        occurrences: Vec<Option<crate::context::Occurrence>>,
        purpose: crate::store::ProviderRequestPurpose,
    ) -> Result<PreparedProviderRequest, EngineError> {
        let contract = self.client.prepare_submission()?;
        let local = RequestId(uuid::Uuid::new_v4().to_string());
        let source = source.clone();
        // Auxiliary attempts have their own storage slot. The actor branch is
        // reserved for the next conversation window; issuance owns the role.
        let branch = format!("harness:provider:{}", local.0);
        let store = self.store.clone();
        blocking(move || {
            store.create_request(&local, Some(&source), &branch)?;
            store
                .prepare_provider_request(
                    &source,
                    &local,
                    request,
                    &occurrences,
                    None,
                    contract,
                    purpose,
                )
                .map_err(StoreError::from)
        })
        .await
    }

    /// Compaction requests retain streamed facts but never dispatch provider effects.
    async fn execute_compaction_submission(
        &self,
        mut prepared: PreparedProviderRequest,
        mut cancellation: watch::Receiver<bool>,
        cancellation_head: &RequestId,
    ) -> Result<ResponsesTurn, EngineError> {
        let issued = prepared.issuer().clone();
        let request = prepared.request_id().clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let mut transport_observation = prepared
            .take_transport_observation()
            .expect("fresh prepared request receipt");
        let mut create = Box::pin(self.client.create_streaming(prepared, tx));
        let mut stream_open = true;
        let result = loop {
            if *cancellation.borrow() || cancellation.has_changed().is_err() {
                break Err(EngineError::Cancelled {
                    head_request: Some(cancellation_head.clone()),
                });
            }
            tokio::select! {
                result = &mut create => break result.map_err(EngineError::from),
                changed = cancellation.changed() => {
                    if changed.is_err() || *cancellation.borrow() {
                        break Err(EngineError::Cancelled { head_request: Some(cancellation_head.clone()) });
                    }
                }
                event = rx.recv(), if stream_open => match event {
                    Some(StreamEvent::CompletedItem(done)) => {
                        if let Err(error) = self.retain_provider_item(&issued, done).await {
                            break Err(error);
                        }
                    }
                    Some(StreamEvent::Delta { .. }) => {}
                    None => stream_open = false,
                }
            }
        };
        drop(create);
        let retained_tail = self.retain_provider_tail(&issued, &request, &mut rx).await;
        let retained_observation = self
            .retain_transport_receipt(&request, &mut transport_observation)
            .await;
        match result {
            Ok(turn) => {
                let store = self.store.clone();
                let recorded = turn.clone();
                blocking(move || store.record_provider_turn(&issued, &recorded)).await?;
                retained_tail?;
                retained_observation?;
                Ok(turn)
            }
            Err(error) => {
                let state = match &error {
                    EngineError::Cancelled { .. } => {
                        crate::store::ProviderResponseState::Interrupted
                    }
                    EngineError::Transport(error) => error.failure_kind().provider_response_state(),
                    _ => crate::store::ProviderResponseState::Failed,
                };
                let store = self.store.clone();
                let stopped_request = request.clone();
                let stopped =
                    blocking(move || store.stop_provider_response(&stopped_request, state)).await;
                let mut cause = error;
                if let Err(source) = retained_tail {
                    cause = cause.with_secondary(
                        RoundFailureStage::ProviderTailRecording,
                        Some(request.clone()),
                        source,
                    );
                }
                if let Err(source) = retained_observation {
                    cause = cause.with_secondary(
                        RoundFailureStage::ProviderTailRecording,
                        Some(request.clone()),
                        source,
                    );
                }
                if let Err(source) = stopped {
                    cause = cause.with_secondary(
                        RoundFailureStage::ProviderResponseSettlement,
                        Some(request),
                        source,
                    );
                }
                Err(cause)
            }
        }
    }

    async fn record_text_compaction_attempt(
        &self,
        source: &RequestId,
        outcome: &str,
        history: &[Item],
        window_bytes: Option<usize>,
        summary_response: &std::sync::Mutex<Option<(String, Usage)>>,
        error: Option<&str>,
    ) -> Result<(), EngineError> {
        let source_bytes = serde_json::to_vec(history)
            .expect("Item serialization is infallible")
            .len();
        let response = summary_response
            .lock()
            .expect("summary response lock poisoned")
            .clone();
        let payload = json!({
            "outcome": outcome,
            "source_bytes": source_bytes,
            "window_bytes": window_bytes,
            "summary_response_id": response.as_ref().map(|(id, _)| id),
            "summary_usage": response.as_ref().map(|(_, usage)| usage),
            "error": error,
        });
        let store = self.store.clone();
        let request = source.clone();
        blocking(move || {
            store
                .record_event(Some(&request), "compaction_attempt", &payload)
                .map(|_| ())
        })
        .await
    }
}

async fn load_history(store: Arc<Store>, id: RequestId) -> Result<Vec<Item>, EngineError> {
    let span =
        tracing::debug_span!(target: "harness::runtime_cost", "load_history", request_id = %id.0);
    blocking(move || {
        Ok(store
            .context_history(&id)?
            .into_iter()
            .map(|(_, _, item)| item)
            .collect())
    })
    .instrument(span)
    .await
}

fn remove_matching_item(persisted: &mut Vec<Item>, item: &Item) -> bool {
    let Some(index) = persisted.iter().position(|candidate| candidate == item) else {
        return false;
    };
    persisted.remove(index);
    true
}

fn is_finalize_call(item: &Item) -> bool {
    item.0["type"] == "function_call" && item.0["name"] == FINALIZE_TOOL_NAME
}

fn is_final(
    turn: &ResponsesTurn,
    finalized: bool,
    profile: crate::transport::ResponseFinality,
) -> bool {
    if finalized {
        return turn.items.iter().any(is_finalize_call);
    }
    match profile {
        crate::transport::ResponseFinality::ExplicitPhase => turn
            .items
            .iter()
            .any(|item| item.0["phase"] == "final_answer"),
        crate::transport::ResponseFinality::CompletedAssistantText => {
            !turn.items.iter().any(|item| {
                matches!(
                    item.0["type"].as_str(),
                    Some("function_call" | "custom_tool_call")
                )
            }) && turn.items.iter().any(|item| {
                item.0["type"] == "message"
                    && item.0["role"] == "assistant"
                    && item
                        .0
                        .get("status")
                        .is_none_or(|status| status == "completed")
                    && item.0["content"].as_array().is_some_and(|content| {
                        content
                            .iter()
                            .any(|part| part["type"] == "output_text" && part["text"].is_string())
                    })
            })
        }
    }
}

#[cfg(test)]
mod response_finality_tests {
    use super::*;
    #[test]
    fn issued_finality_keeps_phase_text_calls_and_finalize_distinct() {
        use crate::transport::ResponseFinality::{CompletedAssistantText, ExplicitPhase};
        let message = Item(
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}),
        );
        let mut turn = ResponsesTurn {
            response_id: "response".into(),
            items: vec![message.clone()],
            usage: Usage::default(),
        };
        assert!(is_final(&turn, false, CompletedAssistantText));
        assert!(!is_final(&turn, false, ExplicitPhase));
        assert!(!is_final(&turn, true, CompletedAssistantText));
        assert!(message.0.get("phase").is_none());
        for status in ["in_progress", "incomplete"] {
            let mut partial = message.clone();
            partial.0["status"] = json!(status);
            assert!(!is_final(
                &ResponsesTurn {
                    items: vec![partial],
                    ..turn.clone()
                },
                false,
                CompletedAssistantText
            ));
        }
        let mut completed = message.clone();
        completed.0["status"] = json!("completed");
        assert!(is_final(
            &ResponsesTurn {
                items: vec![completed],
                ..turn.clone()
            },
            false,
            CompletedAssistantText
        ));
        turn.items.push(Item(
            json!({"type":"function_call","name":"tool","call_id":"call","arguments":"{}"}),
        ));
        assert!(!is_final(&turn, false, CompletedAssistantText));
        turn.items = vec![Item(
            json!({"type":"reasoning","content":[{"type":"reasoning_text","text":"thought"}]}),
        )];
        assert!(!is_final(&turn, false, CompletedAssistantText));
        turn.items = vec![Item(
            json!({"type":"message","role":"user","content":[{"type":"output_text","text":"not final"}]}),
        )];
        assert!(!is_final(&turn, false, CompletedAssistantText));
        turn.items = vec![Item(
            json!({"type":"message","role":"assistant","phase":"final_answer","content":[]}),
        )];
        assert!(is_final(&turn, false, ExplicitPhase));
        assert!(!is_final(&turn, false, CompletedAssistantText));
        turn.items = vec![Item(
            json!({"type":"function_call","name":"finalize","call_id":"final","arguments":"{}"}),
        )];
        assert!(is_final(&turn, true, CompletedAssistantText));
    }
}

/// `until` is elapsed seconds, never a wall-clock timestamp. Strict schema
/// requires the nullable field on the wire; direct calls may omit it.
fn yield_tool_schema(route: crate::transport::ResponsesRoute) -> serde_json::Value {
    let mut tool = json!({"type":"function","name":"yield","strict":true,
        "description":"Park until an owned tool result, user or worker input, cancellation, or optional maximum duration. until is seconds; null waits for the first event. Timeout leaves pending jobs running.",
        "parameters":{"type":"object","properties":{"until":{"anyOf":[{"type":"number","minimum":0},{"type":"null"}]}},"required":["until"],"additionalProperties":false}});
    if route == crate::transport::ResponsesRoute::DeepSeek {
        tool.as_object_mut().unwrap().remove("strict");
        tool["description"] = json!(
            "Park until a tool result, user or worker input, cancellation, or timeout in seconds. Omit until to wait for the first event. A timeout leaves jobs running."
        );
        tool["parameters"]["properties"]["until"] = json!({"type":"number","minimum":0});
        tool["parameters"]["required"] = json!([]);
    }
    tool
}

fn yield_deadline(input: &ToolInput) -> Result<Option<tokio::time::Instant>, EngineError> {
    let ToolInput::Function(value) = input else {
        return Err(EngineError::InvalidYieldArguments);
    };
    let object = value
        .as_object()
        .ok_or(EngineError::InvalidYieldArguments)?;
    if object.keys().any(|name| name != "until") {
        return Err(EngineError::InvalidYieldArguments);
    }
    let Some(value) = object.get("until").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let seconds = value.as_f64().ok_or(EngineError::InvalidYieldArguments)?;
    let duration = std::time::Duration::try_from_secs_f64(seconds)
        .map_err(|_| EngineError::InvalidYieldArguments)?;
    tokio::time::Instant::now()
        .checked_add(duration)
        .map(Some)
        .ok_or(EngineError::InvalidYieldArguments)
}

async fn await_cancellation(cancellation: &mut watch::Receiver<bool>) {
    loop {
        if *cancellation.borrow() {
            return;
        }
        if cancellation.changed().await.is_err() {
            return;
        }
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, EngineError> {
    let span = tracing::Span::current();
    let dispatcher = tracing::dispatcher::get_default(Clone::clone);
    let queued_at = tracing::enabled!(target: "harness::runtime_cost", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatcher, || {
            span.in_scope(|| {
                if let Some(queued_at) = queued_at {
                    tracing::debug!(target: "harness::runtime_cost",
                        blocking_pool_wait_ns = queued_at.elapsed().as_nanos() as u64,
                        "Store worker started");
                }
                f()
            })
        })
    })
    .await
    .map_err(|_| EngineError::StoreTask)?
    .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    mod preparation_refusal_tests {
        use super::*;
        include!("engine/preparation_refusal_tests.rs");
    }
    use super::*;
    use crate::agents::{AgentInvocation, AgentToolService, dispatch_agent_verb};

    fn empty_mailbox() -> tokio::sync::mpsc::UnboundedReceiver<Envelope> {
        let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        receiver
    }
    use crate::provider::ProviderError;
    use crate::transport::{TransportError, Usage};
    use async_trait::async_trait;
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::sync::Mutex;
    use tokio::sync::Notify;

    #[derive(Clone)]
    struct FakeAuth;
    impl Auth for FakeAuth {
        fn admission(
            &self,
        ) -> std::result::Result<
            crate::transport::NativeTransportAdmission,
            crate::transport::TransportError,
        > {
            crate::transport::NativeTransportAdmission::chatgpt_plan(std::path::PathBuf::from(
                "/offline/synthetic-credential",
            ))
        }
        fn access(&self) -> Result<String, TransportError> {
            Ok("unused".into())
        }
    }

    #[tokio::test]
    async fn engine_retains_completion_issued_format_without_reclassifying_body() {
        struct Formatted(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait]
        impl Provider for Formatted {
            async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
                unreachable!()
            }
            fn tools(&self) -> Vec<Value> {
                vec![]
            }
            async fn complete_call(
                &self,
                _: &str,
                _: crate::item::ToolInput,
                _: crate::provider::CallContext,
            ) -> crate::provider::ProviderCompletion {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut completion = crate::provider::ProviderCompletion::unedited(Ok(
                    json!({"nativeResult":{"opaque":"issuer-owned"}}),
                ));
                completion.output_format = crate::provider::OutputFormat::NativeReceiptV1;
                completion
            }
        }
        let store = Arc::new(Store::memory().unwrap());
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let request = RequestId("format-engine".into());
        let invocation = Item(
            json!({"type":"function_call","call_id":"format-call","name":"formatted","arguments":"{}"}),
        );
        store
            .write_request(
                &request,
                None,
                "/root",
                &[invocation.clone()],
                StoredUsage::default(),
            )
            .unwrap();
        let engine = Engine::<FakeAuth, Formatted, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(Default::default()),
            },
            store.clone(),
            scheduler.clone(),
            Arc::new(Formatted(count.clone())),
            EngineConfig {
                instructions: "test".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "formats".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let mut pending = Vec::new();
        engine
            .dispatch_completed_item(invocation, &request, &mut pending)
            .await
            .unwrap();
        let operation = pending.first().unwrap().operation.clone();
        let output = scheduler.wait(&operation).await.unwrap();
        engine
            .persist_output(&operation, ToolKind::Function, &output, &request, &request)
            .await
            .unwrap();
        let recorded = store
            .replay_tool_output_operation(&operation)
            .unwrap()
            .unwrap();
        assert_eq!(
            recorded.output_format,
            crate::provider::OutputFormat::NativeReceiptV1
        );
        assert_eq!(
            recorded.item.output_format().unwrap(),
            recorded.output_format
        );
        assert_eq!(
            engine
                .read_settled_output(&operation, &request)
                .await
                .unwrap(),
            recorded.item
        );
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn terminal_publication_and_reopen_preserve_opaque_legacy_outputs() {
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let directory = Directory(
            std::env::temp_dir().join(format!("harness-opaque-result-{}", uuid::Uuid::new_v4())),
        );
        std::fs::create_dir(&directory.0).unwrap();
        let path = directory.0.join("store.sqlite");
        let store = Arc::new(Store::open(&path).unwrap());
        let mut retained = Vec::new();
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(Default::default()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "test".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "opaque".into(),
                agent: AgentPath("/root".into()),
            },
        );
        for (index, output) in [
            crate::turn::JobOutput::Completed(Ok(json!("plain result"))),
            crate::turn::JobOutput::Completed(Ok(
                json!({"result":{"secret":1},"items":[1,2],"receipt":"ordinary data"}),
            )),
            crate::turn::JobOutput::Completed(Err("plain refusal".into())),
        ]
        .into_iter()
        .enumerate()
        {
            let request = RequestId(format!("opaque-{index}"));
            let call = CallId(format!("call-{index}"));
            store.write_request(&request,None,"/root",&[Item(json!({"type":"function_call","call_id":call.0,"name":"echo","arguments":"{}"}))],StoredUsage::default()).unwrap();
            let operation = store.claim(&call, &request).unwrap();
            engine
                .persist_output(&operation, ToolKind::Function, &output, &request, &request)
                .await
                .unwrap();
            let original = Item::tool_output(&call, ToolKind::Function, &output);
            assert_eq!(
                engine
                    .read_settled_output(&operation, &request)
                    .await
                    .unwrap(),
                original
            );
            assert_eq!(
                store.retained_output_format(&operation).unwrap(),
                Some(crate::provider::OutputFormat::LegacyOpaque)
            );
            retained.push((operation, original));
        }
        drop(engine);
        drop(store);
        let store = Arc::new(Store::open(&path).unwrap());
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(Default::default()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "test".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "reopen".into(),
                agent: AgentPath("/root".into()),
            },
        );
        for (operation, original) in retained {
            assert_eq!(
                engine
                    .read_settled_output(&operation, &operation.request)
                    .await
                    .unwrap(),
                original
            );
            assert!(store.model_output_projection(&operation).unwrap().is_none());
        }
    }

    struct Replay {
        requests: Arc<Mutex<Vec<ResponsesRequest>>>,
        turns: Mutex<std::collections::VecDeque<ResponsesTurn>>,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for Replay {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            request: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            let request = request.request().clone();
            self.requests.lock().unwrap().push(request);
            self.turns
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| TransportError::Stream("replay exhausted".into()))
        }
    }

    struct EffortSettlementBarrier {
        replay: Replay,
        release_first_turn: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for EffortSettlementBarrier {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            request: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            self.replay.create(request).await
        }

        async fn create_streaming(
            &self,
            request: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let mut response_output_indices = 0_u64..;
            let turn = self.replay.create(request).await?;
            for item in &turn.items {
                let _ = sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(item.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                }).await;
            }
            let release = { self.release_first_turn.lock().await.take() };
            if let Some(release) = release {
                release
                    .await
                    .map_err(|_| TransportError::Stream("effort turn gate dropped".into()))?;
            }
            Ok(turn)
        }
    }

    async fn inherited_claim_fixture() -> (Arc<Store>, RequestId, RequestId, CallId) {
        let store = Arc::new(Store::memory().unwrap());
        let parent = AgentPath("/root".into());
        let child = AgentPath("/root/child".into());
        let source_head = RequestId("inherited-parent-head".into());
        let snapshot = RequestId("inherited-child-snapshot".into());
        let call_id = CallId("inherited-call".into());
        store.create_request(&source_head, None, &parent.0).unwrap();
        store
            .append_items(
                &source_head,
                &[Item(json!({
                    "type":"function_call",
                    "call_id":call_id.0,
                    "name":"slow",
                    "async":true,
                    "arguments":"{}"
                }))],
            )
            .unwrap();
        store.set_effort(&source_head, Effort::Low).unwrap();
        store
            .admit_agent(
                &parent,
                None,
                Some(&source_head),
                &json!({}),
                &json!({"kind":"root"}),
            )
            .unwrap();
        store.claim(&call_id, &source_head).unwrap();
        store
            .admit_here_agent_with_snapshot(
                &child,
                &parent,
                &snapshot,
                &json!({}),
                &parent.0,
                &child.0,
                "AtBoundary",
                &Item(json!({
                    "type":"message","role":"assistant","content":[{
                        "type":"output_text","text":"NEW_TASK"
                    }]
                })),
            )
            .unwrap();
        let child_claims = store.claims_on(&snapshot).unwrap();
        assert_eq!(child_claims.len(), 1);
        assert_eq!(child_claims[0].call_id, call_id);
        assert_eq!(child_claims[0].request, snapshot);
        (store, source_head, snapshot, call_id)
    }

    #[tokio::test]
    async fn inherited_settled_legacy_outcome_refuses_before_provider_request() {
        for already_in_history in [false, true] {
            let (store, source, snapshot, call) = inherited_claim_fixture().await;
            let operation = store.operation_for_request(&source, &call).unwrap();
            let output = Item::tool_output(
                &call,
                ToolKind::Function,
                &crate::turn::JobOutput::Completed(Ok(json!({"result":"legacy"}))),
            );
            store
                .write_output(&operation, &output, crate::store::TerminalOutcome::Success)
                .unwrap();
            if already_in_history {
                store
                    .append_operation_output(&operation, &snapshot, &snapshot)
                    .unwrap();
            }
            store
                .lock()
                .unwrap()
                .execute(
                    "UPDATE claims SET terminal_json=NULL WHERE state='settled'",
                    [],
                )
                .unwrap();
            let before = store.items(&snapshot).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let engine = Engine::<FakeAuth, Echo, _>::with_transport(
                Replay {
                    requests: requests.clone(),
                    turns: Mutex::new(Default::default()),
                },
                store.clone(),
                Arc::new(JobScheduler::new(1).unwrap()),
                Arc::new(Echo),
                EngineConfig {
                    instructions: "instruction".into(),
                    tools: vec![],
                    model: "test".into(),
                    effort: Effort::Low,
                    session_id: "legacy-child".into(),
                    agent: AgentPath("/root/child".into()),
                },
            );
            assert_ne!(operation.origin, engine.origin);
            let (_cancel, cancellation) = watch::channel(false);
            assert!(matches!(
                engine.run(Some(snapshot.clone()), vec![], cancellation, empty_mailbox()).await,
                Err(EngineError::Store(StoreError::UnsupportedReplayOutcome { operation: refused })) if refused == operation
            ));
            assert!(requests.lock().unwrap().is_empty());
            assert_eq!(store.items(&snapshot).unwrap(), before);
            assert_eq!(
                store.replay_output_operation(&operation).unwrap(),
                Some(output)
            );
        }
    }

    #[tokio::test]
    async fn retained_wait_lookup_is_cancel_responsive_and_fences_none() {
        struct Lookup {
            cancel: watch::Sender<bool>,
            block: bool,
        }
        #[async_trait]
        impl Provider for Lookup {
            async fn retained_output(
                &self,
                _: &str,
                _: &ToolInput,
                _: &OperationId,
            ) -> Result<Option<crate::provider::RetainedOutput>, ProviderError> {
                self.cancel.send(true).unwrap();
                if self.block {
                    std::future::pending::<()>().await;
                }
                Ok(None)
            }
            async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
                panic!("cancelled wait cannot execute provider work")
            }
            fn tools(&self) -> Vec<Value> {
                vec![]
            }
        }
        for block in [true, false] {
            let store = Arc::new(Store::memory().unwrap());
            let request = RequestId("cancel-retained-wait".into());
            store.create_request(&request, None, "/root").unwrap();
            let item = Item(
                json!({"type":"function_call","call_id":"wait","name":"wait_agent","arguments":"{}"}),
            );
            store.append_items(&request, &[item.clone()]).unwrap();
            let (cancel, mut cancellation) = watch::channel(false);
            let provider = Arc::new(Lookup { cancel, block });
            let engine = Engine::<FakeAuth, Lookup, _>::with_transport(
                Replay {
                    requests: Arc::new(Mutex::new(vec![])),
                    turns: Mutex::new(Default::default()),
                },
                store.clone(),
                Arc::new(JobScheduler::new(1).unwrap()),
                provider.clone(),
                EngineConfig {
                    instructions: "test".into(),
                    tools: vec![],
                    model: "test".into(),
                    effort: Effort::Low,
                    session_id: "test".into(),
                    agent: AgentPath("/root".into()),
                },
            );
            let mut issued = Vec::new();
            assert!(matches!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    engine.dispatch_with_provider(
                        item,
                        &request,
                        provider,
                        None,
                        &mut cancellation,
                        &mut issued,
                    )
                )
                .await
                .unwrap(),
                Err(EngineError::Cancelled { .. })
            ));
            assert_eq!(issued.len(), 1);
            engine
                .cancel_pending(&issued, crate::provider::CancellationCause::Unknown)
                .await
                .unwrap();
            assert_eq!(
                store.claims_on(&request).unwrap()[0].state,
                crate::store::ClaimState::Interrupted
            );
        }
    }

    #[tokio::test]
    async fn retained_wait_counts_once_and_attaches_after_full_model_turn() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Retained(AtomicUsize);
        #[async_trait]
        impl Provider for Retained {
            async fn retained_output(
                &self,
                _: &str,
                _: &ToolInput,
                _: &OperationId,
            ) -> Result<Option<crate::provider::RetainedOutput>, ProviderError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(Some(crate::provider::RetainedOutput::terminal(
                    crate::turn::JobOutput::Completed(Ok(json!({"resumed_by":"user_input"}))),
                )))
            }
            async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
                panic!("retained wait cannot execute provider work")
            }
            fn tools(&self) -> Vec<Value> {
                vec![]
            }
        }
        let requests = Arc::new(Mutex::new(vec![]));
        let wait = Item(
            json!({"type":"function_call","call_id":"retained-wait","name":"wait_agent","arguments":"{}"}),
        );
        let following = Item(
            json!({"type":"message","role":"assistant","phase":"final_answer","content":"after wait call"}),
        );
        let provider = Arc::new(Retained(AtomicUsize::new(0)));
        let engine=Engine::<FakeAuth,Retained,_>::with_transport(
            Replay{requests:requests.clone(),turns:Mutex::new([turn("wait",vec![wait.clone(),following.clone()]),turn("final",vec![Item(json!({"type":"message","role":"assistant","phase":"final_answer","content":"done"}))])].into())},
            Arc::new(Store::memory().unwrap()),Arc::new(JobScheduler::new(1).unwrap()),provider.clone(),
            EngineConfig{instructions:"test".into(),tools:vec![],model:"test".into(),effort:Effort::Low,session_id:"test".into(),agent:AgentPath("/root".into())},
        );
        let (_cancel, cancellation) = watch::channel(false);
        let completion = engine
            .run(None, vec![], cancellation, empty_mailbox())
            .await
            .unwrap();
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let next = &requests[1].input;
        let call = next.iter().position(|item| item == &wait).unwrap();
        let model_item = next.iter().position(|item| item == &following).unwrap();
        let output = next
            .iter()
            .position(|item| {
                item.0["type"] == "function_call_output" && item.0["call_id"] == "retained-wait"
            })
            .unwrap();
        assert!(call < model_item && model_item < output);
        assert_eq!(
            completion
                .transcript
                .iter()
                .filter(|item| item.0["type"] == "function_call_output"
                    && item.0["call_id"] == "retained-wait")
                .count(),
            1
        );
    }

    struct Echo;
    #[async_trait]
    impl Provider for Echo {
        async fn call(&self, name: &str, args: Value) -> Result<Value, ProviderError> {
            Ok(json!({"tool":name,"args":args}))
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn engine_custom_stream_and_final_copy_dispatch_once_with_matching_output() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountRaw {
            calls: Arc<AtomicUsize>,
            inputs: Arc<Mutex<Vec<Value>>>,
        }
        #[async_trait]
        impl Provider for CountRaw {
            async fn call(&self, _name: &str, _input: Value) -> Result<Value, ProviderError> {
                unreachable!("custom input must not enter function dispatch")
            }
            async fn call_custom_with_context(
                &self,
                _name: &str,
                input: String,
                _context: crate::provider::CallContext,
            ) -> Result<Value, ProviderError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.inputs.lock().unwrap().push(Value::String(input));
                Ok(Value::String("raw result".into()))
            }
            fn tools(&self) -> Vec<Value> {
                vec![]
            }
        }

        let raw = "line 1\nquote \" slash \\ λ";
        let call = Item(json!({
            "type":"custom_tool_call", "call_id":"raw-call", "name":"cell", "input":raw
        }));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, CountRaw, _>::with_transport(
            Replay {
                requests: requests.clone(),
                turns: Mutex::new(
                    [
                        turn("raw-start", vec![call]),
                        turn(
                            "raw-finish",
                            vec![Item(json!({
                                "type":"message", "role":"assistant",
                                "phase":"final_answer", "content":"done"
                            }))],
                        ),
                    ]
                    .into(),
                ),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(CountRaw {
                calls: calls.clone(),
                inputs: inputs.clone(),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "custom-once".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let completion = engine
            .run(None, vec![], cancel_rx, empty_mailbox())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(*inputs.lock().unwrap(), vec![Value::String(raw.into())]);
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[1]
                .input
                .iter()
                .filter(|item| item.0["type"] == "custom_tool_call_output")
                .count(),
            1
        );
        assert!(
            sent[1]
                .input
                .iter()
                .any(|item| item.0["call_id"] == "raw-call"
                    && item.0["type"] == "custom_tool_call_output"
                    && item.0["output"] == "raw result")
        );
        assert_eq!(store.claims(&CallId("raw-call".into())).unwrap().len(), 1);
        assert_eq!(completion.turn.response_id, "raw-finish");
    }

    #[tokio::test]
    async fn engine_rejects_malformed_and_reserved_custom_calls_before_admission() {
        let store = Arc::new(Store::memory().unwrap());
        let request = RequestId("reject-custom".into());
        store.create_request(&request, None, "/root").unwrap();
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(std::collections::VecDeque::new()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "reject-custom".into(),
                agent: AgentPath("/root".into()),
            },
        );
        for item in [
            Item(json!({"type":"custom_tool_call","call_id":"missing-input","name":"cell"})),
            Item(json!({"type":"custom_tool_call","call_id":"bad-input","name":"cell","input":{}})),
            Item(
                json!({"type":"custom_tool_call","call_id":"reserved","name":"wait_agent","input":"{}"}),
            ),
            Item(
                json!({"type":"custom_tool_call","call_id":"reserved-finalize","name":"finalize","input":"{}"}),
            ),
            Item(json!({"type":"function_call","call_id":"","name":"echo","arguments":"{}"})),
        ] {
            assert!(matches!(
                engine
                    .dispatch_completed_item(item, &request, &mut Vec::new())
                    .await,
                Err(EngineError::InvalidFunctionCall)
            ));
        }
        assert!(store.claims_on(&request).unwrap().is_empty());
    }

    #[tokio::test]
    async fn engine_stream_rejects_malformed_custom_call_explicitly() {
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(
                    [turn(
                        "malformed-custom",
                        vec![Item(json!({
                            "type":"custom_tool_call", "call_id":"bad", "name":"cell", "input":{}
                        }))],
                    )]
                    .into(),
                ),
            },
            Arc::new(Store::memory().unwrap()),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "malformed-custom".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        assert!(matches!(
            engine.run(None, vec![], cancel_rx, empty_mailbox()).await,
            Err(EngineError::InvalidFunctionCall)
        ));
    }

    #[tokio::test]
    async fn engine_rejects_conflicting_stream_and_final_custom_copy() {
        struct MutatingCopy;
        #[async_trait]
        impl ResponsesTransport for MutatingCopy {
            fn response_contract(
                &self,
            ) -> Result<
                (
                    crate::transport::ResponsesRoute,
                    crate::transport::ResponsesProtocol,
                ),
                TransportError,
            > {
                Ok((
                    crate::transport::ResponsesRoute::ChatGptPlan,
                    crate::transport::ResponsesProtocol::Standard,
                ))
            }

            async fn create(
                &self,
                _request: PreparedProviderRequest,
            ) -> Result<ResponsesTurn, TransportError> {
                unreachable!("streaming entry point is used")
            }
            async fn create_streaming(
                &self,
                _request: PreparedProviderRequest,
                sink: tokio::sync::mpsc::Sender<StreamEvent>,
            ) -> Result<ResponsesTurn, TransportError> {
                let mut response_output_indices = 0_u64..;
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(Item(json!({
                    "type":"custom_tool_call","call_id":"same-id","name":"cell","input":"first"
                }))).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                .await
                .unwrap();
                Ok(turn(
                    "conflicting-final",
                    vec![Item(json!({
                        "type":"custom_tool_call","call_id":"same-id","name":"cell","input":"changed"
                    }))],
                ))
            }
        }
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            MutatingCopy,
            Arc::new(Store::memory().unwrap()),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "conflicting-copy".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let error = engine
            .run(None, vec![], cancel_rx, empty_mailbox())
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                EngineError::Store(StoreError::ConflictingProviderItem { index: 0, .. })
            ),
            "{error:?}"
        );
    }

    #[test]
    fn engine_rejects_durable_output_kind_or_identity_mismatch() {
        let call = CallId("custom-call".into());
        let custom = Item(json!({
            "type":"custom_tool_call_output","call_id":"custom-call","output":"raw result"
        }));
        assert!(validate_tool_output(&call, ToolKind::Custom, &custom).is_ok());
        for item in [
            Item(json!({"type":"function_call_output","call_id":"custom-call","output":"{}"})),
            Item(
                json!({"type":"custom_tool_call_output","call_id":"different","output":"raw result"}),
            ),
        ] {
            assert!(matches!(
                validate_tool_output(&call, ToolKind::Custom, &item),
                Err(EngineError::MismatchedToolOutput(_))
            ));
        }
    }

    #[tokio::test]
    async fn engine_terminal_claim_guards_replay_and_cleanup_output() {
        let store = Arc::new(Store::memory().unwrap());
        let origin = RequestId("first-terminal-origin".into());
        let delivery = RequestId("first-terminal-delivery".into());
        store.create_request(&origin, None, "/root").unwrap();
        store
            .create_request(&delivery, Some(&origin), "/root")
            .unwrap();
        let interrupted = CallId("interrupted-call".into());
        store.append_items(&origin, &[
            Item(json!({"type":"function_call","call_id":"interrupted-call","name":"cell","arguments":"{}"})),
            Item(json!({"type":"function_call","call_id":"cancelled-call","name":"cell","arguments":"{}"})),
        ]).unwrap();
        store.claim(&interrupted, &origin).unwrap();
        assert_eq!(store.interrupt_claim(&interrupted, &origin).unwrap(), 1);
        let cancelled = CallId("cancelled-call".into());
        store.claim(&cancelled, &origin).unwrap();
        let cancelled_output = Item::tool_output(
            &cancelled,
            ToolKind::Function,
            &crate::turn::JobOutput::Cancelled,
        );
        assert_eq!(
            store
                .write_output(
                    &store.claims(&cancelled).unwrap()[0].operation,
                    &cancelled_output,
                    crate::store::TerminalOutcome::Cancelled
                )
                .unwrap(),
            1
        );

        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(std::collections::VecDeque::new()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "first-terminal".into(),
                agent: AgentPath("/root".into()),
            },
        );
        for call in [&interrupted, &cancelled] {
            assert!(matches!(
                engine
                    .persist_output(
                        &store.claims(call).unwrap()[0].operation,
                        ToolKind::Function,
                        &crate::turn::JobOutput::Completed(Ok(json!({"late":"success"}))),
                        &delivery,
                        &origin,
                    )
                    .await,
                Err(EngineError::ClaimRecoveryConflict(_))
                    | Err(EngineError::Store(
                        StoreError::ConflictingReplayOutcome { .. }
                    ))
            ));
        }
        assert!(
            store.items(&delivery).unwrap().is_empty(),
            "no late success is appended"
        );
        assert_eq!(
            store.claims(&interrupted).unwrap()[0].state,
            crate::store::ClaimState::Interrupted
        );
        let cancelled_claims = store.claims(&cancelled).unwrap();
        let cancelled_claim = &cancelled_claims[0];
        assert_eq!(cancelled_claim.state, crate::store::ClaimState::Settled);
        assert_eq!(
            store
                .get_item(cancelled_claim.output.as_ref().unwrap())
                .unwrap(),
            Some(cancelled_output)
        );
        assert!(matches!(
            engine
                .retain_settled_output(
                    &store.claims(&interrupted).unwrap()[0].operation,
                    ToolKind::Function,
                    &crate::turn::JobOutput::Cancelled,
                    &origin,
                )
                .await,
            Err(EngineError::ClaimRecoveryConflict(_))
        ));
        assert!(matches!(
            engine
                .retain_settled_output(
                    &store.claims(&cancelled).unwrap()[0].operation,
                    ToolKind::Function,
                    &crate::turn::JobOutput::Completed(Ok(json!({"late":"success"}))),
                    &origin,
                )
                .await,
            Err(EngineError::Store(
                StoreError::ConflictingReplayOutcome { .. }
            ))
        ));
        engine
            .retain_settled_output(
                &store.claims(&cancelled).unwrap()[0].operation,
                ToolKind::Function,
                &crate::turn::JobOutput::Cancelled,
                &origin,
            )
            .await
            .unwrap();
        engine
            .persist_output(
                &store.claims(&cancelled).unwrap()[0].operation,
                ToolKind::Function,
                &crate::turn::JobOutput::Cancelled,
                &delivery,
                &origin,
            )
            .await
            .unwrap();
        assert_eq!(
            store.items(&delivery).unwrap(),
            vec![Item::tool_output(
                &cancelled,
                ToolKind::Function,
                &crate::turn::JobOutput::Cancelled
            )],
            "replay may append the identical first-terminal output"
        );
    }

    #[tokio::test]
    async fn engine_rejects_duplicate_inherited_terminal_outputs() {
        let store = Arc::new(Store::memory().unwrap());
        let head = RequestId("duplicate-inherited-output".into());
        let call = CallId("duplicate-call".into());
        let invocation = Item(json!({
            "type":"custom_tool_call","call_id":call.0,"name":"cell","input":"raw"
        }));
        let output = Item::tool_output(
            &call,
            ToolKind::Custom,
            &crate::turn::JobOutput::Completed(Ok(Value::String("value".into()))),
        );
        store
            .write_request(&head, None, "/root", &[invocation], StoredUsage::default())
            .unwrap();
        store.set_effort(&head, Effort::Low).unwrap();
        store.claim(&call, &head).unwrap();
        assert_eq!(
            store
                .write_output(
                    &store.claims(&call).unwrap()[0].operation,
                    &output,
                    crate::store::TerminalOutcome::Success
                )
                .unwrap(),
            1
        );
        let operation = store.claims(&call).unwrap()[0].operation.clone();
        store
            .append_operation_output(&operation, &head, &head)
            .unwrap();
        store.lock().unwrap().execute(
            "INSERT INTO request_items(request_id,position,item_hash,output_operation) SELECT request_id,(SELECT MAX(position)+1 FROM request_items WHERE request_id=?1),item_hash,output_operation FROM request_items WHERE request_id=?1 AND output_operation IS NOT NULL",
            [&head.0],
        ).unwrap();
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(std::collections::VecDeque::new()),
            },
            store,
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "duplicate-output".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        assert!(matches!(
            engine
                .run(Some(head), vec![], cancel_rx, empty_mailbox())
                .await,
            Err(EngineError::MismatchedToolOutput(_))
        ));
    }

    struct BeforeRequestRecorder {
        plans: Arc<Mutex<Vec<crate::hooks::RequestPlan>>>,
    }
    struct RestrictedSelection(Vec<String>);
    struct InjectSelection(Item, Option<Vec<String>>);
    #[async_trait]
    impl Provider for InjectSelection {
        async fn before_request(
            &self,
            _plan: &crate::hooks::RequestPlanView<'_>,
        ) -> crate::hooks::BeforeRequestResult {
            crate::hooks::BeforeRequestResult {
                decision: crate::hooks::BeforeRequestDecision::Inject {
                    item: self.0.clone(),
                    tools_allowed: self.1.clone(),
                },
                evidence: Some(json!({"inject":"opaque"})),
            }
        }
        async fn call(&self, _name: &str, _args: Value) -> Result<Value, ProviderError> {
            unreachable!("injection test does not dispatch tools")
        }
        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }
    #[async_trait]
    impl Provider for RestrictedSelection {
        async fn before_request(
            &self,
            _plan: &crate::hooks::RequestPlanView<'_>,
        ) -> crate::hooks::BeforeRequestResult {
            crate::hooks::BeforeRequestResult {
                decision: crate::hooks::BeforeRequestDecision::SendRestricted {
                    tools_allowed: self.0.clone(),
                },
                evidence: None,
            }
        }
        async fn call(&self, name: &str, args: Value) -> Result<Value, ProviderError> {
            Err(ProviderError::Tool(
                format!("unexpected tool: {name} {args}").into(),
            ))
        }
        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }
    #[async_trait]
    impl Provider for BeforeRequestRecorder {
        async fn before_request(
            &self,
            plan: &crate::hooks::RequestPlanView<'_>,
        ) -> crate::hooks::BeforeRequestResult {
            self.plans.lock().unwrap().push(plan.to_owned());
            crate::hooks::BeforeRequestResult {
                decision: crate::hooks::BeforeRequestDecision::Send,
                evidence: Some(json!({"marker":"engine-before-request"})),
            }
        }

        async fn call(&self, name: &str, args: Value) -> Result<Value, ProviderError> {
            Err(ProviderError::Tool(
                format!("unexpected tool: {name} {args}").into(),
            ))
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct PausingBeforeRequest {
        started: Arc<Notify>,
    }
    #[async_trait]
    impl Provider for PausingBeforeRequest {
        async fn before_request(
            &self,
            _plan: &crate::hooks::RequestPlanView<'_>,
        ) -> crate::hooks::BeforeRequestResult {
            self.started.notify_one();
            std::future::pending().await
        }

        async fn call(&self, _name: &str, _args: Value) -> Result<Value, ProviderError> {
            unreachable!("no transport request should be made")
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct NeverSettlingTool;
    #[async_trait]
    impl Provider for NeverSettlingTool {
        async fn call(&self, _name: &str, _args: Value) -> Result<Value, ProviderError> {
            std::future::pending().await
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn before_request_decision_store_failure_cleans_pending_claim() {
        let db_path = std::env::temp_dir().join(format!(
            "harness-before-request-store-failure-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let store = Arc::new(Store::open(&db_path).unwrap());
        let root = AgentPath("/root".into());
        let child = AgentPath("/root/child".into());
        let source_head = RequestId("decision-failure-parent".into());
        let snapshot = RequestId("decision-failure-child".into());
        let call_id = CallId("decision-failure-pending".into());
        store.create_request(&source_head, None, &root.0).unwrap();
        store
            .append_items(
                &source_head,
                &[Item(json!({
                    "type":"function_call",
                    "call_id":call_id.0,
                    "name":"never",
                    "async":true,
                    "arguments":"{}"
                }))],
            )
            .unwrap();
        store.set_effort(&source_head, Effort::Low).unwrap();
        store
            .admit_agent(
                &root,
                None,
                Some(&source_head),
                &json!({}),
                &json!({"kind":"root"}),
            )
            .unwrap();
        store.claim(&call_id, &source_head).unwrap();
        store
            .admit_here_agent_with_snapshot(
                &child,
                &root,
                &snapshot,
                &json!({}),
                &root.0,
                &child.0,
                "AtBoundary",
                &Item(json!({
                    "type":"message","role":"assistant","content":[{
                        "type":"output_text","text":"continue"
                    }]
                })),
            )
            .unwrap();

        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        scheduler
            .start_operation(
                Arc::new(NeverSettlingTool),
                store.operation_for_request(&source_head, &call_id).unwrap(),
                AgentPath("/root".into()),
                Some(source_head.clone()),
                "never".into(),
                json!({}),
            )
            .await
            .unwrap();

        let connection = rusqlite::Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_before_request_decision
                 BEFORE INSERT ON decisions
                 BEGIN SELECT RAISE(ABORT, 'injected decision persistence failure'); END;",
            )
            .unwrap();
        drop(connection);

        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(std::collections::VecDeque::new()),
            },
            store.clone(),
            scheduler.clone(),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "decision-store-failure".into(),
                agent: child,
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let error = engine
            .run(Some(snapshot.clone()), vec![], cancel_rx, empty_mailbox())
            .await
            .unwrap_err();
        assert!(matches!(error, EngineError::Store(_)));
        assert!(store.decisions(None).unwrap().is_empty());
        let claims = store.claims_on(&snapshot).unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].state, crate::store::ClaimState::Interrupted);
        assert_eq!(
            store.request(&snapshot).unwrap().unwrap().branch,
            "/root/child"
        );

        scheduler
            .cancel(&store.claims(&call_id).unwrap()[0].operation)
            .await
            .unwrap();
        drop(engine);
        drop(store);
        std::fs::remove_file(&db_path).unwrap();
    }

    #[tokio::test]
    async fn before_request_send_persists_on_transport_failure() {
        let db_path = std::env::temp_dir().join(format!(
            "harness-before-request-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let store = Arc::new(Store::open(&db_path).unwrap());
        let plans = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(std::collections::VecDeque::new()),
        };
        let tools = vec![json!({
            "type":"function", "name":"distinctive", "strict":true,
            "parameters":{"type":"object","properties":{},"required":[],"additionalProperties":false}
        })];
        let engine = Engine::<FakeAuth, BeforeRequestRecorder, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(BeforeRequestRecorder {
                plans: plans.clone(),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: tools.clone(),
                model: "test".into(),
                effort: Effort::Low,
                session_id: "before-request".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let input = Item::user_text("hello");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let error = engine
            .run(None, vec![input], cancel_rx, empty_mailbox())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, EngineError::Transport(TransportError::Stream(reason)) if reason == "replay exhausted"),
            "{error:?}"
        );

        let request_id = {
            let sent = requests.lock().unwrap();
            assert_eq!(sent.len(), 1);
            let sent = &sent[0];
            let observed_plans = plans.lock().unwrap();
            assert_eq!(observed_plans.len(), 1);
            assert_eq!(observed_plans[0].items, sent.input);
            assert_eq!(observed_plans[0].tools_allowed.as_slice(), &*sent.tools);
            assert_eq!(observed_plans[0].effort, sent.pinned_effort);
            assert!(sent.tools.contains(&tools[0]));

            let decisions = store.decisions(None).unwrap();
            assert_eq!(decisions.len(), 1);
            let row = &decisions[0];
            let request_id = row
                .request
                .as_ref()
                .expect("decision correlated to request");
            assert_eq!(store.request(request_id).unwrap().unwrap().branch, "/root");
            assert_eq!(row.decision.hook, "before-request");
            assert_eq!(
                row.decision.event_refs,
                sent.input
                    .iter()
                    .map(|item| blake3::hash(&serde_json::to_vec(item).unwrap())
                        .to_hex()
                        .to_string())
                    .collect::<Vec<_>>()
            );
            assert_eq!(row.decision.decision, json!("Send"));
            assert_eq!(
                row.decision.evidence,
                json!({"marker":"engine-before-request"})
            );
            request_id.clone()
        };

        drop(engine);
        drop(store);
        let reopened = Store::open(&db_path).unwrap();
        assert_eq!(reopened.decisions(Some(&request_id)).unwrap().len(), 1);
        assert_eq!(
            plans.lock().unwrap().len(),
            1,
            "readback does not invoke hook"
        );
        drop(reopened);
        std::fs::remove_file(db_path).unwrap();

        let cancel_store = Arc::new(Store::memory().unwrap());
        let started = Arc::new(Notify::new());
        let engine = Engine::<FakeAuth, PausingBeforeRequest, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new(std::collections::VecDeque::new()),
            },
            cancel_store,
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(PausingBeforeRequest {
                started: started.clone(),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "cancel-before-request".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task =
            tokio::spawn(async move { engine.run(None, vec![], cancel_rx, empty_mailbox()).await });
        started.notified().await;
        cancel_tx.send(true).unwrap();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), task)
                .await
                .expect("cancel interrupts hook")
                .unwrap(),
            Err(EngineError::Cancelled { .. })
        ));
    }

    #[tokio::test]
    async fn restricted_invalid_names_and_excluded_finalize_fail_before_transport_and_cleanup_claims()
     {
        for (selection, typed) in [
            (vec!["unknown".to_owned()], false),
            (vec!["slow".to_owned(), "slow".to_owned()], false),
            (vec![], true),
        ] {
            let (store, _source, snapshot, call_id) = inherited_claim_fixture().await;
            let requests = Arc::new(Mutex::new(Vec::new()));
            let replay = Replay {
                requests: requests.clone(),
                turns: Mutex::new(std::collections::VecDeque::new()),
            };
            let engine = Engine::<FakeAuth, RestrictedSelection, _>::with_transport(
                replay,
                store.clone(),
                Arc::new(JobScheduler::new(1).unwrap()),
                Arc::new(RestrictedSelection(selection)),
                EngineConfig {
                    instructions: "instruction".into(),
                    tools: vec![json!({"type":"function","name":"slow","strict":true})],
                    model: "test".into(),
                    effort: Effort::Low,
                    session_id: "invalid-selection".into(),
                    agent: AgentPath("/root/child".into()),
                },
            );
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            let error = if typed {
                engine
                    .run_finalized::<FinalReply>(
                        Some(snapshot.clone()),
                        vec![],
                        cancel_rx,
                        empty_mailbox(),
                    )
                    .await
                    .unwrap_err()
            } else {
                engine
                    .run(Some(snapshot.clone()), vec![], cancel_rx, empty_mailbox())
                    .await
                    .unwrap_err()
            };
            assert!(matches!(error, EngineError::InvalidToolSelection(_)));
            assert!(requests.lock().unwrap().is_empty());
            let claims = store.claims_on(&snapshot).unwrap();
            assert_eq!(claims.len(), 1);
            assert_eq!(claims[0].call_id, call_id);
            assert_eq!(claims[0].state, crate::store::ClaimState::Interrupted);
        }
    }

    #[tokio::test]
    async fn injected_message_is_attempt_only_after_history_and_persists_on_transport_failure() {
        let (store, _source, snapshot, _call_id) = inherited_claim_fixture().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let injected = Item(json!({"type":"message","role":"user","content":"injected context"}));
        let engine = Engine::<FakeAuth, InjectSelection, _>::with_transport(
            Replay {
                requests: requests.clone(),
                turns: Mutex::new(Default::default()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(InjectSelection(injected.clone(), Some(vec!["slow".into()]))),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![
                    json!({"type":"function","name":"slow","strict":true,"parameters":{"type":"object","properties":{},"required":[],"additionalProperties":false}}),
                ],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "inject".into(),
                agent: AgentPath("/root/child".into()),
            },
        );
        let (_tx, rx) = watch::channel(false);
        assert!(matches!(
            engine
                .run(Some(snapshot.clone()), vec![], rx, empty_mailbox())
                .await,
            Err(EngineError::Transport(_))
        ));
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].input.last(), Some(&injected));
        assert_eq!(
            sent[0]
                .input
                .iter()
                .filter(|item| **item == injected)
                .count(),
            1
        );
        let body = crate::transport::client::request_body(&sent[0]).unwrap();
        assert_eq!(body["input"].as_array().unwrap().last(), Some(&injected.0));
        assert_eq!(
            body["input"].as_array().unwrap().len(),
            sent[0]
                .input
                .iter()
                .filter(|item| !item.is_configuration_update())
                .count()
        );
        assert_eq!(body["tools"][0]["tools"][0]["name"], "slow");
        assert_eq!(body["tools"][0]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(sent[0].tools_allowed, Some(vec!["slow".into()]));
        let row = store.decisions(None).unwrap().pop().unwrap();
        assert_eq!(row.decision.event_refs.len(), sent[0].input.len() - 1);
        assert_eq!(row.decision.evidence, json!({"inject":"opaque"}));
        assert!(
            store
                .items(&snapshot)
                .unwrap()
                .iter()
                .all(|item| item != &injected)
        );
    }

    #[tokio::test]
    async fn invalid_injected_item_fails_before_transport_and_cleans_claim() {
        let (store, _source, snapshot, call_id) = inherited_claim_fixture().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let engine = Engine::<FakeAuth, InjectSelection, _>::with_transport(
            Replay {
                requests: requests.clone(),
                turns: Mutex::new(Default::default()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(InjectSelection(
                Item(json!({
                    "type":"message","role":"assistant","content":"not user","extra":true
                })),
                None,
            )),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "invalid-inject".into(),
                agent: AgentPath("/root/child".into()),
            },
        );
        let (_tx, rx) = watch::channel(false);
        assert!(matches!(
            engine
                .run(Some(snapshot.clone()), vec![], rx, empty_mailbox())
                .await,
            Err(EngineError::InvalidInjectedItem)
        ));
        assert!(requests.lock().unwrap().is_empty());
        let claims = store.claims_on(&snapshot).unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].call_id, call_id);
        assert_eq!(claims[0].state, crate::store::ClaimState::Interrupted);
    }

    struct SetEffortProvider {
        service: crate::agent_runtime::StoreAgentToolService,
        completed: Arc<Notify>,
    }
    #[async_trait]
    impl Provider for SetEffortProvider {
        async fn call(&self, _name: &str, _args: Value) -> Result<Value, ProviderError> {
            Err(ProviderError::Tool("unexpected provider tool".into()))
        }

        async fn call_agent_verb(
            &self,
            name: &str,
            args: Value,
            context: crate::provider::CallContext,
        ) -> Result<Value, ProviderError> {
            if name != "set_effort" {
                return Err(ProviderError::Tool(
                    format!("unexpected agent verb: {name}").into(),
                ));
            }
            let effort = match args["effort"].as_str() {
                Some("low") => Effort::Low,
                Some("medium") => Effort::Medium,
                Some("high") => Effort::High,
                _ => return Err(ProviderError::Tool("invalid effort".into())),
            };
            let result = self
                .service
                .set_effort(&context.agent, effort)
                .await
                .map_err(|error| ProviderError::Tool(error.to_string().into()))?;
            self.completed.notify_one();
            Ok(result)
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct BlockingHereProvider {
        service: crate::agent_runtime::StoreAgentToolService,
        admitted: Arc<Notify>,
        release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }
    #[async_trait]
    impl Provider for BlockingHereProvider {
        async fn call(&self, name: &str, _args: Value) -> Result<Value, ProviderError> {
            Err(ProviderError::Tool(
                format!("unexpected provider tool: {name}").into(),
            ))
        }

        async fn call_agent_verb(
            &self,
            name: &str,
            args: Value,
            context: crate::provider::CallContext,
        ) -> Result<Value, ProviderError> {
            let request = context
                .request
                .clone()
                .ok_or_else(|| ProviderError::Tool("active request is absent".into()))?;
            let invocation = AgentInvocation {
                request,
                call_id: context.call_id,
            };
            let result =
                dispatch_agent_verb(&self.service, &context.agent, Some(&invocation), name, args)
                    .await
                    .map_err(|error| ProviderError::Tool(error.to_string().into()))?;
            self.admitted.notify_one();
            self.release
                .lock()
                .await
                .take()
                .expect("active Here result is released once")
                .await
                .map_err(|_| ProviderError::Tool("active Here release dropped".into()))?;
            Ok(result)
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct SlowProvider {
        started: Arc<Notify>,
        release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        released: Arc<std::sync::atomic::AtomicBool>,
    }
    #[async_trait]
    impl Provider for SlowProvider {
        async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
            self.started.notify_one();
            self.release
                .lock()
                .await
                .take()
                .expect("one slow invocation")
                .await
                .expect("test releases job");
            self.released
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(json!({"slow_done":true}))
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn here_fork_inherits_claim_and_delivers_late_output_before_child_resumes() {
        use crate::turn::JobOutput;

        let (store, source_head, snapshot, call_id) = inherited_claim_fixture().await;
        let started = Arc::new(Notify::new());
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let provider = Arc::new(SlowProvider {
            started: started.clone(),
            release: tokio::sync::Mutex::new(Some(release_rx)),
            released: released.clone(),
        });
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        scheduler
            .start_operation(
                provider.clone(),
                store.operation_for_request(&source_head, &call_id).unwrap(),
                AgentPath("/root".into()),
                Some(source_head.clone()),
                "slow".into(),
                json!({}),
            )
            .await
            .unwrap();
        scheduler
            .claim_exact(
                &store.operation_for_request(&source_head, &call_id).unwrap(),
                store.standalone_identity(AgentPath("/root".into())),
            )
            .await
            .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let first_turn = turn(
            "fork-pending-continuation",
            vec![Item(json!({
                "type":"function_call","call_id":"quick-call","name":"quick","arguments":"{}"
            }))],
        );
        let final_turn = turn(
            "fork-final",
            vec![Item(json!({
                "type":"message","role":"assistant","phase":"final_answer","content":"done"
            }))],
        );
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new([first_turn, final_turn].into()),
        };
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            scheduler.clone(),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "child-session".into(),
                agent: AgentPath("/root/child".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let run_head = snapshot.clone();
        let run = tokio::spawn(async move {
            engine
                .run(Some(run_head), vec![], cancel_rx, empty_mailbox())
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if requests.lock().unwrap().len() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("child sends its initial async request");
        let first_input = requests.lock().unwrap()[0].input.clone();
        assert!(
            first_input.iter().any(|item| {
                item.0["type"] == "function_call" && item.0["call_id"] == call_id.0
            })
        );
        let inherited = store.claims_on(&snapshot).unwrap();
        assert_eq!(inherited.len(), 1, "claim is bound to child snapshot");
        assert_eq!(inherited[0].call_id, call_id);
        assert_eq!(inherited[0].request, snapshot);
        assert_eq!(inherited[0].state, crate::store::ClaimState::Pending);
        assert!(!first_input.iter().any(|item| {
            item.0["type"] == "function_call_output" && item.0["call_id"] == call_id.0
        }));
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .expect("shared provider job has started");
        release_tx.send(()).unwrap();
        let completion = tokio::time::timeout(std::time::Duration::from_secs(2), run)
            .await
            .expect("child resumes after inherited output")
            .unwrap()
            .unwrap();
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(
                requests[1]
                    .input
                    .iter()
                    .filter(|item| item.0["type"] == "function_call_output"
                        && item.0["call_id"] == call_id.0)
                    .count(),
                1,
                "resumed child request receives exactly one output for the original call"
            );
        }
        assert_eq!(
            completion
                .transcript
                .iter()
                .filter(|item| item.0["type"] == "function_call_output"
                    && item.0["call_id"] == call_id.0)
                .count(),
            1,
            "child history contains the late output exactly once"
        );
        assert_eq!(
            scheduler
                .output(&store.claims(&call_id).unwrap()[0].operation)
                .await
                .unwrap(),
            Some(JobOutput::Completed(Ok(json!({"slow_done":true}))))
        );
        let claims = store.claims(&call_id).unwrap();
        assert_eq!(claims.len(), 2);
        assert!(
            claims
                .iter()
                .all(|claim| claim.state == crate::store::ClaimState::Settled)
        );
        let child_claims = store.claims_on(&snapshot).unwrap();
        assert_eq!(child_claims.len(), 1);
        assert_eq!(child_claims[0].state, crate::store::ClaimState::Settled);
        assert!(claims.iter().any(|claim| claim.request == source_head));
        assert!(claims.iter().any(|claim| claim.request == snapshot));
        let settled = scheduler
            .settled_claimants_exact(&store.claims(&call_id).unwrap()[0].operation)
            .await
            .unwrap();
        assert!(settled.contains(&store.standalone_identity(AgentPath("/root".into()))));
        assert!(settled.contains(&store.standalone_identity(AgentPath("/root/child".into()))));
    }

    #[tokio::test]
    async fn model_facing_here_spawn_waits_for_active_call_output_before_child_first_request() {
        let store = Arc::new(Store::memory().unwrap());
        let root = AgentPath("/root".into());
        let stale_head = RequestId("active-here-stale-head".into());
        store
            .write_request(
                &stale_head,
                None,
                &root.0,
                &[
                    Item::user_text("old prefix"),
                    Item(json!({"type":"annotation","text":"strip me"})),
                    Item(json!({"type":"dropped_claim","call_id":"old-drop"})),
                ],
                StoredUsage::default(),
            )
            .unwrap();
        let compacted_head = RequestId("active-here-compacted-head".into());
        store
            .write_compaction_request(
                &compacted_head,
                &stale_head,
                &root.0,
                &[
                    Item(json!({
                        "type":"message",
                        "role":"developer",
                        "content":"compacted prefix"
                    })),
                    Item::configuration_update(Effort::High),
                ],
            )
            .unwrap();
        // Preserve the opaque control items at their issued positions so the
        // Here snapshot has actual post-compaction metadata to filter.
        store
            .record_replay_turn_for_target(
                &compacted_head,
                &ResponsesRequest {
                    input: store.items(&compacted_head).unwrap(),
                    instructions: "parent".into(),
                    tools: vec![].into(),
                    tools_allowed: None,
                    model: "test".into(),
                    pinned_effort: Effort::High,
                    session_id: "parent-session".into(),
                    prompt_cache_comparison: None,
                },
                &turn(
                    "here-prior",
                    vec![
                        Item(json!({"type":"annotation","text":"strip after compaction"})),
                        Item(json!({"type":"dropped_claim","call_id":"compact-drop"})),
                    ],
                ),
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            )
            .unwrap();
        store
            .admit_agent(
                &root,
                None,
                Some(&stale_head),
                &json!({}),
                &json!({"kind":"root"}),
            )
            .unwrap();

        let service = crate::agent_runtime::StoreAgentToolService::new(store.clone(), root.clone());
        let admitted = Arc::new(Notify::new());
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let provider = Arc::new(BlockingHereProvider {
            service,
            admitted: admitted.clone(),
            release: tokio::sync::Mutex::new(Some(release_rx)),
        });
        let spawn_call_id = "active-spawn-call";
        let contract = json!({
            "clauses":[],
            "acceptance":[],
            "owned":[],
            "must_not":[],
            "introduces":[],
            "consumes":[],
            "boundaries":[]
        });
        let spawn_item = Item(json!({
            "type":"function_call",
            "call_id":spawn_call_id,
            "name":"spawn_agent",
            "arguments":serde_json::to_string(&json!({
                "task_name":"active-child",
                "from":{"kind":"here","name":null},
                "task":contract
            })).unwrap()
        }));
        let parent_transport = Replay {
            requests: Arc::new(Mutex::new(Vec::new())),
            turns: Mutex::new(
                [
                    turn("active-here-spawn", vec![spawn_item.clone()]),
                    turn(
                        "active-here-parent-final",
                        vec![Item(json!({
                            "type":"message",
                            "role":"assistant",
                            "phase":"final_answer",
                            "content":"spawned"
                        }))],
                    ),
                    turn(
                        "active-here-parent-after-spawn",
                        vec![Item(json!({
                            "type":"message",
                            "role":"assistant",
                            "phase":"final_answer",
                            "content":"spawn output persisted"
                        }))],
                    ),
                ]
                .into(),
            ),
        };
        let parent_engine = Engine::<FakeAuth, BlockingHereProvider, _>::with_transport(
            parent_transport,
            store.clone(),
            Arc::new(JobScheduler::new(2).unwrap()),
            provider,
            EngineConfig {
                instructions: "parent".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Medium,
                session_id: "parent-session".into(),
                agent: root.clone(),
            },
        );
        let (_parent_cancel_tx, parent_cancel_rx) = watch::channel(false);
        let parent_run = tokio::spawn(async move {
            parent_engine
                .run(
                    Some(compacted_head),
                    vec![Item::user_text("active request")],
                    parent_cancel_rx,
                    empty_mailbox(),
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), admitted.notified())
            .await
            .expect("model-facing Here admission");

        let child_path = AgentPath("/root/active_child".into());
        let child = store.agent(&child_path).unwrap().unwrap();
        let snapshot = child.head_request.clone().unwrap();
        let invocation_request = RequestId(
            child.fork_source["invocation_request"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
        let invocation_call = CallId(
            child.fork_source["invocation_call_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
        assert_ne!(invocation_request.0, "active-here-stale-head");
        assert_eq!(invocation_call.0, spawn_call_id);
        assert_eq!(
            store
                .items(&invocation_request)
                .unwrap()
                .iter()
                .filter(|item| item.0["type"] == "function_call")
                .count(),
            1,
            "Engine persists the active call before routing its model-facing verb"
        );

        let child_requests = Arc::new(Mutex::new(Vec::new()));
        let child_transport = Replay {
            requests: child_requests.clone(),
            turns: Mutex::new(
                [turn(
                    "active-here-child-final",
                    vec![Item(json!({
                        "type":"message",
                        "role":"assistant",
                        "phase":"final_answer",
                        "content":"child ready"
                    }))],
                )]
                .into(),
            ),
        };
        let child_engine = Engine::<FakeAuth, Echo, _>::with_transport(
            child_transport,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "child".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "child-session".into(),
                agent: child_path,
            },
        );
        let (_child_cancel_tx, child_cancel_rx) = watch::channel(false);
        let child_run = tokio::spawn(async move {
            child_engine
                .run(Some(snapshot), vec![], child_cancel_rx, empty_mailbox())
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            child_requests.lock().unwrap().is_empty(),
            "child must not issue its first model request before spawn output is durable"
        );

        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), parent_run)
            .await
            .expect("parent Engine run")
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), child_run)
            .await
            .expect("child Engine run")
            .unwrap()
            .unwrap();

        let parent_items = store.items(&invocation_request).unwrap();
        let actual_output = parent_items
            .iter()
            .find(|item| {
                item.0["type"] == "function_call_output"
                    && item.0["call_id"].as_str() == Some(&invocation_call.0)
            })
            .unwrap()
            .clone();
        let child_requests = child_requests.lock().unwrap();
        let child_input = &child_requests[0].input;
        assert!(child_input.contains(&spawn_item));
        assert!(child_input.contains(&actual_output));
        let spawn_position = child_input
            .iter()
            .position(|item| item == &spawn_item)
            .unwrap();
        assert_eq!(child_input[spawn_position + 1], actual_output);
        assert_eq!(
            child_input[spawn_position + 2].configuration_effort(),
            Some(Effort::High),
            "fresh effort pin follows the actual spawn output"
        );
        assert_eq!(child_requests[0].pinned_effort, Effort::High);
        assert_eq!(
            child_input
                .iter()
                .filter(|item| item.is_configuration_update())
                .count(),
            1
        );
        assert_eq!(
            child_input.iter().find_map(Item::configuration_effort),
            Some(Effort::High)
        );
        assert!(!child_input.iter().any(|item| {
            matches!(
                item.0["type"].as_str(),
                Some("annotation" | "watchdog_annotation" | "dropped_claim")
            )
        }));
        assert!(child_input.iter().any(|item| {
            item.0["role"] == "developer" && item.0["content"] == "compacted prefix"
        }));
        assert!(
            !child_input
                .iter()
                .any(|item| item.0["content"] == "old prefix")
        );
        assert_eq!(
            parent_items
                .iter()
                .filter(|item| {
                    item.0["type"] == "function_call"
                        && item.0["call_id"].as_str() == Some(spawn_call_id)
                })
                .count(),
            1,
            "streamed function_call is not duplicated after response completion"
        );
    }

    #[tokio::test]
    async fn here_child_waits_between_claim_settlement_and_persisted_spawn_output() {
        let store = Arc::new(Store::memory().unwrap());
        let parent = AgentPath("/root".into());
        let child = AgentPath("/root/race_child".into());
        let invocation_request = RequestId("here-output-race-parent".into());
        let snapshot = RequestId("here-output-race-snapshot".into());
        let call_id = CallId("here-output-race-call".into());
        let other_call_id = CallId("here-output-race-other-call".into());
        let other_call_item = Item(json!({
            "type":"function_call",
            "call_id":other_call_id.0,
            "name":"slow",
            "async":true,
            "arguments":"{}"
        }));
        let spawn_item = Item(json!({
            "type":"function_call",
            "call_id":call_id.0,
            "name":"spawn_agent",
            "arguments":"{}"
        }));
        store
            .create_request(&invocation_request, None, &parent.0)
            .unwrap();
        store.set_effort(&invocation_request, Effort::High).unwrap();
        store
            .append_items(
                &invocation_request,
                &[other_call_item.clone(), spawn_item.clone()],
            )
            .unwrap();
        store
            .admit_agent(
                &parent,
                None,
                Some(&invocation_request),
                &json!({}),
                &json!({"kind":"root"}),
            )
            .unwrap();
        store.claim(&other_call_id, &invocation_request).unwrap();
        store.claim(&call_id, &invocation_request).unwrap();
        store
            .admit_here_agent_from_invocation(
                &child,
                &parent,
                &snapshot,
                &invocation_request,
                &call_id,
                &json!({}),
                &parent.0,
                &child.0,
                "AtBoundary",
                &Item(json!({"type":"message","role":"assistant","content":"NEW_TASK"})),
            )
            .unwrap();

        let started = Arc::new(Notify::new());
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        scheduler
            .start_operation(
                Arc::new(SlowProvider {
                    started: started.clone(),
                    release: tokio::sync::Mutex::new(Some(release_rx)),
                    released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                }),
                store
                    .operation_for_request(&invocation_request, &other_call_id)
                    .unwrap(),
                parent.clone(),
                Some(invocation_request.clone()),
                "slow".into(),
                json!({}),
            )
            .await
            .unwrap();
        scheduler
            .claim_exact(
                &store
                    .operation_for_request(&invocation_request, &other_call_id)
                    .unwrap(),
                store.standalone_identity(parent.clone()),
            )
            .await
            .unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [
                    turn(
                        "here-output-race-provisional",
                        vec![Item(json!({
                            "type":"message",
                            "role":"assistant",
                            "phase":"final_answer",
                            "content":"waiting for other pending call"
                        }))],
                    ),
                    turn(
                        "here-output-race-final",
                        vec![Item(json!({
                            "type":"message",
                            "role":"assistant",
                            "phase":"final_answer",
                            "content":"ready"
                        }))],
                    ),
                ]
                .into(),
            ),
        };
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            scheduler,
            Arc::new(Echo),
            EngineConfig {
                instructions: "child".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "here-output-race-child".into(),
                agent: child,
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let child_snapshot = snapshot.clone();
        let child_run = tokio::spawn(async move {
            engine
                .run(Some(child_snapshot), vec![], cancel_rx, empty_mailbox())
                .await
        });

        let output = Item(json!({
            "type":"function_call_output",
            "call_id":call_id.0,
            "output":"{\"spawned\":true}"
        }));
        assert_eq!(
            store
                .write_output(
                    &store.claims(&call_id).unwrap()[0].operation,
                    &output,
                    crate::store::TerminalOutcome::Success
                )
                .unwrap(),
            2
        );
        let claims = store.claims(&call_id).unwrap();
        assert_eq!(claims.len(), 2, "parent and child claims both settle");
        assert!(
            claims
                .iter()
                .all(|claim| claim.state == crate::store::ClaimState::Settled)
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            requests.lock().unwrap().is_empty(),
            "settled claim alone must not release the child before its output Item is persisted"
        );

        store
            .append_operation_output(
                &claims[0].operation,
                &invocation_request,
                &invocation_request,
            )
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .expect("second inherited call starts");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if requests.lock().unwrap().len() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Here child starts while the second call remains pending");
        let first_input = requests.lock().unwrap()[0].input.clone();
        assert!(first_input.contains(&other_call_item));
        assert!(!first_input.iter().any(|item| {
            item.0["type"] == "function_call_output"
                && item.0["call_id"].as_str() == Some(&other_call_id.0)
        }));
        assert!(
            store
                .claims(&other_call_id)
                .unwrap()
                .iter()
                .all(|claim| claim.state == crate::store::ClaimState::Pending),
            "the second active-call claim remains pending at the child's first request"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            !child_run.is_finished(),
            "child waits for the second pending call after its first final response"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), child_run)
            .await
            .expect("child wakes after invocation output persistence")
            .unwrap()
            .unwrap();
        assert!(
            store
                .copy_call_output_if_persisted(&invocation_request, &snapshot, &call_id)
                .unwrap()
        );
        let child_requests = requests.lock().unwrap();
        let child_input = &child_requests[0].input;
        assert_eq!(child_requests.len(), 2);
        assert_eq!(
            child_requests[1]
                .input
                .iter()
                .filter(|item| {
                    item.0["type"] == "function_call_output" && item.0["call_id"] == other_call_id.0
                })
                .count(),
            1,
            "the second active call's output arrives on the resumed request"
        );
        let spawn_position = child_input
            .iter()
            .position(|item| item == &spawn_item)
            .unwrap();
        assert_eq!(child_input[spawn_position + 1], output);
        assert_eq!(
            child_input[spawn_position + 2].configuration_effort(),
            Some(Effort::High)
        );
        assert_eq!(child_requests[0].pinned_effort, Effort::High);
        assert_eq!(
            child_input
                .iter()
                .filter(|item| {
                    item.0["type"] == "function_call_output" && item.0["call_id"] == call_id.0
                })
                .count(),
            1,
            "retrying the copy does not duplicate the output"
        );
    }

    #[tokio::test]
    async fn settled_inherited_claim_is_replayed_from_store_before_child_first_request() {
        let (store, _source_head, snapshot, call_id) = inherited_claim_fixture().await;
        let output = Item(json!({
            "type":"function_call_output",
            "call_id":call_id.0,
            "output":"{\"settled_before_start\":true}"
        }));
        store
            .write_output(
                &store.claims(&call_id).unwrap()[0].operation,
                &output,
                crate::store::TerminalOutcome::Success,
            )
            .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [turn(
                    "settled-fork-final",
                    vec![Item(json!({
                        "type":"message","role":"assistant","phase":"final_answer","content":"done"
                    }))],
                )]
                .into(),
            ),
        };
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store,
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "child-session".into(),
                agent: AgentPath("/root/child".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let completion = engine
            .run(Some(snapshot), vec![], cancel_rx, empty_mailbox())
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "already observed output does not force another model request"
        );
        let first_input = &requests[0].input;
        let output_position = first_input.iter().position(|item| {
            item.0["type"] == "function_call_output"
                && item.0["call_id"] == call_id.0
                && item.0["output"] == output.0["output"]
        });
        let task_position = first_input.iter().position(|item| {
            item.0["type"] == "message"
                && item.0["content"].as_array().is_some_and(|content| {
                    content.iter().any(|part| {
                        part["text"]
                            .as_str()
                            .is_some_and(|text| text.contains("NEW_TASK"))
                    })
                })
        });
        assert!(output_position.is_some());
        assert!(task_position.is_some());
        assert!(output_position.unwrap() < task_position.unwrap());
        assert!(completion.transcript.contains(&output));
    }

    #[tokio::test]
    async fn forked_wait_agent_claim_fails_closed_before_model_request() {
        let store = Arc::new(Store::memory().unwrap());
        let parent = AgentPath("/root".into());
        let child = AgentPath("/root/child".into());
        let source_head = RequestId("wait-parent-head".into());
        let snapshot = RequestId("wait-child-snapshot".into());
        let call_id = CallId("inherited-wait".into());
        store.create_request(&source_head, None, &parent.0).unwrap();
        store
            .append_items(
                &source_head,
                &[Item(json!({
                    "type":"function_call",
                    "call_id":call_id.0,
                    "name":"wait_agent",
                    "arguments":"{}"
                }))],
            )
            .unwrap();
        store.set_effort(&source_head, Effort::Low).unwrap();
        store
            .admit_agent(
                &parent,
                None,
                Some(&source_head),
                &json!({}),
                &json!({"kind":"root"}),
            )
            .unwrap();
        store.claim(&call_id, &source_head).unwrap();
        store
            .admit_here_agent_with_snapshot(
                &child,
                &parent,
                &snapshot,
                &json!({}),
                &parent.0,
                &child.0,
                "AtBoundary",
                &Item(json!({
                    "type":"message","role":"assistant","content":[{
                        "type":"output_text","text":"NEW_TASK"
                    }]
                })),
            )
            .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: requests.clone(),
                turns: Mutex::new([turn(
                    "must-not-run",
                    vec![Item(json!({
                        "type":"message","role":"assistant","phase":"final_answer","content":"unexpected"
                    }))],
                )]
                .into()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "child-session".into(),
                agent: child,
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        assert!(matches!(
            engine
                .run(Some(snapshot.clone()), vec![], cancel_rx, empty_mailbox())
                .await,
            Err(EngineError::UnresumableForkedWaitAgent)
        ));
        assert!(requests.lock().unwrap().is_empty());
        assert_eq!(store.claims_on(&snapshot).unwrap()[0].request, snapshot);
    }

    #[tokio::test]
    async fn child_cleanup_interrupts_only_its_inherited_claim_not_the_parent_job() {
        use crate::store::ClaimState;

        let (store, source_head, snapshot, call_id) = inherited_claim_fixture().await;
        let provider = Arc::new(PendingProvider);
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        scheduler
            .start_operation(
                provider.clone(),
                store.operation_for_request(&source_head, &call_id).unwrap(),
                AgentPath("/root".into()),
                Some(source_head.clone()),
                "slow".into(),
                json!({}),
            )
            .await
            .unwrap();
        scheduler
            .claim_exact(
                &store.operation_for_request(&source_head, &call_id).unwrap(),
                store.standalone_identity(AgentPath("/root".into())),
            )
            .await
            .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [turn(
                    "fork-cancel",
                    vec![Item(json!({
                        "type":"message","role":"assistant","phase":"final_answer","content":"done"
                    }))],
                )]
                .into(),
            ),
        };
        let engine = Engine::<FakeAuth, PendingProvider, _>::with_transport(
            replay,
            store.clone(),
            scheduler.clone(),
            provider,
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "child-session".into(),
                agent: AgentPath("/root/child".into()),
            },
        );
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let run_head = snapshot.clone();
        let run = tokio::spawn(async move {
            engine
                .run(Some(run_head), vec![], cancel_rx, empty_mailbox())
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !requests.lock().unwrap().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("child begins with the inherited call");
        cancel_tx.send(true).unwrap();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), run)
                .await
                .expect("child cleanup returns")
                .unwrap(),
            Err(EngineError::Cancelled { .. })
        ));
        assert_eq!(
            scheduler
                .output(&store.claims(&call_id).unwrap()[0].operation)
                .await
                .unwrap(),
            None
        );
        let claims = store.claims(&call_id).unwrap();
        assert_eq!(claims.len(), 2);
        assert!(
            claims
                .iter()
                .any(|claim| claim.request == source_head && claim.state == ClaimState::Pending)
        );
        assert!(
            claims
                .iter()
                .any(|claim| claim.request == snapshot && claim.state == ClaimState::Interrupted)
        );
    }

    struct AsyncContinuation {
        requests: Arc<Mutex<Vec<ResponsesRequest>>>,
        started: Arc<Notify>,
        second_request: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for AsyncContinuation {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            unreachable!("streaming path expected")
        }

        async fn create_streaming(
            &self,
            request: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let request = request.request().clone();
            let mut response_output_indices = 0_u64..;
            let index = {
                let mut requests = self.requests.lock().unwrap();
                let index = requests.len();
                requests.push(request);
                index
            };
            match index {
                0 => {
                    let call = Item(json!({
                        "type":"function_call","call_id":"slow-call","async":true,"name":"slow","arguments":"{}"
                    }));
                    sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(call.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                        .await
                        .map_err(|_| {
                            TransportError::Stream("engine event receiver closed".into())
                        })?;
                    tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        self.started.notified(),
                    )
                    .await
                    .map_err(|_| TransportError::Stream("slow provider never began".into()))?;
                    Ok(turn("async-one", vec![call]))
                }
                1 => {
                    self.second_request.notify_one();
                    let wait = Item(json!({
                        "type":"function_call","call_id":"wait-call","name":"wait_agent","arguments":"{}"
                    }));
                    sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(wait.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                        .await
                        .map_err(|_| {
                            TransportError::Stream("engine event receiver closed".into())
                        })?;
                    Ok(turn("async-wait", vec![wait]))
                }
                2 => {
                    let final_item = Item(json!({
                        "type":"message","role":"assistant","phase":"final_answer","content":"done"
                    }));
                    sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(final_item.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                        .await
                        .map_err(|_| {
                            TransportError::Stream("engine event receiver closed".into())
                        })?;
                    Ok(turn("async-final", vec![final_item]))
                }
                _ => Err(TransportError::Stream("unexpected replay request".into())),
            }
        }
    }

    struct LateFinal {
        requests: Arc<Mutex<Vec<ResponsesRequest>>>,
        started: Arc<Notify>,
        response_finished: Arc<Notify>,
        second_request: Arc<Notify>,
        ready: Option<ReadySettlement>,
    }

    struct ReadySettlement {
        response: usize,
        final_answer: bool,
        scheduler: Arc<JobScheduler>,
        store: Arc<Store>,
        release: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    impl ReadySettlement {
        async fn finish(&self, response: usize) {
            if response == self.response {
                self.release
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(())
                    .unwrap();
                let operation = self.store.claims(&CallId("late-call".into())).unwrap()[0]
                    .operation
                    .clone();
                self.scheduler.wait(&operation).await.unwrap();
            }
        }
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for LateFinal {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            unreachable!("streaming path expected")
        }

        async fn create_streaming(
            &self,
            request: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let request = request.request().clone();
            let mut response_output_indices = 0_u64..;
            let index = {
                let mut requests = self.requests.lock().unwrap();
                let index = requests.len();
                requests.push(request);
                index
            };
            if index == 0 {
                let call = Item(json!({
                    "type":"function_call","call_id":"late-call","name":"slow","async":true,"arguments":"{}"
                }));
                let final_item = Item(json!({
                    "type":"message","role":"assistant","phase": if self.ready.as_ref().is_some_and(|ready| ready.response == 1) { "commentary" } else { "final_answer" },"content":"provisional"
                }));
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(call.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                    .await
                    .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(final_item.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                    .await
                    .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
                tokio::time::timeout(std::time::Duration::from_secs(2), self.started.notified())
                    .await
                    .map_err(|_| TransportError::Stream("slow provider never began".into()))?;
                if let Some(ready) = &self.ready {
                    ready.finish(index).await;
                }
                self.response_finished.notify_one();
                Ok(turn("late-provisional", vec![call, final_item]))
            } else if index == 1
                || (index == 2 && self.ready.as_ref().is_some_and(|ready| ready.response == 1))
            {
                self.second_request.notify_one();
                let final_item = Item(json!({
                    "type":"message","role":"assistant","phase": if self.ready.as_ref().is_some_and(|ready| ready.response == index && !ready.final_answer) { "commentary" } else { "final_answer" },"content":"continued"
                }));
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(final_item.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                    .await
                    .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
                if let Some(ready) = &self.ready {
                    ready.finish(index).await;
                }
                Ok(turn(
                    if final_item.0["phase"] == "final_answer" {
                        "late-continued"
                    } else {
                        "late-intermediate"
                    },
                    vec![final_item],
                ))
            } else {
                Err(TransportError::Stream("unexpected replay request".into()))
            }
        }
    }

    struct WaitEnvelopeTransport {
        requests: Arc<Mutex<Vec<ResponsesRequest>>>,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for WaitEnvelopeTransport {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            unreachable!("streaming path expected")
        }

        async fn create_streaming(
            &self,
            request: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let request = request.request().clone();
            let mut response_output_indices = 0_u64..;
            let index = {
                let mut requests = self.requests.lock().unwrap();
                let index = requests.len();
                requests.push(request);
                index
            };
            let item = if index == 0 {
                Item(json!({
                    "type":"function_call","call_id":"wait-envelope","name":"wait_agent","arguments":"{}"
                }))
            } else {
                Item(json!({
                    "type":"message","role":"assistant","phase":"final_answer","content":"resumed"
                }))
            };
            sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(item.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                .await
                .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
            Ok(turn(
                if index == 0 { "wait" } else { "resumed" },
                vec![item],
            ))
        }
    }

    struct QueueInboxBeforeContinuation {
        requests: Arc<Mutex<Vec<ResponsesRequest>>>,
        store: Arc<Store>,
        recipient: AgentPath,
        inbox_item: Item,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for QueueInboxBeforeContinuation {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            unreachable!("streaming path expected")
        }

        async fn create_streaming(
            &self,
            request: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let request = request.request().clone();
            let mut response_output_indices = 0_u64..;
            let index = {
                let mut requests = self.requests.lock().unwrap();
                let index = requests.len();
                requests.push(request);
                index
            };
            let items = if index == 0 {
                self.store
                    .add_envelope(
                        "/root/child",
                        &self.recipient.0,
                        "AtBoundary",
                        &self.inbox_item,
                        None,
                    )
                    .map_err(|error| TransportError::Stream(error.to_string()))?;
                vec![Item(json!({
                    "type":"function_call","call_id":"queued-continuation","name":"echo","arguments":"{}"
                }))]
            } else {
                vec![Item(json!({
                    "type":"message","role":"assistant","phase":"final_answer","content":"done"
                }))]
            };
            for item in &items {
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(item.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                    .await
                    .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
            }
            Ok(turn(
                if index == 0 {
                    "queued-before-next"
                } else {
                    "queued-next"
                },
                items,
            ))
        }
    }

    struct GateProvider {
        started: Arc<Notify>,
        response_completed: Arc<std::sync::atomic::AtomicBool>,
        started_early: Arc<std::sync::atomic::AtomicBool>,
    }
    #[async_trait]
    impl Provider for GateProvider {
        async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
            self.started_early.store(
                !self
                    .response_completed
                    .load(std::sync::atomic::Ordering::SeqCst),
                std::sync::atomic::Ordering::SeqCst,
            );
            self.started.notify_one();
            Ok(json!({"ok":true}))
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct ControlledStream {
        requests: Arc<Mutex<Vec<ResponsesRequest>>>,
        started: Arc<Notify>,
        response_completed: Arc<std::sync::atomic::AtomicBool>,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for ControlledStream {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            Err(TransportError::Stream(
                "controlled transport must use streaming".into(),
            ))
        }

        async fn create_streaming(
            &self,
            request: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let request = request.request().clone();
            let mut response_output_indices = 0_u64..;
            let turn_index = {
                let mut requests = self.requests.lock().unwrap();
                let index = requests.len();
                requests.push(request);
                index
            };
            if turn_index == 0 {
                let call = Item(json!({
                    "type":"function_call","call_id":"gate-call","name":"echo","arguments":"{}"
                }));
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(call.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                    .await
                    .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
                tokio::time::timeout(std::time::Duration::from_secs(2), self.started.notified())
                    .await
                    .map_err(|_| {
                        TransportError::Stream("tool did not start before completion".into())
                    })?;
                self.response_completed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(turn("gated-call", vec![call]))
            } else {
                let final_item = Item(json!({
                    "type":"message","role":"assistant","phase":"final_answer","content":"done"
                }));
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(final_item.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                    .await
                    .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
                Ok(turn("gated-final", vec![final_item]))
            }
        }
    }

    fn turn(id: &str, items: Vec<Item>) -> ResponsesTurn {
        ResponsesTurn {
            response_id: id.into(),
            items,
            usage: Usage {
                input_tokens: Some(3),
                output_tokens: Some(2),
                cached_tokens: Some(1),
                cache_write_tokens: Some(0),
                ..Usage::default()
            },
        }
    }

    struct PendingAProvider {
        a_started: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        b_started: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release_b: tokio::sync::Mutex<tokio::sync::oneshot::Receiver<()>>,
    }

    #[async_trait]
    impl Provider for PendingAProvider {
        async fn call(&self, name: &str, _args: Value) -> Result<Value, ProviderError> {
            match name {
                "A" => {
                    if let Some(started) = self.a_started.lock().await.take() {
                        let _ = started.send(());
                    }
                    std::future::pending().await
                }
                "B" => {
                    if let Some(started) = self.b_started.lock().await.take() {
                        let _ = started.send(());
                    }
                    let mut release = self.release_b.lock().await;
                    (&mut *release)
                        .await
                        .map_err(|_| ProviderError::Tool("B release dropped".into()))?;
                    Ok(json!({"original":"B-result"}))
                }
                _ => Err(ProviderError::Tool(
                    format!("unexpected tool {name}").into(),
                )),
            }
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct DeliverBWhileAPending {
        requests: Arc<Mutex<Vec<ResponsesRequest>>>,
        scheduler: Arc<JobScheduler>,
        store: Arc<Store>,
        a_started: tokio::sync::Mutex<tokio::sync::oneshot::Receiver<()>>,
        b_started: tokio::sync::Mutex<tokio::sync::oneshot::Receiver<()>>,
        release_b: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        third_request: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl ResponsesTransport for DeliverBWhileAPending {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            request: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            let request = request.request().clone();
            let index = {
                let mut requests = self.requests.lock().unwrap();
                let index = requests.len();
                requests.push(request);
                index
            };
            match index {
                0 => Ok(turn(
                    "a-and-b",
                    vec![
                        Item(json!({
                            "type":"function_call","call_id":"call-A","async":true,"name":"A","arguments":"{}"
                        })),
                        Item(json!({
                            "type":"function_call","call_id":"call-B","async":true,"name":"B","arguments":"{}"
                        })),
                    ],
                )),
                1 => {
                    let mut a_started = self.a_started.lock().await;
                    tokio::time::timeout(std::time::Duration::from_secs(2), &mut *a_started)
                        .await
                        .map_err(|_| TransportError::Stream("A did not start".into()))?
                        .map_err(|_| TransportError::Stream("A start signal dropped".into()))?;
                    let mut b_started = self.b_started.lock().await;
                    tokio::time::timeout(std::time::Duration::from_secs(2), &mut *b_started)
                        .await
                        .map_err(|_| TransportError::Stream("B did not start".into()))?
                        .map_err(|_| TransportError::Stream("B start signal dropped".into()))?;
                    self.release_b
                        .lock()
                        .await
                        .take()
                        .ok_or_else(|| TransportError::Stream("B already released".into()))?
                        .send(())
                        .map_err(|_| TransportError::Stream("B job stopped".into()))?;
                    tokio::time::timeout(std::time::Duration::from_secs(2), async {
                        loop {
                            if self
                                .scheduler
                                .output(
                                    &self.store.claims(&CallId("call-B".into())).unwrap()[0]
                                        .operation,
                                )
                                .await
                                .ok()
                                .flatten()
                                .is_some()
                            {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .map_err(|_| TransportError::Stream("B did not settle".into()))?;
                    Ok(turn(
                        "intermediate",
                        vec![Item(json!({
                            "type":"message","role":"assistant","content":"continue"
                        }))],
                    ))
                }
                2 => {
                    self.third_request.notify_one();
                    Ok(turn(
                        "final",
                        vec![Item(json!({
                            "type":"message","role":"assistant","phase":"final_answer","content":"done"
                        }))],
                    ))
                }
                _ => Err(TransportError::Stream("unexpected extra request".into())),
            }
        }
    }

    #[tokio::test]
    async fn wave18_async_b_delivered_while_a_pending() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let scheduler = Arc::new(JobScheduler::new(2).unwrap());
        let (a_started_tx, a_started_rx) = tokio::sync::oneshot::channel();
        let (b_started_tx, b_started_rx) = tokio::sync::oneshot::channel();
        let (release_b_tx, release_b_rx) = tokio::sync::oneshot::channel();
        let third_request = Arc::new(Notify::new());
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, PendingAProvider, _>::with_transport(
            DeliverBWhileAPending {
                requests: requests.clone(),
                scheduler: scheduler.clone(),
                store: store.clone(),
                a_started: tokio::sync::Mutex::new(a_started_rx),
                b_started: tokio::sync::Mutex::new(b_started_rx),
                release_b: tokio::sync::Mutex::new(Some(release_b_tx)),
                third_request: third_request.clone(),
            },
            store.clone(),
            scheduler.clone(),
            Arc::new(PendingAProvider {
                a_started: tokio::sync::Mutex::new(Some(a_started_tx)),
                b_started: tokio::sync::Mutex::new(Some(b_started_tx)),
                release_b: tokio::sync::Mutex::new(release_b_rx),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "wave18-async-b".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let run = tokio::spawn(async move {
            engine
                .run(
                    None,
                    vec![Item::user_text("go")],
                    cancel_rx,
                    empty_mailbox(),
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), third_request.notified())
            .await
            .expect("model received another request with B settled and A pending");
        assert_eq!(
            scheduler
                .output(&store.claims(&CallId("call-A".into())).unwrap()[0].operation)
                .await
                .unwrap(),
            None,
            "A is still pending when B is supplied"
        );
        cancel_tx.send(true).unwrap();
        assert!(matches!(
            run.await.unwrap(),
            Err(EngineError::Cancelled { .. })
        ));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let delivered = requests[2]
            .input
            .iter()
            .filter(|item| {
                item.0["type"] == "function_call_output" && item.0["call_id"] == "call-B"
            })
            .collect::<Vec<_>>();
        assert_eq!(
            delivered.len(),
            1,
            "B's original output is delivered exactly once"
        );
        assert_eq!(
            serde_json::from_str::<Value>(delivered[0].0["output"].as_str().unwrap()).unwrap()["original"],
            "B-result"
        );
        assert!(
            !requests[2].input.iter().any(|item| {
                item.0["type"] == "function_call_output" && item.0["call_id"] == "call-A"
            }),
            "A remains unanswered while B is delivered"
        );
    }

    struct OutputRecorder(tokio::sync::mpsc::UnboundedSender<ModelOutput>);
    impl ModelOutputObserver for OutputRecorder {
        fn observe(&self, output: ModelOutput) {
            self.0.send(output).unwrap();
        }
    }
    struct PartialForever;
    #[async_trait::async_trait]
    impl ResponsesTransport for PartialForever {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            unreachable!()
        }
        async fn create_streaming(
            &self,
            _: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            sink.send(StreamEvent::Delta {
                item_id: "partial".into(),
                channel: OutputChannel::Assistant,
                index: 0,
                text: "incomplete".into(),
                tool_name: None,
            })
            .await
            .unwrap();
            std::future::pending().await
        }
    }
    #[tokio::test]
    async fn live_output_provider_cancellation_stops_incomplete_partial() {
        let (outputs, mut received) = tokio::sync::mpsc::unbounded_channel();
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            PartialForever,
            Arc::new(Store::memory().unwrap()),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "partial-test".into(),
                agent: AgentPath("/root".into()),
            },
        )
        .with_output_observer(Arc::new(OutputRecorder(outputs)));
        let (cancel, cancellation) = watch::channel(false);
        let running = tokio::spawn(async move {
            engine
                .run(None, vec![], cancellation, empty_mailbox())
                .await
        });
        let scope = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let output = received.recv().await.unwrap();
                if matches!(output.update, ModelOutputUpdate::Delta { .. }) {
                    break output.request_id;
                }
            }
        })
        .await
        .unwrap();
        cancel.send_replace(true);
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), running)
                .await
                .unwrap()
                .unwrap(),
            Err(EngineError::Cancelled { .. })
        ));
        assert!(
            matches!(received.recv().await.unwrap(),ModelOutput {request_id,update:ModelOutputUpdate::Stopped,..} if request_id == scope)
        );
    }
    struct OutputBeforeTool {
        stream_release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for OutputBeforeTool {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            unreachable!()
        }
        async fn create_streaming(
            &self,
            _: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let mut response_output_indices = 0_u64..;
            let release = self.stream_release.lock().await.take();
            if let Some(release) = release {
                sink.send(StreamEvent::Delta {
                    item_id: "assistant-live".into(),
                    channel: OutputChannel::Assistant,
                    index: 0,
                    text: "Before tool".into(),
                    tool_name: None,
                })
                .await
                .unwrap();
                let message = Item(
                    json!({"id":"assistant-live","type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Before tool"}]}),
                );
                let call = Item(
                    json!({"id":"tool-live","type":"function_call","call_id":"slow-live","name":"slow","arguments":"{}"}),
                );
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(message.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                    .await
                    .unwrap();
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(call.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                    .await
                    .unwrap();
                release.await.unwrap();
                Ok(turn("streamed", vec![message, call]))
            } else {
                Ok(turn(
                    "finished",
                    vec![Item(
                        json!({"id":"final-live","type":"message","role":"assistant","phase":"final_answer","content":"After tool"}),
                    )],
                ))
            }
        }
    }
    #[tokio::test]
    async fn live_output_is_visible_before_provider_and_tool_complete() {
        let (stream_release, stream_wait) = tokio::sync::oneshot::channel();
        let (tool_release, tool_wait) = tokio::sync::oneshot::channel();
        let started = Arc::new(Notify::new());
        let provider = Arc::new(SlowProvider {
            started: started.clone(),
            release: tokio::sync::Mutex::new(Some(tool_wait)),
            released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        let (outputs, mut received) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, SlowProvider, _>::with_transport(
            OutputBeforeTool {
                stream_release: tokio::sync::Mutex::new(Some(stream_wait)),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            provider,
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "live-test".into(),
                agent: AgentPath("/root".into()),
            },
        )
        .with_output_observer(Arc::new(OutputRecorder(outputs)));
        let (_cancel, cancellation) = watch::channel(false);
        let running = tokio::spawn(async move {
            engine
                .run(None, vec![], cancellation, empty_mailbox())
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        assert!(
            !running.is_finished(),
            "provider and tool gates remain closed"
        );
        let mut delta = None;
        let committed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let output = received.recv().await.unwrap();
                match &output.update {
                    ModelOutputUpdate::Delta { text, item_id, .. } => {
                        assert_eq!(text, "Before tool");
                        assert_eq!(item_id, "assistant-live");
                        delta = Some(output.request_id);
                    }
                    ModelOutputUpdate::Committed {
                        item_id: Some(id),
                        hash,
                    } if id == "assistant-live" => break (output.request_id, hash.clone()),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(delta.as_ref(), Some(&committed.0));
        assert_eq!(
            store.get_item(&committed.1).unwrap().unwrap().0["id"],
            "assistant-live"
        );
        assert!(
            store
                .items(&committed.0)
                .unwrap()
                .iter()
                .any(|i| i.0["id"] == "assistant-live")
        );
        tool_release.send(()).unwrap();
        stream_release.send(()).unwrap();
        let completion = tokio::time::timeout(std::time::Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            completion
                .transcript
                .iter()
                .any(|i| i.0["type"] == "function_call_output")
        );
        let tool_output = completion
            .transcript
            .iter()
            .find(|i| i.0["type"] == "function_call_output")
            .unwrap();
        let tool_hash = blake3::hash(&serde_json::to_vec(tool_output).unwrap())
            .to_hex()
            .to_string();
        let mut saw_tool_commit = false;
        while let Ok(output) = received.try_recv() {
            if matches!(output.update, ModelOutputUpdate::Committed {hash, ..} if hash.0 == tool_hash)
            {
                saw_tool_commit = true;
            }
        }
        assert!(
            saw_tool_commit,
            "tool output storage also invalidates retained history"
        );
    }

    #[tokio::test]
    async fn engine_compaction_installs_new_window_before_next_response() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let call = Item(json!({
            "type":"function_call","call_id":"compact-call","name":"echo","arguments":"{}"
        }));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [
                    turn("before-compact", vec![call]),
                    turn(
                        "server-compact",
                        vec![Item(json!({"type":"compaction","encrypted_content":"opaque"}))],
                    ),
                    turn(
                        "after-compact",
                        vec![Item(json!({
                            "type":"message","role":"assistant","phase":"final_answer","content":"done"
                        }))],
                    ),
                ]
                .into(),
            ),
        };
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Medium,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        )
        .with_compaction_threshold(3);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let completion = engine
            .run(
                None,
                vec![Item(
                    json!({"type":"message","role":"user","content":"keep"}),
                )],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .unwrap();
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(
            sent[1].input.last().unwrap().0["type"],
            "compaction_trigger"
        );
        assert!(!sent[1].input.iter().any(Item::is_configuration_update));
        assert_eq!(sent[2].input[0].0["role"], "developer");
        assert!(
            sent[2]
                .input
                .iter()
                .any(|item| item.0["type"] == "compaction")
        );
        assert_eq!(
            sent[2].input.last().unwrap().configuration_effort(),
            Some(Effort::Medium)
        );
        assert!(
            sent[2]
                .input
                .iter()
                .any(|item| item.0["role"] == "user" && item.0["content"] == "keep")
        );
        assert!(
            !sent[2]
                .input
                .iter()
                .any(|item| item.0["call_id"] == "compact-call")
        );
        assert_eq!(
            completion.transcript,
            sent[2]
                .input
                .iter()
                .cloned()
                .chain(completion.turn.items)
                .collect::<Vec<_>>()
        );
        let compact_request = completion.head_request;
        assert!(store.is_compaction_boundary(&compact_request).unwrap());
        assert!(
            store
                .request(&compact_request)
                .unwrap()
                .unwrap()
                .parent
                .is_some()
        );
    }

    fn committed_model_switch(
        store: &Store,
        origin: &crate::model::ConversationIdentity,
        agent: &AgentPath,
        model_a: &str,
        model_b: &str,
    ) -> RequestId {
        let source = RequestId("model-switch-source".into());
        let call = Item(json!({
            "type":"custom_tool_call",
            "call_id":"model-switch-call",
            "name":"edit_context",
            "input":"{}"
        }));
        let mut items = vec![Item::user_text("continue")];
        items.extend((0..12).map(|index| {
            Item(json!({
                "type":"message",
                "role":"assistant",
                "content":format!("old assistant context {index}: {}", "x".repeat(512))
            }))
        }));
        items.push(call);
        store
            .write_request(
                &source,
                None,
                &agent.0,
                &items,
                crate::store::Usage::default(),
            )
            .unwrap();
        store.set_effort(&source, Effort::Low).unwrap();
        let operation = store
            .claim(&CallId("model-switch-call".into()), &source)
            .unwrap();
        store.initialize_context_model(origin, model_a).unwrap();
        let snapshot = store.begin_context(&operation, &source).unwrap();
        let draft = crate::context::ContextDraft {
            document: snapshot.document.clone(),
            next_model: Some(model_b.into()),
            next_effort: None,
        };
        let selected = store
            .commit_context(crate::context::ContextCommit {
                snapshot: &snapshot,
                draft: &draft,
                output: &crate::turn::JobOutput::Completed(Ok(json!({"updated":true}))),
                pending: &[],
            })
            .unwrap()
            .head;
        let opaque = Item(json!({
            "type":"reasoning",
            "id":"reasoning-from-model-b",
            "encrypted_content":"opaque-model-b"
        }));
        store
            .record_replay_turn_for_target(
                &selected,
                &ResponsesRequest {
                    input: vec![],
                    instructions: "instruction".into(),
                    tools: vec![].into(),
                    tools_allowed: None,
                    model: model_b.into(),
                    pinned_effort: Effort::Low,
                    session_id: "model-switch-fixture".into(),
                    prompt_cache_comparison: None,
                },
                &ResponsesTurn {
                    response_id: "model-b-response".into(),
                    items: vec![opaque],
                    usage: Usage::default(),
                },
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            )
            .unwrap();
        selected
    }

    #[tokio::test]
    async fn automatic_compaction_uses_committed_model_for_both_strategies() {
        for strategy in [CompactionStrategy::Server, CompactionStrategy::PlainText] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let compact_turn = match strategy {
                CompactionStrategy::Server => turn(
                    "server-compact",
                    vec![Item(json!({
                        "type":"compaction",
                        "encrypted_content":"opaque"
                    }))],
                ),
                CompactionStrategy::PlainText => turn(
                    "text-summary",
                    vec![Item(json!({
                        "type":"message",
                        "role":"assistant",
                        "content":"A concise handoff."
                    }))],
                ),
            };
            let mut before_compact = turn(
                "before-compact",
                vec![Item(json!({
                    "type":"function_call",
                    "call_id":"compact-call",
                    "name":"echo",
                    "arguments":"{}"
                }))],
            );
            before_compact.usage.input_tokens = Some(10);
            let replay = Replay {
                requests: requests.clone(),
                turns: Mutex::new(
                    [
                        before_compact,
                        compact_turn,
                        turn(
                            "after-compact",
                            vec![Item(json!({
                                "type":"message",
                                "role":"assistant",
                                "phase":"final_answer",
                                "content":"done"
                            }))],
                        ),
                    ]
                    .into(),
                ),
            };
            let store = Arc::new(Store::memory().unwrap());
            let agent = AgentPath("/root".into());
            let engine = Engine::<FakeAuth, Echo, _>::with_transport(
                replay,
                store.clone(),
                Arc::new(JobScheduler::new(1).unwrap()),
                Arc::new(Echo),
                EngineConfig {
                    instructions: "instruction".into(),
                    tools: vec![],
                    model: "model-a".into(),
                    effort: Effort::Low,
                    session_id: "model-compaction".into(),
                    agent: agent.clone(),
                },
            );
            let head = committed_model_switch(&store, &engine.origin, &agent, "model-a", "model-b");
            let engine = match strategy {
                CompactionStrategy::Server => engine.with_compaction_threshold(1),
                CompactionStrategy::PlainText => engine.with_plain_text_compaction(
                    std::num::NonZeroU64::new(1).expect("positive compaction input threshold"),
                ),
            };
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            engine
                .run(Some(head), vec![], cancel_rx, empty_mailbox())
                .await
                .unwrap();

            let sent = requests.lock().unwrap();
            assert_eq!(sent.len(), 3, "{strategy:?}");
            assert_eq!(sent[0].model, "model-b", "{strategy:?} normal request");
            assert_eq!(sent[1].model, "model-b", "{strategy:?} compaction request");
            let event = store
                .events(None)
                .unwrap()
                .into_iter()
                .find(|event| event.kind == "compaction")
                .expect("boundary event");
            let payload: serde_json::Value = serde_json::from_str(&event.payload).unwrap();
            if strategy == CompactionStrategy::Server {
                let issuer: RequestId =
                    serde_json::from_value(payload["exact"]["provider_request"].clone()).unwrap();
                assert_eq!(payload["exact"]["selected"], json!([[1, 0]]));
                assert_eq!(
                    store.provider_request_purpose(&issuer).unwrap(),
                    Some(crate::store::ProviderRequestPurpose::ServerCompaction)
                );
                let issued = store.replay_turns(&issuer).unwrap();
                let [record] = issued.as_slice() else {
                    panic!("one server compaction response")
                };
                assert_eq!(record.request, issuer);
                assert_eq!(record.model_request.model, sent[1].model);
                assert_eq!(record.model_response.response_id, "server-compact");
                assert_eq!(record.model_response.items.len(), 1);
                assert_eq!(
                    record.model_response.items[0].0["encrypted_content"],
                    "opaque"
                );
                assert!(
                    store
                        .events(event.request.as_ref())
                        .unwrap()
                        .iter()
                        .filter(|event| event.kind == "model_turn")
                        .all(|event| {
                            let payload: serde_json::Value =
                                serde_json::from_str(&event.payload).unwrap();
                            payload["response"]["response_id"] != "server-compact"
                        })
                );
            } else {
                assert!(payload.get("exact").is_none());
                assert!(payload.get("evidence").is_none());
            }
            assert!(sent[0].input.iter().any(|item| {
                item.0["id"] == "reasoning-from-model-b"
                    && item.0["encrypted_content"] == "opaque-model-b"
            }));
            assert!(sent[1].input.iter().any(|item| {
                item.0["id"] == "reasoning-from-model-b"
                    && item.0["encrypted_content"] == "opaque-model-b"
            }));
        }
    }

    #[tokio::test]
    async fn engine_compaction_carries_unanswered_call_and_late_output() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let provider = Arc::new(SlowProvider {
            started: Arc::new(Notify::new()),
            release: tokio::sync::Mutex::new(Some(release_rx)),
            released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        let call = Item(json!({
            "type":"function_call","call_id":"carried-slow","async":true,"name":"slow","arguments":"{}"
        }));
        let mut provisional = turn(
            "provisional",
            vec![Item(json!({
                "type":"message","role":"assistant","phase":"final_answer","content":"before output"
            }))],
        );
        provisional.usage.input_tokens = Some(0);
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [
                    turn("pending", vec![call.clone()]),
                    turn(
                        "compact",
                        vec![Item(json!({"type":"compaction","encrypted_content":"opaque"}))],
                    ),
                    provisional,
                    turn(
                        "final",
                        vec![Item(json!({
                            "type":"message","role":"assistant","phase":"final_answer","content":"after output"
                        }))],
                    ),
                ]
                .into(),
            ),
        };
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, SlowProvider, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            provider,
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        )
        .with_compaction_threshold(3);
        let release_requests = requests.clone();
        tokio::spawn(async move {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if release_requests.lock().unwrap().len() >= 3 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("successor request after compaction");
            release_tx.send(()).expect("slow job still pending");
        });
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let completion = engine
            .run(None, vec![], cancel_rx, empty_mailbox())
            .await
            .unwrap();
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 4);
        assert!(sent[2].input.iter().any(|item| item == &call));
        let is_late_output = |item: &&Item| {
            item.0["type"] == "function_call_output" && item.0["call_id"] == "carried-slow"
        };
        assert_eq!(sent[2].input.iter().filter(is_late_output).count(), 0);
        assert_eq!(sent[3].input.iter().filter(is_late_output).count(), 1);
        assert_eq!(completion.turn.response_id, "final");
        assert!(completion.transcript.iter().any(|item| {
            item.0["type"] == "function_call_output" && item.0["call_id"] == "carried-slow"
        }));
        assert!(completion.transcript.iter().any(|item| item == &call));
        assert_eq!(store.pending_at(&completion.head_request).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn engine_compaction_failure_cleans_pending_claim_without_installing_window() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel();
        let provider = Arc::new(SlowProvider {
            started: Arc::new(Notify::new()),
            release: tokio::sync::Mutex::new(Some(release_rx)),
            released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [
                    turn(
                        "pending",
                        vec![Item(json!({
                            "type":"function_call","call_id":"failed-compact","async":true,"name":"slow","arguments":"{}"
                        }))],
                    ),
                    turn(
                        "not-a-compaction",
                        vec![Item(json!({"type":"message","role":"assistant","content":"wrong"}))],
                    ),
                ]
                .into(),
            ),
        };
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, SlowProvider, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            provider,
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        )
        .with_compaction_threshold(3);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            engine.run(None, vec![], cancel_rx, empty_mailbox()),
        )
        .await
        .expect("compaction failure must not wait on job")
        .unwrap_err();
        assert!(matches!(error, EngineError::Compact(_)));
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert!(store.recover_pending().unwrap().is_empty());
        let claims = store.claims(&CallId("failed-compact".into())).unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].state, crate::store::ClaimState::Settled);
        let output = store
            .get_item(&claims[0].output.clone().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(output.0["output"].as_str().unwrap()).unwrap(),
            json!({"error":"job cancelled"})
        );
    }

    #[tokio::test]
    async fn pending_set_effort_follows_tool_output_before_next_model_request() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (release_first_turn, release_first_turn_rx) = tokio::sync::oneshot::channel();
        let replay = EffortSettlementBarrier {
            replay: Replay {
                requests: requests.clone(),
                turns: Mutex::new(
                    [
                        turn(
                            "effort-call",
                            vec![Item(json!({
                                "type":"function_call",
                                "call_id":"set-effort-call",
                                "name":"set_effort",
                                "arguments":"{\"effort\":\"high\"}"
                            }))],
                        ),
                        turn(
                            "effort-final",
                            vec![Item(json!({
                                "type":"message","role":"assistant","phase":"final_answer","content":"done"
                            }))],
                        ),
                    ]
                    .into(),
                ),
            },
            release_first_turn: tokio::sync::Mutex::new(Some(release_first_turn_rx)),
        };
        let store = Arc::new(Store::memory().unwrap());
        let head = RequestId("effort-tool-output-head".into());
        store
            .write_request(&head, None, "/root", &[], StoredUsage::default())
            .unwrap();
        store.set_effort(&head, Effort::Low).unwrap();
        store
            .admit_agent(
                &AgentPath("/root".into()),
                None,
                Some(&head),
                &json!({}),
                &json!({"kind":"root"}),
            )
            .unwrap();
        let completed = Arc::new(Notify::new());
        let provider = Arc::new(SetEffortProvider {
            service: crate::agent_runtime::StoreAgentToolService::new(
                store.clone(),
                AgentPath("/root".into()),
            ),
            completed: completed.clone(),
        });

        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        let engine = Engine::<FakeAuth, SetEffortProvider, _>::with_transport(
            replay,
            store.clone(),
            scheduler.clone(),
            provider,
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let run = tokio::spawn(async move {
            engine
                .run(Some(head), vec![], cancel_rx, empty_mailbox())
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), completed.notified())
            .await
            .expect("set_effort updated the pending request boundary");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if scheduler
                    .output(&store.claims(&CallId("set-effort-call".into())).unwrap()[0].operation)
                    .await
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("set_effort output settled before the model response completes");
        release_first_turn
            .send(())
            .expect("release the response only after tool settlement");
        run.await.unwrap().unwrap();

        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].input.len(), 1);
        let history = &sent[1].input;
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].configuration_effort(), Some(Effort::Low));
        assert_eq!(history[1].0["type"], "function_call");
        assert_eq!(history[2].0["type"], "function_call_output");
        assert_eq!(history[2].0["output"], "{\"effective\":\"high\"}");
        assert_eq!(history[3].configuration_effort(), Some(Effort::High));
        assert_eq!(sent[0].pinned_effort, Effort::Low);
        assert_eq!(sent[1].pinned_effort, Effort::Low);
        assert_eq!(
            history
                .iter()
                .filter(|item| item.configuration_effort() == Some(Effort::High))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn replay_sends_full_history_after_immediate_tool_dispatch() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let mut turns = [
            turn(
                "r1",
                vec![Item(json!({
                    "type":"function_call","call_id":"c1","name":"echo","arguments":"{\"x\":1}"
                }))],
            ),
            turn(
                "r2",
                vec![Item(json!({
                    "type":"function_call","call_id":"c2","name":"echo","arguments":"{\"x\":2}"
                }))],
            ),
            turn(
                "r3",
                vec![Item(json!({
                    "type":"message","role":"assistant","phase":"final_answer","content":"done"
                }))],
            ),
        ];
        turns[1].usage.cached_tokens = None;
        turns[1].usage.cache_write_tokens = None;
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(turns.into()),
        };
        let path = std::env::temp_dir().join(format!("harness-engine-{}.db", uuid::Uuid::new_v4()));
        let store = Arc::new(Store::open(&path).unwrap());
        let scheduler = Arc::new(JobScheduler::new(2).unwrap());
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            scheduler,
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let result = engine
            .run(
                None,
                vec![Item::user_text("go")],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .unwrap();
        assert_eq!(result.turn.response_id, "r3");

        let expected_history = {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            for request in requests.iter() {
                assert_eq!(
                    request.pinned_effort,
                    request
                        .input
                        .iter()
                        .find_map(Item::configuration_effort)
                        .expect("every sent history has an effort pin")
                );
            }
            assert_eq!(requests[0].input.len(), 2);
            assert_eq!(requests[0].input[1].0["type"], "configuration_update");
            let second = &requests[1].input;
            assert_eq!(second[0].0["content"], "go");
            assert_eq!(second[1].0["type"], "configuration_update");
            assert_eq!(second[2].0["type"], "function_call");
            assert_eq!(second[3].0["type"], "function_call_output");
            assert_eq!(second[3].0["call_id"], "c1");
            let output: Value =
                serde_json::from_str(second[3].0["output"].as_str().unwrap()).unwrap();
            assert_eq!(output, json!({"tool":"echo","args":{"x":1}}));
            let third = &requests[2].input;
            assert_eq!(third[4].0["type"], "function_call");
            assert_eq!(third[4].0["call_id"], "c2");
            assert_eq!(third[5].0["type"], "function_call_output");
            assert_eq!(third[5].0["call_id"], "c2");
            let output: Value =
                serde_json::from_str(third[5].0["output"].as_str().unwrap()).unwrap();
            assert_eq!(output, json!({"tool":"echo","args":{"x":2}}));
            let mut history = third.clone();
            history.push(Item(json!({
                "type":"message","role":"assistant","phase":"final_answer","content":"done"
            })));
            history
        };
        let usage_events: Vec<_> = store
            .events(None)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "responses_usage")
            .collect();
        assert_eq!(usage_events.len(), 3);
        for (event, expected) in
            usage_events
                .iter()
                .zip([(Some(1), Some(0)), (None, None), (Some(1), Some(0))])
        {
            let payload: Value = serde_json::from_str(&event.payload).unwrap();
            assert_eq!(payload["version"], 3);
            let usage: Usage = serde_json::from_value(payload).unwrap();
            assert_eq!((usage.cached_tokens, usage.cache_write_tokens), expected);
        }
        let request_ids: Vec<_> = usage_events
            .iter()
            .map(|event| event.request.clone().unwrap())
            .collect();
        assert_ne!(request_ids[0], request_ids[1]);
        assert_ne!(request_ids[1], request_ids[2]);
        let first = store.request(&request_ids[0]).unwrap().unwrap();
        let second = store.request(&request_ids[1]).unwrap().unwrap();
        let third = store.request(&request_ids[2]).unwrap().unwrap();
        assert_eq!(second.parent, Some(first.id.clone()));
        assert_eq!(third.parent, Some(second.id.clone()));
        let aggregate = store.usage_subtree(&first.id).unwrap();
        assert_eq!(aggregate.input_tokens, 9);
        assert_eq!(aggregate.output_tokens, 6);
        drop(engine);
        drop(store);
        let reopened = Arc::new(Store::open(&path).unwrap());
        let history = load_history(reopened.clone(), third.id.clone())
            .await
            .unwrap();
        assert_eq!(history, expected_history);
        let recorded = reopened.replay_turns(&first.id).unwrap();
        let sent = requests.lock().unwrap();
        assert_eq!(recorded.len(), sent.len());
        for (index, (recorded, sent)) in recorded.iter().zip(sent.iter()).enumerate() {
            assert_eq!(
                recorded.model_response.usage.cached_tokens,
                if index == 1 { None } else { Some(1) }
            );
            assert_eq!(
                recorded.model_response.usage.cache_write_tokens,
                if index == 1 { None } else { Some(0) }
            );
            assert_eq!(
                crate::transport::client::request_body(&recorded.model_request).unwrap(),
                crate::transport::client::request_body(sent).unwrap(),
            );
        }
        drop(reopened);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn successful_run_returns_complete_ordered_transcript_once() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let initial = Item::user_text("start");
        let call = Item(json!({
            "type":"function_call","call_id":"transcript-call","name":"echo","arguments":"{\"n\":7}"
        }));
        let final_item = Item(json!({
            "type":"message","role":"assistant","phase":"final_answer","content":"finished"
        }));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [
                    turn("transcript-one", vec![call.clone()]),
                    turn("transcript-two", vec![final_item.clone()]),
                ]
                .into(),
            ),
        };
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let completion = engine
            .run(None, vec![initial.clone()], cancel_rx, empty_mailbox())
            .await
            .unwrap();

        assert_eq!(completion.turn.response_id, "transcript-two");
        assert_eq!(
            completion.transcript,
            vec![
                initial.clone(),
                Item::configuration_update(Effort::Low),
                call,
                items::function_output(
                    &CallId("transcript-call".into()),
                    &crate::turn::JobOutput::Completed(Ok(json!({"tool":"echo","args":{"n":7}})))
                ),
                final_item,
            ]
        );
        assert_eq!(
            completion
                .transcript
                .iter()
                .filter(|item| **item == initial)
                .count(),
            1,
            "initial input is included exactly once"
        );
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert_eq!(
            load_history(store, completion.head_request).await.unwrap(),
            completion.transcript
        );
    }

    #[tokio::test]
    async fn run_from_head_uses_parent_once_and_chains_sequential_runs() {
        let path =
            std::env::temp_dir().join(format!("harness-engine-head-{}.db", uuid::Uuid::new_v4()));
        let store = Arc::new(Store::open(&path).unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let prefix = Item::user_text("old prefix");
        let parent = RequestId("existing-head".into());
        store
            .write_request(
                &parent,
                None,
                "/root",
                std::slice::from_ref(&prefix),
                StoredUsage::default(),
            )
            .unwrap();
        let first_new = Item::user_text("first new");
        let first_answer = Item(json!({
            "type":"message","role":"assistant","phase":"final_answer","content":"answer one"
        }));
        let second_new = Item::user_text("second new");
        let second_answer = Item(json!({
            "type":"message","role":"assistant","phase":"final_answer","content":"answer two"
        }));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [
                    turn("head-one", vec![first_answer.clone()]),
                    turn("head-two", vec![second_answer.clone()]),
                ]
                .into(),
            ),
        };
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "stable-session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let first = engine
            .run(
                Some(parent.clone()),
                vec![first_new.clone()],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .unwrap();
        let first_req = store.request(&first.head_request).unwrap().unwrap();
        assert_eq!(first_req.parent, Some(parent.clone()));
        assert_eq!(
            requests.lock().unwrap()[0].input,
            vec![
                prefix.clone(),
                first_new.clone(),
                Item::configuration_update(Effort::Low)
            ]
        );

        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let second = engine
            .run(
                Some(first.head_request.clone()),
                vec![second_new.clone()],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .unwrap();
        let second_req = store.request(&second.head_request).unwrap().unwrap();
        assert_eq!(second_req.parent, Some(first.head_request.clone()));
        let recorded = requests.lock().unwrap();
        assert_eq!(
            recorded[1].input,
            vec![
                prefix.clone(),
                first_new.clone(),
                Item::configuration_update(Effort::Low),
                first_answer.clone(),
                second_new.clone(),
            ]
        );
        assert_eq!(recorded[0].session_id, "stable-session");
        assert_eq!(recorded[1].session_id, "stable-session");
        assert_eq!(
            second.transcript,
            vec![
                prefix.clone(),
                first_new,
                Item::configuration_update(Effort::Low),
                first_answer,
                second_new,
                second_answer,
            ]
        );
        assert_eq!(
            second.transcript.iter().filter(|i| **i == prefix).count(),
            1
        );
        drop(recorded);
        drop(engine);
        drop(store);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn run_from_none_starts_with_only_new_items() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new(
                [turn(
                    "from-none",
                    vec![Item(json!({
                        "type":"message","role":"assistant","phase":"final_answer","content":"done"
                    }))],
                )]
                .into(),
            ),
        };
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            Arc::new(Store::memory().unwrap()),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "new-session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let new_item = Item::user_text("only this");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        engine
            .run(None, vec![new_item.clone()], cancel_rx, empty_mailbox())
            .await
            .unwrap();
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].input,
            vec![new_item, Item::configuration_update(Effort::Low)]
        );
        assert_eq!(recorded[0].session_id, "new-session");
    }

    #[tokio::test]
    async fn run_from_missing_head_fails_without_creating_a_fresh_root() {
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new([].into()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        assert!(matches!(
            engine
                .run(
                    Some(RequestId("no-such-head".into())),
                    vec![Item::user_text("new")],
                    cancel_rx,
                    empty_mailbox(),
                )
                .await,
            Err(EngineError::Store(StoreError::MissingRequest(id))) if id == "no-such-head"
        ));
        assert!(
            store
                .children_of(&RequestId("no-such-head".into()))
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn run_from_head_admits_unread_inbox_once_before_first_prompt() {
        let store = Arc::new(Store::memory().unwrap());
        let recipient = AgentPath("/root/worker".into());
        let task_item = Item(json!({
            "type":"message","role":"user","content":"NEW_TASK: do this"
        }));
        store
            .add_envelope("/root", &recipient.0, "task", &task_item, None)
            .unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let first_answer = Item(json!({
            "type":"message","role":"assistant","phase":"final_answer","content":"ack"
        }));
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: requests.clone(),
                turns: Mutex::new([
                    turn("inbox-first", vec![first_answer.clone()]),
                    turn(
                        "inbox-second",
                        vec![Item(json!({
                            "type":"message","role":"assistant","phase":"final_answer","content":"next"
                        }))],
                    ),
                ]
                .into()),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: recipient.clone(),
            },
        );

        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let first = engine
            .run(None, vec![], cancel_rx, empty_mailbox())
            .await
            .unwrap();
        assert_eq!(
            requests.lock().unwrap()[0].input,
            vec![Item::configuration_update(Effort::Low), task_item.clone()]
        );
        assert_eq!(
            store.items(&first.head_request).unwrap(),
            vec![
                Item::configuration_update(Effort::Low),
                task_item.clone(),
                first_answer.clone()
            ]
        );
        assert!(store.unread(&recipient.0).unwrap().is_empty());

        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let second = engine
            .run(
                Some(first.head_request.clone()),
                vec![],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].input,
            vec![
                Item::configuration_update(Effort::Low),
                task_item.clone(),
                first_answer
            ]
        );
        assert_eq!(
            second
                .transcript
                .iter()
                .filter(|item| **item == task_item)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn run_from_head_orders_new_input_before_inbox_items() {
        let store = Arc::new(Store::memory().unwrap());
        let recipient = AgentPath("/root/worker".into());
        let inbox_item = Item(json!({
            "type":"message","role":"user","content":"NEW_TASK: queued"
        }));
        store
            .add_envelope("/root", &recipient.0, "task", &inbox_item, None)
            .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            Replay {
                requests: requests.clone(),
                turns: Mutex::new([turn(
                    "input-before-inbox",
                    vec![Item(json!({
                        "type":"message","role":"assistant","phase":"final_answer","content":"done"
                    }))],
                )]
                .into()),
            },
            store,
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: recipient,
            },
        );
        let user_item = Item(json!({"type":"message","role":"user","content":"hello"}));
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        engine
            .run(None, vec![user_item.clone()], cancel_rx, empty_mailbox())
            .await
            .unwrap();
        assert_eq!(
            requests.lock().unwrap()[0].input,
            vec![
                user_item,
                Item::configuration_update(Effort::Low),
                inbox_item
            ]
        );
    }

    #[tokio::test]
    async fn starts_tool_from_item_done_before_response_completes() {
        let started = Arc::new(Notify::new());
        let response_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started_early = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(Store::memory().unwrap());
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        let transport = ControlledStream {
            requests,
            started: started.clone(),
            response_completed: response_completed.clone(),
        };
        let provider = Arc::new(GateProvider {
            started,
            response_completed,
            started_early: started_early.clone(),
        });
        let engine = Engine::<FakeAuth, GateProvider, _>::with_transport(
            transport,
            store,
            scheduler,
            provider,
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        engine
            .run(
                None,
                vec![Item::user_text("go")],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .unwrap();
        assert!(started_early.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn malformed_function_call_returns_typed_engine_error() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(Store::memory().unwrap());
        let invocation = Item(json!({
            "type":"function_call","call_id":"bad","name":"echo","arguments":"["
        }));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new([
                turn("malformed", vec![invocation.clone()]),
                turn("recovered", vec![Item(json!({
                    "type":"message","role":"assistant","phase":"final_answer","content":"recovered"
                }))]),
            ].into()),
        };
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let completion = engine
            .run(
                None,
                vec![Item::user_text("go")],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .unwrap();
        assert_eq!(completion.turn.response_id, "recovered");
        let claims = store.claims(&CallId("bad".into())).unwrap();
        let [claim] = claims.as_slice() else {
            panic!("one owned malformed call: {claims:?}")
        };
        assert_eq!(claim.state, crate::store::ClaimState::Settled);
        let retained = store
            .replay_tool_output_operation(&claim.operation)
            .unwrap()
            .unwrap();
        let crate::store::TerminalOutcome::Failure(failure) = &retained.terminal else {
            panic!(
                "expected a recoverable argument failure: {:?}",
                retained.terminal
            );
        };
        let reason = crate::item::FunctionArgumentError::InvalidJson;
        assert_eq!(failure.message(), format!("tool failed: {reason}"));
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let input = &sent[1].input;
        assert_eq!(&input[input.len() - 2..], &[invocation, retained.item]);
    }

    struct PendingProvider;
    #[async_trait]
    impl Provider for PendingProvider {
        async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
            std::future::pending().await
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct NeverComplete;
    #[async_trait::async_trait]
    impl ResponsesTransport for NeverComplete {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            std::future::pending().await
        }

        async fn create_streaming(
            &self,
            _: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let mut response_output_indices = 0_u64..;
            for (call_id, name) in [("cancel-one", "one"), ("cancel-two", "two")] {
                sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(Item(json!({
                    "type":"function_call","call_id":call_id,"name":name,"arguments":"{}"
                }))).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                .await
                .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
            }
            std::future::pending().await
        }
    }

    struct SignaledPendingProvider {
        started: Arc<Notify>,
    }
    #[async_trait]
    impl Provider for SignaledPendingProvider {
        async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
            self.started.notify_one();
            std::future::pending().await
        }

        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct FailAfterStart {
        started: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for FailAfterStart {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            unreachable!("streaming path expected")
        }

        async fn create_streaming(
            &self,
            _: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let mut response_output_indices = 0_u64..;
            sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(Item(json!({
                "type":"function_call","call_id":"transport-fail","name":"pending","arguments":"{}"
            }))).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
            .await
            .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
            self.started.notified().await;
            Err(TransportError::Stream("scripted response failure".into()))
        }
    }

    struct MalformedAfterStart {
        started: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl ResponsesTransport for MalformedAfterStart {
        fn response_contract(
            &self,
        ) -> Result<
            (
                crate::transport::ResponsesRoute,
                crate::transport::ResponsesProtocol,
            ),
            TransportError,
        > {
            Ok((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            ))
        }

        async fn create(
            &self,
            _: PreparedProviderRequest,
        ) -> Result<ResponsesTurn, TransportError> {
            unreachable!("streaming path expected")
        }

        async fn create_streaming(
            &self,
            _: PreparedProviderRequest,
            sink: tokio::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<ResponsesTurn, TransportError> {
            let mut response_output_indices = 0_u64..;
            let first = Item(json!({
                "type":"function_call","call_id":"before-malformed","name":"pending","arguments":"{}"
            }));
            let malformed = Item(json!({
                "type":"function_call","call_id":"malformed-later","name":"","arguments":"{}"
            }));
            sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(first.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                .await
                .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
            self.started.notified().await;
            sink.send({
                    let event = crate::transport::sse::ResponseAssembly::default().accept(
                        &json!({"type":"response.output_item.done", "output_index":response_output_indices.next().unwrap(), "item":(malformed.clone()).0}).to_string()
                    ).unwrap().unwrap();
                    event
                })
                .await
                .map_err(|_| TransportError::Stream("engine event receiver closed".into()))?;
            Ok(turn("malformed-after-start", vec![first, malformed]))
        }
    }

    #[tokio::test]
    async fn cancellation_cancels_all_dispatched_calls() {
        use crate::store::ClaimState;
        use crate::turn::JobOutput;

        let store = Arc::new(Store::memory().unwrap());
        let scheduler = Arc::new(JobScheduler::new(2).unwrap());
        let engine = Engine::<FakeAuth, PendingProvider, _>::with_transport(
            NeverComplete,
            store.clone(),
            scheduler.clone(),
            Arc::new(PendingProvider),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let run = tokio::spawn(async move {
            engine
                .run(
                    None,
                    vec![Item::user_text("go")],
                    cancel_rx,
                    empty_mailbox(),
                )
                .await
        });
        let first = CallId("cancel-one".into());
        let second = CallId("cancel-two".into());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !store.claims(&first).unwrap().is_empty()
                    && !store.claims(&second).unwrap().is_empty()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both durable claims registered");
        cancel_tx.send(true).unwrap();
        assert!(matches!(
            run.await.unwrap(),
            Err(EngineError::Cancelled { .. })
        ));
        assert_eq!(
            scheduler
                .output(&store.claims(&first).unwrap()[0].operation)
                .await
                .unwrap(),
            Some(JobOutput::Cancelled)
        );
        assert_eq!(
            scheduler
                .output(&store.claims(&second).unwrap()[0].operation)
                .await
                .unwrap(),
            Some(JobOutput::Cancelled)
        );
        assert_eq!(store.claims(&first).unwrap()[0].state, ClaimState::Settled);
        assert_eq!(store.claims(&second).unwrap()[0].state, ClaimState::Settled);
        for call in [&first, &second] {
            let claim = store.claims(call).unwrap().remove(0);
            let output = store.get_item(&claim.output.unwrap()).unwrap().unwrap();
            assert_eq!(output.0["type"], "function_call_output");
            assert_eq!(
                serde_json::from_str::<Value>(output.0["output"].as_str().unwrap()).unwrap(),
                json!({"error":"job cancelled"})
            );
        }
    }

    #[tokio::test]
    async fn transport_failure_cancels_started_job_and_interrupts_claim() {
        use crate::store::ClaimState;
        use crate::turn::JobOutput;

        let started = Arc::new(Notify::new());
        let store = Arc::new(Store::memory().unwrap());
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        let engine = Engine::<FakeAuth, SignaledPendingProvider, _>::with_transport(
            FailAfterStart {
                started: started.clone(),
            },
            store.clone(),
            scheduler.clone(),
            Arc::new(SignaledPendingProvider {
                started: started.clone(),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        assert!(matches!(
            engine
                .run(
                    None,
                    vec![Item::user_text("go")],
                    cancel_rx,
                    empty_mailbox(),
                )
                .await,
            Err(EngineError::Transport(TransportError::Stream(_)))
        ));
        let call = CallId("transport-fail".into());
        assert_eq!(
            scheduler
                .output(&store.claims(&call).unwrap()[0].operation)
                .await
                .unwrap(),
            Some(JobOutput::Cancelled)
        );
        assert_eq!(store.claims(&call).unwrap()[0].state, ClaimState::Settled);
    }

    #[tokio::test]
    async fn malformed_later_stream_item_cleans_up_earlier_job() {
        use crate::store::ClaimState;
        use crate::turn::JobOutput;

        let started = Arc::new(Notify::new());
        let store = Arc::new(Store::memory().unwrap());
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        let engine = Engine::<FakeAuth, SignaledPendingProvider, _>::with_transport(
            MalformedAfterStart {
                started: started.clone(),
            },
            store.clone(),
            scheduler.clone(),
            Arc::new(SignaledPendingProvider {
                started: started.clone(),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run(
                None,
                vec![Item::user_text("go")],
                cancel_rx,
                empty_mailbox(),
            ),
        )
        .await
        .expect("a malformed call must cancel the already-running job");
        assert!(
            matches!(result, Err(EngineError::InvalidFunctionCall)),
            "{result:?}"
        );
        assert!(
            store
                .claims(&CallId("malformed-later".into()))
                .unwrap()
                .is_empty()
        );
        let call = CallId("before-malformed".into());
        assert_eq!(
            scheduler
                .output(&store.claims(&call).unwrap()[0].operation)
                .await
                .unwrap(),
            Some(JobOutput::Cancelled)
        );
        assert_eq!(store.claims(&call).unwrap()[0].state, ClaimState::Settled);
        let request = store.claims(&call).unwrap()[0].request.clone();
        let recorded = store.replay_turns(&request).unwrap();
        assert_eq!(
            recorded.len(),
            1,
            "completed model turn survives dispatch failure"
        );
        assert_eq!(recorded[0].request, request);
        assert_eq!(recorded[0].model_response.items.len(), 2);
    }

    #[tokio::test]
    async fn missing_parent_is_not_treated_as_a_truncated_history() {
        let path = std::env::temp_dir().join(format!(
            "harness-engine-missing-{}.db",
            uuid::Uuid::new_v4()
        ));
        let parent = RequestId("missing-parent".into());
        let child = RequestId("history-child".into());
        {
            let store = Store::open(&path).unwrap();
            store
                .write_request(&parent, None, "root", &[], StoredUsage::default())
                .unwrap();
            store
                .write_request(&child, Some(&parent), "root", &[], StoredUsage::default())
                .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute("PRAGMA foreign_keys=OFF", []).unwrap();
            conn.execute("DELETE FROM requests WHERE id=?1", [&parent.0])
                .unwrap();
        }
        let store = Arc::new(Store::open(&path).unwrap());
        assert!(matches!(
            load_history(store, child).await,
            Err(EngineError::Store(StoreError::MissingRequest(id))) if id == "missing-parent"
        ));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn slow_job_does_not_block_model_continuation_and_wait_resumes_in_call_order() {
        let started = Arc::new(Notify::new());
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(Store::memory().unwrap());
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        let second_request = Arc::new(Notify::new());
        let engine = Engine::<FakeAuth, SlowProvider, _>::with_transport(
            AsyncContinuation {
                requests: requests.clone(),
                started: started.clone(),
                second_request: second_request.clone(),
            },
            store,
            scheduler,
            Arc::new(SlowProvider {
                started,
                release: tokio::sync::Mutex::new(Some(release_rx)),
                released: released.clone(),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let run = tokio::spawn(async move {
            engine
                .run(
                    None,
                    vec![Item::user_text("go")],
                    cancel_rx,
                    empty_mailbox(),
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), second_request.notified())
            .await
            .expect("model continued while slow tool remained pending");
        assert!(!released.load(std::sync::atomic::Ordering::SeqCst));
        release_tx.send(()).unwrap();
        let final_result = tokio::time::timeout(std::time::Duration::from_secs(3), run).await;
        assert_eq!(
            final_result.unwrap().unwrap().unwrap().turn.response_id,
            "async-final"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let resumed_history = &requests[2].input;
        assert_eq!(resumed_history[2].0["call_id"], "slow-call");
        assert_eq!(resumed_history[3].0["call_id"], "wait-call");
        assert_eq!(resumed_history[4].0["call_id"], "slow-call");
        assert_eq!(resumed_history[5].0["call_id"], "wait-call");
        let slow_output: Value =
            serde_json::from_str(resumed_history[4].0["output"].as_str().unwrap()).unwrap();
        assert_eq!(slow_output, json!({"slow_done":true}));
        let wait_output: Value =
            serde_json::from_str(resumed_history[5].0["output"].as_str().unwrap()).unwrap();
        assert_eq!(wait_output, json!({"resumed_by":{"job":"slow-call"}}));
    }

    #[tokio::test]
    async fn late_settlement_after_final_response_wakes_continuation() {
        let started = Arc::new(Notify::new());
        let response_finished = Arc::new(Notify::new());
        let second_request = Arc::new(Notify::new());
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, SlowProvider, _>::with_transport(
            LateFinal {
                requests: requests.clone(),
                started: started.clone(),
                response_finished: response_finished.clone(),
                second_request: second_request.clone(),
                ready: None,
            },
            store,
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(SlowProvider {
                started,
                release: tokio::sync::Mutex::new(Some(release_rx)),
                released: released.clone(),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let run = tokio::spawn(async move {
            engine
                .run(
                    None,
                    vec![Item::user_text("go")],
                    cancel_rx,
                    empty_mailbox(),
                )
                .await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            response_finished.notified(),
        )
        .await
        .expect("model produced provisional final");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                second_request.notified()
            )
            .await
            .is_err(),
            "engine must pause while job is pending"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), second_request.notified())
            .await
            .expect("late settlement triggered next model request");
        assert_eq!(
            run.await.unwrap().unwrap().turn.response_id,
            "late-continued"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].input[2].0["call_id"], "late-call");
        assert_eq!(requests[1].input[4].0["call_id"], "late-call");
    }

    async fn check_ready_settlement(response: usize, final_answer: bool) {
        let started = Arc::new(Notify::new());
        let (release, released) = tokio::sync::oneshot::channel();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(Store::memory().unwrap());
        let scheduler = Arc::new(JobScheduler::new(1).unwrap());
        let engine = Engine::<FakeAuth, SlowProvider, _>::with_transport(
            LateFinal {
                requests: requests.clone(),
                started: started.clone(),
                response_finished: Arc::new(Notify::new()),
                second_request: Arc::new(Notify::new()),
                ready: Some(ReadySettlement {
                    response,
                    final_answer,
                    scheduler: scheduler.clone(),
                    store: store.clone(),
                    release: Mutex::new(Some(release)),
                }),
            },
            store,
            scheduler,
            Arc::new(SlowProvider {
                started,
                release: tokio::sync::Mutex::new(Some(released)),
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel, cancellation) = watch::channel(false);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            engine.run(
                None,
                vec![Item(json!({"type":"message","role":"user","content":"go"}))],
                cancellation,
                empty_mailbox(),
            ),
        )
        .await
        .unwrap_or_else(|error| {
            panic!("response={response}, final_answer={final_answer}: timeout {error:?}")
        })
        .unwrap_or_else(|error| {
            panic!("response={response}, final_answer={final_answer}: {error:?}")
        });
        assert_eq!(result.turn.response_id, "late-continued");
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            response + 2,
            "exactly one successor observes the newly published result"
        );
        for (index, request) in requests.iter().enumerate() {
            let outputs = request
                .input
                .iter()
                .filter(|item| {
                    item.0["type"] == "function_call_output" && item.0["call_id"] == "late-call"
                })
                .count();
            assert_eq!(
                outputs,
                usize::from(index > response),
                "receipt observation at request {index}"
            );
        }
    }

    #[tokio::test]
    async fn ready_settlement_during_final_response_wakes_continuation() {
        check_ready_settlement(0, true).await;
        check_ready_settlement(1, true).await;
        check_ready_settlement(1, false).await;
    }

    #[tokio::test]
    async fn mixed_settlement_policies_preserve_foreign_followup() {
        for ready_blocker in [false, true] {
            let (store, source, snapshot, inherited) = inherited_claim_fixture().await;
            let scheduler = Arc::new(JobScheduler::new(2).unwrap());
            let operation = store.operation_for_request(&source, &inherited).unwrap();
            let (foreign_release, foreign_released) = tokio::sync::oneshot::channel();
            scheduler
                .register_engine_operation(
                    Arc::new(SlowProvider {
                        started: Arc::new(Notify::new()),
                        release: tokio::sync::Mutex::new(Some(foreign_released)),
                        released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    }),
                    operation.clone(),
                    AgentPath("/root".into()),
                    Some(source.clone()),
                    "slow".into(),
                    json!({}),
                    true,
                )
                .await
                .unwrap();
            scheduler
                .claim_exact(
                    &operation,
                    store.standalone_identity(AgentPath("/root".into())),
                )
                .await
                .unwrap();
            scheduler.release_operation(&operation, None).await.unwrap();
            let started = Arc::new(Notify::new());
            let finished = Arc::new(Notify::new());
            let (release, released) = tokio::sync::oneshot::channel();
            let mut external_release = Some(release);
            let requests = Arc::new(Mutex::new(Vec::new()));
            let engine = Engine::<FakeAuth, SlowProvider, _>::with_transport(
                LateFinal {
                    requests: requests.clone(),
                    started: started.clone(),
                    response_finished: finished.clone(),
                    second_request: Arc::new(Notify::new()),
                    ready: ready_blocker.then(|| ReadySettlement {
                        response: 0,
                        final_answer: true,
                        scheduler: scheduler.clone(),
                        store: store.clone(),
                        release: Mutex::new(external_release.take()),
                    }),
                },
                store.clone(),
                scheduler.clone(),
                Arc::new(SlowProvider {
                    started,
                    release: tokio::sync::Mutex::new(Some(released)),
                    released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                }),
                EngineConfig {
                    instructions: "child".into(),
                    tools: vec![],
                    model: "test".into(),
                    effort: Effort::Low,
                    session_id: "child".into(),
                    agent: AgentPath("/root/child".into()),
                },
            );
            let (_cancel, cancellation) = watch::channel(false);
            let run = tokio::spawn(async move {
                engine
                    .run(Some(snapshot), vec![], cancellation, empty_mailbox())
                    .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), finished.notified())
                .await
                .unwrap();
            if !ready_blocker {
                foreign_release.send(()).unwrap();
                let output = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    loop {
                        if let Some(output) =
                            scheduler.unpublished_output(&operation).await.unwrap()
                        {
                            break output;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                store
                    .write_job_output(&operation, ToolKind::Function, &output)
                    .unwrap();
                store
                    .append_operation_output(&operation, &source, &source)
                    .unwrap();
                scheduler.mark_output_committed(&operation).await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                assert_eq!(
                    requests.lock().unwrap().len(),
                    1,
                    "foreign readiness cannot resume implicit final waiting for its blocker"
                );
                external_release.take().unwrap().send(()).unwrap();
            }
            let completion = tokio::time::timeout(std::time::Duration::from_secs(2), run)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(completion.turn.response_id, "late-continued");
            assert_eq!(
                requests.lock().unwrap().len(),
                2,
                "one successor observes the blocker without waiting for preserved work"
            );
            assert!(
                requests.lock().unwrap()[1]
                    .input
                    .iter()
                    .any(|item| item.0["type"] == "function_call_output"
                        && item.0["call_id"] == "late-call")
            );
            if ready_blocker {
                scheduler.cancel(&operation).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn wait_agent_resumes_on_envelope_after_any_ready_job_outputs() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            WaitEnvelopeTransport {
                requests: requests.clone(),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (envelope_tx, envelope_rx) = tokio::sync::mpsc::unbounded_channel();
        let run = tokio::spawn(async move {
            engine
                .run(None, vec![Item::user_text("go")], cancel_rx, envelope_rx)
                .await
        });
        let wait_call = CallId("wait-envelope".into());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !store.claims(&wait_call).unwrap().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("wait call claim persisted");
        let envelope = Envelope {
            kind: crate::mailbox::EnvelopeType::Message,
            recipient: AgentPath("/root".into()),
            sender: AgentPath("/root/worker".into()),
            payload: "arrived".into(),
            class: crate::mailbox::DeliveryClass::AtBoundary,
            timestamp_ms: 1,
        };
        let stored_item = Item(json!({
            "type":"message",
            "role":"assistant",
            "content":"Message Type: MESSAGE\nTask name: /root\nSender: /root/worker\nPayload:\narrived"
        }));
        store
            .add_envelope(
                &envelope.sender.0,
                &envelope.recipient.0,
                "AtBoundary",
                &stored_item,
                None,
            )
            .unwrap();
        envelope_tx.send(envelope).unwrap();
        assert_eq!(run.await.unwrap().unwrap().turn.response_id, "resumed");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let next = &requests[1].input;
        assert_eq!(next[1], Item::configuration_update(Effort::Low));
        assert_eq!(next[2].0["call_id"], "wait-envelope");
        assert_eq!(next[3].0["type"], "function_call_output");
        assert_eq!(next[3].0["call_id"], "wait-envelope");
        let output: Value = serde_json::from_str(next[3].0["output"].as_str().unwrap()).unwrap();
        assert_eq!(output, json!({"resumed_by":{"agent":"/root/worker"}}));
        assert_eq!(next[4].0["type"], "message");
        assert_eq!(
            next[4].0["content"],
            "Message Type: MESSAGE\nTask name: /root\nSender: /root/worker\nPayload:\narrived"
        );
    }

    #[tokio::test]
    async fn durable_envelope_wake_appends_store_item_after_wait_output_once() {
        let path = std::env::temp_dir().join(format!(
            "harness-wait-replay-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let store = Arc::new(Store::open(&path).unwrap());
        let recipient = AgentPath("/root".into());
        let sender = AgentPath("/root/worker".into());
        let envelope = Envelope {
            kind: crate::mailbox::EnvelopeType::Message,
            recipient: recipient.clone(),
            sender: sender.clone(),
            payload: "persisted reply".into(),
            class: crate::mailbox::DeliveryClass::AtBoundary,
            timestamp_ms: 5,
        };
        let stored_item = Item(json!({
            "type":"message",
            "role":"assistant",
            "content":[{
                "type":"output_text",
                "text":"Message Type: MESSAGE\nTask name: /root\nSender: /root/worker\nPayload:\npersisted reply"
            }]
        }));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            WaitEnvelopeTransport {
                requests: requests.clone(),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "durable-session".into(),
                agent: recipient.clone(),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (envelope_tx, envelope_rx) = tokio::sync::mpsc::unbounded_channel();
        let run =
            tokio::spawn(async move { engine.run(None, vec![], cancel_rx, envelope_rx).await });
        let wait_call = CallId("wait-envelope".into());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !store.claims(&wait_call).unwrap().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("wait call is active before inbox arrival");
        store
            .add_envelope(&sender.0, &recipient.0, "AtBoundary", &stored_item, None)
            .unwrap();
        envelope_tx.send(envelope).unwrap();
        let completion = run.await.unwrap().unwrap();

        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let resumed = &recorded[1].input;
        assert_eq!(resumed.len(), 4);
        assert_eq!(resumed[0], Item::configuration_update(Effort::Low));
        assert_eq!(resumed[1].0["call_id"], "wait-envelope");
        assert_eq!(resumed[2].0["type"], "function_call_output");
        assert_eq!(resumed[2].0["call_id"], "wait-envelope");
        let status: Value = serde_json::from_str(resumed[2].0["output"].as_str().unwrap()).unwrap();
        assert_eq!(status, json!({"resumed_by":{"agent":"/root/worker"}}));
        assert_eq!(resumed[3], stored_item);
        assert_eq!(
            completion
                .transcript
                .iter()
                .filter(|item| **item == stored_item)
                .count(),
            1,
            "the wake hint must not be rendered/appended a second time"
        );
        assert!(store.unread(&recipient.0).unwrap().is_empty());
        let root = store.claims(&wait_call).unwrap()[0]
            .operation
            .request
            .clone();
        drop(recorded);
        drop(store);
        let reopened = Arc::new(Store::open(&path).unwrap());
        let replay = Arc::new(crate::replay::ReplayProvider::new(reopened.clone(), &root).unwrap());
        assert_eq!(replay.turns_remaining(), 2);
        let engine = Engine::<FakeAuth, crate::replay::ReplayProvider, _>::with_transport(
            replay.clone(),
            reopened.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            replay.clone(),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "durable-session".into(),
                agent: AgentPath("/offline-replay".into()),
            },
        );
        let (_cancel, cancellation) = watch::channel(false);
        let replayed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            engine.run(None, vec![], cancellation, empty_mailbox()),
        )
        .await
        .expect("retained wait must continue without a fresh envelope")
        .unwrap();
        assert_eq!(replay.turns_remaining(), 0);
        assert_eq!(replayed.transcript, completion.transcript);
        assert_eq!(
            replayed
                .transcript
                .iter()
                .filter(|item| **item == stored_item)
                .count(),
            1
        );
        assert_eq!(
            replayed
                .transcript
                .iter()
                .filter(|item| item.0["type"] == "function_call_output"
                    && item.0["call_id"] == "wait-envelope")
                .count(),
            1
        );
        drop(engine);
        drop(replay);
        drop(reopened);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn durable_mode_admits_inbox_arriving_before_next_model_request() {
        let store = Arc::new(Store::memory().unwrap());
        let recipient = AgentPath("/root/worker".into());
        let inbox_item = Item(json!({
            "type":"message","role":"assistant","content":[{
                "type":"output_text","text":"queued while model was running"
            }]
        }));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            QueueInboxBeforeContinuation {
                requests: requests.clone(),
                store: store.clone(),
                recipient: recipient.clone(),
                inbox_item: inbox_item.clone(),
            },
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "instruction".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "durable-session".into(),
                agent: recipient.clone(),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_envelope_tx, envelope_rx) = tokio::sync::mpsc::unbounded_channel();
        let completion = engine
            .run(None, vec![], cancel_rx, envelope_rx)
            .await
            .unwrap();

        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let next = &recorded[1].input;
        assert_eq!(next.last(), Some(&inbox_item));
        assert_eq!(next.iter().filter(|item| **item == inbox_item).count(), 1);
        assert_eq!(
            completion
                .transcript
                .iter()
                .filter(|item| **item == inbox_item)
                .count(),
            1
        );
        assert!(store.unread(&recipient.0).unwrap().is_empty());
    }

    #[derive(Debug, Deserialize, JsonSchema, PartialEq)]
    struct FinalReply {
        answer: String,
    }

    #[tokio::test]
    async fn typed_finalize_is_the_only_terminal_path_and_is_not_a_job() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let final_call = Item(json!({
            "type":"function_call", "call_id":"final-1", "name":"finalize",
            "arguments":"{\"result\":{\"answer\":\"ready\"}}"
        }));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new([
                turn("typed-tool", vec![Item(json!({
                    "type":"function_call","call_id":"before-final","name":"echo","arguments":"{}"
                }))]),
                turn("typed-final", vec![final_call.clone()]),
            ].into()),
        };
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "finalize".into(),
                tools: vec![json!({
                    "type":"function", "name":"finalize", "strict":false,
                    "parameters":{"type":"object","properties":{}}
                })],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "typed-session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (completion, reply) = engine
            .run_finalized::<FinalReply>(
                None,
                vec![Item::user_text("go")],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .unwrap();
        assert_eq!(
            reply,
            FinalReply {
                answer: "ready".into()
            }
        );
        assert_eq!(
            FinalizeParser::new()
                .parse_completed::<FinalReply>(&completion.turn.items[0])
                .unwrap(),
            FinalReply {
                answer: "ready".into()
            }
        );
        assert!(completion.transcript.contains(&final_call));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(std::ptr::eq(
            requests[0].tools.as_ptr(),
            requests[1].tools.as_ptr()
        ));
        assert_eq!(
            requests[0]
                .tools
                .iter()
                .filter(|t| t["name"] == "finalize")
                .count(),
            1
        );
        assert_eq!(
            requests[0]
                .tools
                .iter()
                .find(|t| t["name"] == "finalize")
                .unwrap()["strict"],
            true
        );
        assert!(
            store
                .claims_on(&completion.head_request)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dynamic_reply_schema_preserves_strict_result_without_job() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let final_call = Item(json!({
            "type":"function_call", "call_id":"final-dynamic", "name":"finalize",
            "arguments":{"result":{"answer":"ready"}}
        }));
        let replay = Replay {
            requests: requests.clone(),
            turns: Mutex::new([turn("dynamic-final", vec![final_call.clone()])].into()),
        };
        let store = Arc::new(Store::memory().unwrap());
        let engine = Engine::<FakeAuth, Echo, _>::with_transport(
            replay,
            store.clone(),
            Arc::new(JobScheduler::new(1).unwrap()),
            Arc::new(Echo),
            EngineConfig {
                instructions: "finalize".into(),
                tools: vec![],
                model: "test".into(),
                effort: Effort::Low,
                session_id: "dynamic-session".into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let completion = engine
            .run_with_reply_schema(
                None,
                vec![Item::user_text("go")],
                cancel_rx,
                empty_mailbox(),
                json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false}),
            )
            .await
            .unwrap();
        assert_eq!(
            FinalizeParser::new()
                .parse_completed::<serde_json::Value>(&completion.turn.items[0])
                .unwrap(),
            json!({"answer":"ready"})
        );
        assert!(completion.transcript.contains(&final_call));
        assert!(
            store
                .claims_on(&completion.head_request)
                .unwrap()
                .is_empty()
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]
                .tools
                .iter()
                .filter(|t| t["name"] == "finalize")
                .count(),
            1
        );
        assert_eq!(
            requests[0]
                .tools
                .iter()
                .find(|t| t["name"] == "finalize")
                .unwrap()["strict"],
            true
        );
    }

    #[tokio::test]
    async fn dynamic_reply_schema_rejects_multiple_and_malformed_finalize() {
        let valid = Item(json!({
            "type":"function_call", "call_id":"final-1", "name":"finalize",
            "arguments":{"result":{"answer":"ready"}}
        }));
        let second = Item(json!({
            "type":"function_call", "call_id":"final-2", "name":"finalize",
            "arguments":{"result":{"answer":"again"}}
        }));
        let malformed = Item(json!({
            "type":"function_call", "call_id":"final-1", "name":"finalize",
            "arguments":{"wrong":{"answer":"ready"}}
        }));
        let wrong_shape = Item(json!({
            "type":"function_call", "call_id":"final-1", "name":"finalize",
            "arguments":{"result":{"answer":7}}
        }));
        for (name, items) in [
            ("multiple", vec![valid.clone(), second]),
            ("missing-result", vec![malformed]),
            ("wrong-result-shape", vec![wrong_shape]),
        ] {
            let replay = Replay {
                requests: Arc::new(Mutex::new(Vec::new())),
                turns: Mutex::new([turn(name, items)].into()),
            };
            let engine = Engine::<FakeAuth, Echo, _>::with_transport(
                replay,
                Arc::new(Store::memory().unwrap()),
                Arc::new(JobScheduler::new(1).unwrap()),
                Arc::new(Echo),
                EngineConfig {
                    instructions: "finalize".into(),
                    tools: vec![],
                    model: "test".into(),
                    effort: Effort::Low,
                    session_id: format!("bad-{name}").into(),
                    agent: AgentPath("/root".into()),
                },
            );
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            let error = engine
                .run_with_reply_schema(
                    None,
                    vec![Item::user_text("go")],
                    cancel_rx,
                    empty_mailbox(),
                    json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false}),
                )
                .await
                .expect_err(name);
            match name {
                "multiple" => assert!(matches!(error, EngineError::InvalidFinalizeCount)),
                "missing-result" => assert!(matches!(
                    error,
                    EngineError::Finalize(FinalizeError::InvalidEnvelope)
                )),
                _ => assert!(matches!(
                    error,
                    EngineError::Finalize(FinalizeError::ResultSchemaMismatch(_))
                )),
            }
        }
    }

    /// Explicit subscription smoke: opt in locally, never in ordinary CI.
    #[tokio::test]
    #[ignore]
    async fn live_subscription_engine_final_answer() {
        use crate::transport::auth::ChatGptPlanAuth;
        let auth = ChatGptPlanAuth::new(ChatGptPlanAuth::default_path().expect("auth path"));
        let engine = Engine::new(
            auth,
            Arc::new(Store::memory().expect("store")),
            Arc::new(JobScheduler::new(2).expect("jobs")),
            Arc::new(Echo),
            EngineConfig {
                instructions: "Reply briefly and do not call tools.".into(),
                tools: Vec::new(),
                model: "gpt-6-sol".into(),
                effort: Effort::Low,
                session_id: format!("harness-engine-smoke-{}", uuid::Uuid::new_v4()).into(),
                agent: AgentPath("/root".into()),
            },
        );
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let turn = engine
            .run(
                None,
                vec![Item::user_text("Reply exactly ENGINE_OK")],
                cancel_rx,
                empty_mailbox(),
            )
            .await
            .expect("live engine turn");
        assert!(
            turn.turn
                .items
                .iter()
                .any(|item| item.0["phase"] == "final_answer")
        );
    }
}
