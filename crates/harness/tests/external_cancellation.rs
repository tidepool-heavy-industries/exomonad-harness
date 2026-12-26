use async_trait::async_trait;
use harness::{
    item::ToolInput,
    model::{AgentPath, CallId, ConversationIdentity, OperationId, RequestId},
    provider::{
        CallContext, CancellationAcknowledgment, CancellationCause, CancellationOwner,
        CancellationWait, ContextDisposition, JobHandle, OutputFormat, Provider,
        ProviderCompletion, ProviderError, ToolFailure,
    },
    turn::{JobOutput, JobScheduler},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{Mutex, Notify, oneshot, watch};

// The execution owns its retained outcome independently of cancellation observers.
struct Supervised {
    execution: Arc<External>,
    terminal: watch::Receiver<Option<CancellationAcknowledgment>>,
    observed: Mutex<Vec<OperationId>>,
    entered: Notify,
}

#[async_trait]
impl CancellationOwner for Supervised {
    fn cancellation_wait(&self) -> CancellationWait {
        CancellationWait::OwnerSettlement
    }

    async fn cancel(
        &self,
        operation: &OperationId,
        _: &JobHandle,
        _: CancellationCause,
    ) -> CancellationAcknowledgment {
        self.observed.lock().await.push(operation.clone());
        self.entered.notify_one();
        let mut terminal = self.terminal.clone();
        loop {
            if let Some(outcome) = terminal.borrow_and_update().clone() {
                return outcome;
            }
            if terminal.changed().await.is_err() {
                return CancellationAcknowledgment::Unconfirmed("execution owner lost".into());
            }
        }
    }
}

struct SupervisedProvider(Arc<Supervised>);

#[async_trait]
impl Provider for SupervisedProvider {
    fn cancellation_owner(&self) -> Option<Arc<dyn CancellationOwner>> {
        Some(self.0.clone())
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, ProviderError> {
        ExternalProvider(self.0.execution.clone())
            .call(tool, args)
            .await
    }

    fn tools(&self) -> Vec<Value> {
        vec![]
    }
}

async fn supervised_job() -> (
    Arc<JobScheduler>,
    Arc<Supervised>,
    watch::Sender<Option<CancellationAcknowledgment>>,
    CallId,
) {
    let jobs = Arc::new(JobScheduler::new(1).unwrap());
    let (terminal_tx, terminal) = watch::channel(None);
    let owner = Arc::new(Supervised {
        execution: external(),
        terminal,
        observed: Mutex::new(vec![]),
        entered: Notify::new(),
    });
    let call = CallId("supervised".into());
    jobs.start(
        Arc::new(SupervisedProvider(owner.clone())),
        call.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    owner.execution.started.notified().await;
    (jobs, owner, terminal_tx, call)
}

fn cancel_job(
    jobs: Arc<JobScheduler>,
    call: CallId,
) -> tokio::task::JoinHandle<Result<Option<harness::turn::JobSettlement>, harness::turn::JobError>>
{
    tokio::spawn(async move { jobs.cancel(&call).await })
}

#[tokio::test]
async fn provider_default_cancellation_remains_bounded_without_discarding_waiter() {
    let jobs = Arc::new(JobScheduler::new(1).unwrap());
    let owner = external();
    let (_ack_tx, ack_rx) = oneshot::channel();
    *owner.cancel_barrier.lock().await = Some(ack_rx);
    let call = CallId("unresponsive-provider".into());
    jobs.start(
        Arc::new(ExternalProvider(owner.clone())),
        call.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    owner.started.notified().await;
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(2), jobs.cancel(&call))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        cancelled.output,
        JobOutput::CancellationUnconfirmed("owner acknowledgment timed out".into())
    );
    assert!(!owner.dropped.load(Ordering::SeqCst));
    owner.release.notify_one();
    let mut events = jobs.settlements();
    events.recv().await.unwrap();
    assert_eq!(
        jobs.provider_completion(&call).await.unwrap(),
        Some(Ok(json!("completed")))
    );
}

#[tokio::test]
async fn supervised_cancellation_joins_delayed_receipt_and_serializes_observers() {
    let (jobs, owner, terminal, call) = supervised_job().await;
    let first = cancel_job(jobs.clone(), call.clone());
    owner.entered.notified().await;
    let second = cancel_job(jobs.clone(), call.clone());
    // Cross the provider safeguard while the exact owner remains independently pending.
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert_eq!(jobs.output(&call).await.unwrap(), None);
    assert!(!first.is_finished());
    assert!(!second.is_finished());
    assert!(!owner.execution.dropped.load(Ordering::SeqCst));
    assert_eq!(owner.observed.lock().await.len(), 1);
    let receipt = Ok(json!({"performed": "prefix"}));
    terminal.send_replace(Some(CancellationAcknowledgment::StoppedWithReceipt(
        receipt.clone(),
    )));
    let settlement = first.await.unwrap().unwrap().unwrap();
    assert_eq!(settlement.output, JobOutput::CancelledWithReceipt(receipt));
    assert_eq!(
        owner.observed.lock().await.as_slice(),
        &[settlement.operation]
    );
    assert!(second.await.unwrap().unwrap().is_none());
    assert!(owner.execution.dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn supervised_cancellation_observer_loss_preserves_exact_owner_and_waiter() {
    // Both acknowledgment schedules must survive losing the first cancellation observer.
    for acknowledge_before_rejoin in [false, true] {
        let (jobs, owner, terminal, call) = supervised_job().await;
        let observer = cancel_job(jobs.clone(), call.clone());
        owner.entered.notified().await;
        observer.abort();
        assert!(observer.await.unwrap_err().is_cancelled());
        assert!(!owner.execution.dropped.load(Ordering::SeqCst));
        assert_eq!(jobs.output(&call).await.unwrap(), None);
        if acknowledge_before_rejoin {
            terminal.send_replace(Some(CancellationAcknowledgment::Stopped));
        }
        let rejoined = cancel_job(jobs.clone(), call.clone());
        owner.entered.notified().await;
        if !acknowledge_before_rejoin {
            terminal.send_replace(Some(CancellationAcknowledgment::Stopped));
        }
        let settlement = rejoined.await.unwrap().unwrap().unwrap();
        assert_eq!(settlement.output, JobOutput::Cancelled);
        assert_eq!(
            owner.observed.lock().await.as_slice(),
            &[settlement.operation.clone(), settlement.operation]
        );
        assert!(owner.execution.dropped.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn supervised_owner_loss_is_unconfirmed_and_preserves_result_observation() {
    let (jobs, owner, terminal, call) = supervised_job().await;
    let cancel = cancel_job(jobs.clone(), call.clone());
    owner.entered.notified().await;
    drop(terminal);
    let emitted = cancel.await.unwrap().unwrap().unwrap().output;
    assert_eq!(
        emitted,
        JobOutput::CancellationUnconfirmed("execution owner lost".into())
    );
    assert!(!owner.execution.dropped.load(Ordering::SeqCst));
    owner.execution.release.notify_one();
    let mut events = jobs.settlements();
    events.recv().await.unwrap();
    assert_eq!(
        jobs.provider_completion(&call).await.unwrap(),
        Some(Ok(json!("completed")))
    );
    assert_eq!(jobs.output(&call).await.unwrap(), Some(emitted));
}

#[tokio::test]
async fn supervised_retry_joins_delayed_ack_without_rewriting_emitted_output() {
    let (jobs, owner, terminal, call) = supervised_job().await;
    terminal.send_replace(Some(CancellationAcknowledgment::Unconfirmed(
        "cleanup not yet confirmed".into(),
    )));
    let emitted = jobs.cancel(&call).await.unwrap().unwrap().output;
    terminal.send_replace(None);
    // Consume admission of the first observer before installing the retry barrier.
    owner.entered.notified().await;
    let retry_jobs = jobs.clone();
    let retry_call = call.clone();
    let retry = tokio::spawn(async move { retry_jobs.retry_cancellation(&retry_call).await });
    owner.entered.notified().await;
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert!(!retry.is_finished());
    assert!(!owner.execution.dropped.load(Ordering::SeqCst));
    terminal.send_replace(Some(CancellationAcknowledgment::Stopped));
    assert_eq!(
        retry.await.unwrap().unwrap(),
        Some(CancellationAcknowledgment::Stopped)
    );
    assert!(owner.execution.dropped.load(Ordering::SeqCst));
    assert_eq!(jobs.output(&call).await.unwrap(), Some(emitted));
}

#[tokio::test]
async fn supervised_completion_during_cancellation_wins_for_both_ack_schedules() {
    for acknowledgment in [
        CancellationAcknowledgment::Stopped,
        CancellationAcknowledgment::Completed(Ok(json!("completed"))),
    ] {
        let (jobs, owner, terminal, call) = supervised_job().await;
        let mut events = jobs.settlements();
        let cancel = cancel_job(jobs.clone(), call.clone());
        owner.entered.notified().await;
        owner.execution.release.notify_one();
        events.recv().await.unwrap();
        terminal.send_replace(Some(acknowledgment));
        assert!(cancel.await.unwrap().unwrap().is_none());
        assert_eq!(
            jobs.output(&call).await.unwrap(),
            Some(JobOutput::Completed(Ok(json!("completed"))))
        );
    }
}

struct External {
    started: Notify,
    release: Notify,
    dropped: Arc<AtomicBool>,
    stopped: AtomicBool,
    fail_waiter: AtomicBool,
    cancel_calls: std::sync::atomic::AtomicUsize,
    cancel_entered: Notify,
    cancel_barrier: Mutex<Option<oneshot::Receiver<()>>>,
}
struct DropMark(Arc<AtomicBool>);
impl Drop for DropMark {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
#[async_trait]
impl CancellationOwner for External {
    async fn cancel(
        &self,
        _: &OperationId,
        _: &JobHandle,
        _: CancellationCause,
    ) -> CancellationAcknowledgment {
        self.cancel_calls.fetch_add(1, Ordering::SeqCst);
        self.cancel_entered.notify_one();
        let barrier = self.cancel_barrier.lock().await.take();
        if let Some(barrier) = barrier {
            let _ = barrier.await;
        }
        if self.stopped.load(Ordering::SeqCst) {
            CancellationAcknowledgment::Stopped
        } else {
            CancellationAcknowledgment::Unconfirmed("external operation still running".into())
        }
    }
}
struct ExternalProvider(Arc<External>);
#[async_trait]
impl Provider for ExternalProvider {
    fn cancellation_owner(&self) -> Option<Arc<dyn CancellationOwner>> {
        Some(self.0.clone())
    }
    async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
        let _drop = DropMark(self.0.dropped.clone());
        self.0.started.notify_one();
        self.0.release.notified().await;
        if self.0.fail_waiter.load(Ordering::SeqCst) {
            Err(ProviderError::Tool("result waiter disconnected".into()))
        } else {
            Ok(json!("completed"))
        }
    }
    fn tools(&self) -> Vec<Value> {
        vec![]
    }
}
fn external() -> Arc<External> {
    Arc::new(External {
        started: Notify::new(),
        release: Notify::new(),
        dropped: Arc::new(AtomicBool::new(false)),
        stopped: AtomicBool::new(false),
        fail_waiter: AtomicBool::new(false),
        cancel_calls: std::sync::atomic::AtomicUsize::new(0),
        cancel_entered: Notify::new(),
        cancel_barrier: Mutex::new(None),
    })
}

struct StoppedWithReceipt {
    started: Notify,
    dropped: Arc<AtomicBool>,
    receipt: Result<Value, ToolFailure>,
}

#[async_trait]
impl CancellationOwner for StoppedWithReceipt {
    async fn cancel(
        &self,
        _: &OperationId,
        _: &JobHandle,
        _: CancellationCause,
    ) -> CancellationAcknowledgment {
        CancellationAcknowledgment::StoppedWithReceipt(self.receipt.clone())
    }
}

struct ReceiptProvider(Arc<StoppedWithReceipt>);

#[async_trait]
impl Provider for ReceiptProvider {
    fn cancellation_owner(&self) -> Option<Arc<dyn CancellationOwner>> {
        Some(self.0.clone())
    }

    async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
        let _drop = DropMark(self.0.dropped.clone());
        self.0.started.notify_one();
        std::future::pending().await
    }

    fn tools(&self) -> Vec<Value> {
        vec![]
    }
}

#[tokio::test]
async fn stopped_owner_receipt_survives_waiter_abort_without_becoming_completion() {
    for receipt in [
        Ok(json!({"items":[{"status":"committed","output":"performed prefix"}],"nextIndex":1})),
        Err(ToolFailure::with_metadata(
            "cancelled after performed prefix",
            json!({"class":"interrupted","phase":"run"}),
        )),
    ] {
        let jobs = JobScheduler::new(1).unwrap();
        let owner = Arc::new(StoppedWithReceipt {
            started: Notify::new(),
            dropped: Arc::new(AtomicBool::new(false)),
            receipt: receipt.clone(),
        });
        let call = CallId("cancelled-with-prefix".into());
        jobs.start(
            Arc::new(ReceiptProvider(owner.clone())),
            call.clone(),
            "run".into(),
            json!({}),
        )
        .await
        .unwrap();
        owner.started.notified().await;
        let settlement = jobs.cancel(&call).await.unwrap().unwrap();
        let expected = JobOutput::CancelledWithReceipt(receipt.clone());
        assert_eq!(settlement.call_id, call);
        assert_eq!(settlement.output, expected);
        assert_eq!(jobs.wait(&call).await.unwrap(), expected);
        assert_eq!(jobs.provider_completion(&call).await.unwrap(), None);
        assert!(owner.dropped.load(Ordering::SeqCst));
        assert_eq!(jobs.cancel(&call).await.unwrap(), None);
        assert_eq!(
            jobs.retry_cancellation(&call).await.unwrap(),
            Some(CancellationAcknowledgment::StoppedWithReceipt(receipt))
        );
    }
}

struct ReplyBeforeCancelAcknowledgment {
    started: Notify,
    release_reply: Notify,
    cancel_entered: Notify,
    release_ack: Notify,
    receipt: Result<Value, ToolFailure>,
}

#[async_trait]
impl CancellationOwner for ReplyBeforeCancelAcknowledgment {
    async fn cancel(
        &self,
        _: &OperationId,
        _: &JobHandle,
        _: CancellationCause,
    ) -> CancellationAcknowledgment {
        self.cancel_entered.notify_one();
        self.release_ack.notified().await;
        CancellationAcknowledgment::StoppedWithReceipt(self.receipt.clone())
    }
}

struct TypedCancelledProvider(Arc<ReplyBeforeCancelAcknowledgment>);

#[async_trait]
impl Provider for TypedCancelledProvider {
    async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
        unreachable!("scheduler must use typed complete_call")
    }

    fn cancellation_owner(&self) -> Option<Arc<dyn CancellationOwner>> {
        Some(self.0.clone())
    }

    async fn complete_call(&self, _: &str, _: ToolInput, _: CallContext) -> ProviderCompletion {
        self.0.started.notify_one();
        self.0.release_reply.notified().await;
        ProviderCompletion {
            activation_terminal: None,
            output_format: OutputFormat::LegacyOpaque,
            output: JobOutput::CancelledWithReceipt(self.0.receipt.clone()),
            // Even a misreported success flag cannot make a cancellation eligible.
            full_success: true,
            context: ContextDisposition::Unedited,
        }
    }

    fn tools(&self) -> Vec<Value> {
        vec![]
    }
}

#[tokio::test]
async fn typed_cancelled_reply_precedes_owner_ack_without_becoming_completion() {
    for queued in [false, true] {
        for receipt in [
            Ok(json!({"items":[{"status":"committed","output":"performed prefix"}],"nextIndex":1})),
            Err(ToolFailure::with_metadata(
                "partial result",
                json!({"phase":"run"}),
            )),
        ] {
            let jobs = Arc::new(JobScheduler::new(1).unwrap());
            let owner = Arc::new(ReplyBeforeCancelAcknowledgment {
                started: Notify::new(),
                release_reply: Notify::new(),
                cancel_entered: Notify::new(),
                release_ack: Notify::new(),
                receipt: receipt.clone(),
            });
            let agent = AgentPath("/root".into());
            let operation = OperationId {
                origin: ConversationIdentity::Standalone {
                    store: "typed-cancellation-test".into(),
                    actor: agent.clone(),
                },
                request: RequestId("issuing-response".into()),
                call: CallId("reply-before-ack".into()),
            };
            let provider = Arc::new(TypedCancelledProvider(owner.clone()));
            if queued {
                jobs.queue_operation(
                    provider,
                    operation.clone(),
                    agent,
                    Some(operation.request.clone()),
                    "run".into(),
                    json!({}),
                )
                .await
                .unwrap();
                jobs.release_operation(&operation, None).await.unwrap();
            } else {
                jobs.start_operation(
                    provider,
                    operation.clone(),
                    agent,
                    Some(operation.request.clone()),
                    "run".into(),
                    json!({}),
                )
                .await
                .unwrap();
            }
            owner.started.notified().await;
            let mut settlements = jobs.operation_settlements();
            let cancel_jobs = jobs.clone();
            let cancel_operation = operation.clone();
            let cancel = tokio::spawn(async move { cancel_jobs.cancel(&cancel_operation).await });
            owner.cancel_entered.notified().await;
            owner.release_reply.notify_one();
            assert_eq!(settlements.recv().await.unwrap(), operation);
            let expected = JobOutput::CancelledWithReceipt(receipt.clone());
            assert_eq!(jobs.wait(&operation).await.unwrap(), expected);
            assert_eq!(jobs.provider_completion(&operation).await.unwrap(), None);
            let completion = jobs
                .invocation_completion(&operation)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(completion.output, expected);
            assert!(!completion.full_success);
            if queued {
                assert_eq!(jobs.output(&operation).await.unwrap(), None);
                jobs.mark_output_committed(&operation).await.unwrap();
            }
            assert_eq!(
                jobs.output(&operation).await.unwrap(),
                Some(expected.clone())
            );
            owner.release_ack.notify_one();
            assert_eq!(cancel.await.unwrap().unwrap(), None);
            assert_eq!(jobs.output(&operation).await.unwrap(), Some(expected));
            assert_eq!(
                jobs.cancellation_acknowledgment(&operation).await.unwrap(),
                Some(CancellationAcknowledgment::StoppedWithReceipt(receipt)),
            );
        }
    }
}

struct CompletedDuringCancel {
    started: Notify,
    release_waiter: Notify,
}

#[async_trait]
impl CancellationOwner for CompletedDuringCancel {
    async fn cancel(
        &self,
        _: &OperationId,
        _: &JobHandle,
        _: CancellationCause,
    ) -> CancellationAcknowledgment {
        CancellationAcknowledgment::Completed(Ok(json!({"terminal": "success"})))
    }
}

struct CompletedProvider(Arc<CompletedDuringCancel>);

#[async_trait]
impl Provider for CompletedProvider {
    fn cancellation_owner(&self) -> Option<Arc<dyn CancellationOwner>> {
        Some(self.0.clone())
    }

    async fn call(&self, _: &str, _: Value) -> Result<Value, ProviderError> {
        self.0.started.notify_one();
        self.0.release_waiter.notified().await;
        Ok(json!({"waiter": "late"}))
    }

    fn tools(&self) -> Vec<Value> {
        vec![]
    }
}

#[tokio::test]
async fn owner_completed_reply_wins_before_provider_waiter_resumes() {
    let jobs = JobScheduler::new(1).unwrap();
    let owner = Arc::new(CompletedDuringCancel {
        started: Notify::new(),
        release_waiter: Notify::new(),
    });
    let call = CallId("completed-at-owner".into());
    jobs.start(
        Arc::new(CompletedProvider(owner.clone())),
        call.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    owner.started.notified().await;
    let settlement = jobs.cancel(&call).await.unwrap().unwrap();
    let completed = JobOutput::Completed(Ok(json!({"terminal": "success"})));
    assert_eq!(settlement.output, completed);
    assert_eq!(jobs.output(&call).await.unwrap(), Some(completed.clone()));
    owner.release_waiter.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if jobs.provider_completion(&call).await.unwrap().is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(jobs.output(&call).await.unwrap(), Some(completed));
}

#[tokio::test]
async fn uncertain_external_cancellation_retains_waiter_until_owner_acknowledges() {
    let jobs = JobScheduler::new(1).unwrap();
    let owner = external();
    let call = CallId("external".into());
    jobs.start(
        Arc::new(ExternalProvider(owner.clone())),
        call.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    owner.started.notified().await;
    assert_eq!(jobs.retry_cancellation(&call).await.unwrap(), None);
    assert_eq!(jobs.cancellation_acknowledgment(&call).await.unwrap(), None);
    assert!(!owner.dropped.load(Ordering::SeqCst));
    let settlement = jobs.cancel(&call).await.unwrap().unwrap();
    assert!(matches!(
        jobs.cancellation_acknowledgment(&call).await.unwrap(),
        Some(CancellationAcknowledgment::Unconfirmed(_))
    ));
    assert!(matches!(
        settlement.output,
        JobOutput::CancellationUnconfirmed(_)
    ));
    assert!(
        !owner.dropped.load(Ordering::SeqCst),
        "uncertainty cannot destroy the only waiter"
    );
    owner.stopped.store(true, Ordering::SeqCst);
    assert_eq!(
        jobs.retry_cancellation(&call).await.unwrap(),
        Some(CancellationAcknowledgment::Stopped)
    );
    assert!(owner.dropped.load(Ordering::SeqCst));
    assert_eq!(
        jobs.output(&call).await.unwrap(),
        Some(settlement.output),
        "reconciliation does not rewrite an already emitted outcome"
    );
}

#[tokio::test]
async fn completed_external_work_wins_over_later_cancel() {
    let jobs = JobScheduler::new(1).unwrap();
    let owner = external();
    let call = CallId("completed".into());
    jobs.start(
        Arc::new(ExternalProvider(owner.clone())),
        call.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    owner.started.notified().await;
    owner.release.notify_one();
    assert!(matches!(
        jobs.wait(&call).await.unwrap(),
        JobOutput::Completed(Ok(_))
    ));
    assert!(jobs.cancel(&call).await.unwrap().is_none());
}

#[tokio::test]
async fn late_completion_is_retained_separately_and_stops_cancellation_retries() {
    let jobs = JobScheduler::new(1).unwrap();
    let owner = external();
    let call = CallId("late-completion".into());
    jobs.start(
        Arc::new(ExternalProvider(owner.clone())),
        call.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    owner.started.notified().await;
    let mut settlements = jobs.settlements();

    let cancellation = jobs.cancel(&call).await.unwrap().unwrap();
    assert!(matches!(
        cancellation.output,
        JobOutput::CancellationUnconfirmed(_)
    ));
    assert_eq!(settlements.recv().await.unwrap(), call);

    owner.release.notify_one();
    assert_eq!(settlements.recv().await.unwrap(), call);
    assert_eq!(
        jobs.provider_completion(&call).await.unwrap(),
        Some(Ok(json!("completed")))
    );
    assert_eq!(
        jobs.output(&call).await.unwrap(),
        Some(cancellation.output.clone()),
        "late completion is evidence, not a rewrite of the emitted result"
    );

    let cancel_calls = owner.cancel_calls.load(Ordering::SeqCst);
    assert!(matches!(
        jobs.retry_cancellation(&call).await.unwrap(),
        Some(CancellationAcknowledgment::Unconfirmed(_))
    ));
    assert_eq!(
        owner.cancel_calls.load(Ordering::SeqCst),
        cancel_calls,
        "known provider completion makes another owner cancellation stale"
    );
}

#[tokio::test]
async fn completion_wins_while_owner_acknowledgment_is_pending() {
    let jobs = Arc::new(JobScheduler::new(1).unwrap());
    let owner = external();
    let (ack_tx, ack_rx) = oneshot::channel();
    *owner.cancel_barrier.lock().await = Some(ack_rx);
    owner.stopped.store(true, Ordering::SeqCst);
    let call = CallId("completion-during-cancel".into());
    jobs.start(
        Arc::new(ExternalProvider(owner.clone())),
        call.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    owner.started.notified().await;
    let mut settlements = jobs.settlements();

    let cancel_jobs = jobs.clone();
    let cancel_call = call.clone();
    let cancel = tokio::spawn(async move { cancel_jobs.cancel(&cancel_call).await });
    owner.cancel_entered.notified().await;
    owner.release.notify_one();
    assert_eq!(settlements.recv().await.unwrap(), call);
    ack_tx.send(()).unwrap();

    assert!(cancel.await.unwrap().unwrap().is_none());
    assert_eq!(
        jobs.output(&call).await.unwrap(),
        Some(JobOutput::Completed(Ok(json!("completed"))))
    );
    assert_eq!(
        jobs.provider_completion(&call).await.unwrap(),
        Some(Ok(json!("completed")))
    );
}

#[tokio::test]
async fn queued_external_call_is_cancelled_before_admission() {
    let jobs = JobScheduler::new(1).unwrap();
    let first = external();
    jobs.start(
        Arc::new(ExternalProvider(first.clone())),
        CallId("first".into()),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    first.started.notified().await;
    let second = external();
    let queued = CallId("queued".into());
    jobs.start(
        Arc::new(ExternalProvider(second.clone())),
        queued.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(
        jobs.cancel(&queued).await.unwrap().unwrap().output,
        JobOutput::Cancelled
    );
    assert!(
        !second.dropped.load(Ordering::SeqCst),
        "provider was never entered"
    );
    first.release.notify_one();
    jobs.wait(&CallId("first".into())).await.unwrap();
}

#[tokio::test]
async fn failed_result_waiter_does_not_remove_external_cleanup_authority() {
    let jobs = JobScheduler::new(1).unwrap();
    let owner = external();
    owner.fail_waiter.store(true, Ordering::SeqCst);
    let call = CallId("lost-waiter".into());
    jobs.start(
        Arc::new(ExternalProvider(owner.clone())),
        call.clone(),
        "run".into(),
        json!({}),
    )
    .await
    .unwrap();
    owner.started.notified().await;
    let result = jobs.cancel(&call).await.unwrap().unwrap();
    assert!(matches!(
        result.output,
        JobOutput::CancellationUnconfirmed(_)
    ));
    let mut events = jobs.settlements();
    owner.release.notify_one();
    assert_eq!(events.recv().await.unwrap(), call);
    assert!(matches!(
        jobs.provider_completion(&call).await.unwrap(),
        Some(Err(_))
    ));
    owner.stopped.store(true, Ordering::SeqCst);
    assert_eq!(
        jobs.retry_cancellation(&call).await.unwrap(),
        Some(CancellationAcknowledgment::Stopped)
    );
    assert_eq!(jobs.output(&call).await.unwrap(), Some(result.output));
}
