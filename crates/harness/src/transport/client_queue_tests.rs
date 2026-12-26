use super::*;
use crate::transport::ResponseEnd;
use std::{
    sync::Mutex,
    task::{Context, Wake, Waker},
};
use tracing::{
    Dispatch, Event, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};

#[derive(Clone, Default)]
struct QueueTrace(Arc<Mutex<Vec<Value>>>);

impl QueueTrace {
    fn events(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }
}

struct Fields(Value);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0[field.name()] = json!(format!("{value:?}"));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0[field.name()] = json!(value);
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0[field.name()] = json!(value);
    }
}

impl Subscriber for QueueTrace {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "harness::runtime_cost" && *metadata.level() == tracing::Level::INFO
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(json!({}));
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
}

#[derive(Default)]
struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn provider_permit_trace_tracks_contention_until_acquired_or_abandoned() {
    // A single scoped subscriber lets tracing cache whichever thread first
    // hits the callsite. Register the silent peer explicitly so both scoped
    // and ordinary test threads participate in that interest decision.
    let silent = Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let trace = QueueTrace::default();
    let _subscriber = tracing::subscriber::set_default(trace.clone());
    let mut contract = admission("/offline/selected-key").contract().clone();
    contract.limits = InferenceLimits::deepseek_default();
    let selected = NativeTransportAdmission::rehydrate(contract).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let client = ResponsesClient::new(CountingAuth {
        admission: selected.clone(),
        calls: calls.clone(),
    });
    let store = Store::memory().unwrap();
    let issue = |name: &str| {
        let id = RequestId(name.into());
        store.create_request(&id, None, "/root").unwrap();
        let mut prepared = prepare(&store, &id, request(), selected.clone());
        let receipt = prepared.take_transport_observation().unwrap();
        (Box::pin(client.create(prepared)), receipt)
    };
    let mut held = Vec::new();
    for _ in 0..selected.contract().limits.max_inflight {
        held.push(
            selected
                .acquire(|| panic!("expected a free permit"))
                .await
                .unwrap(),
        );
    }
    {
        let _silent = tracing::dispatcher::set_default(&silent);
        let (mut unobserved, _) = issue("unobserved");
        assert!(futures_util::poll!(&mut unobserved).is_pending());
    }
    let (mut cancelled, cancelled_receipt) = issue("cancelled");
    let (mut survivor, survivor_receipt) = issue("survivor");
    assert!(futures_util::poll!(&mut cancelled).is_pending());
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(survivor.as_mut().poll(&mut cx).is_pending());
    assert!(survivor.as_mut().poll(&mut cx).is_pending());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let event = |id: &str, state: &str| {
        json!({
            "request_id": id, "route": "DeepSeek", "max_inflight": 4,
            "provider_permit": state, "message": "provider admission"
        })
    };
    let mut expected = vec![event("cancelled", "waiting"), event("survivor", "waiting")];
    assert_eq!(trace.events(), expected);
    // The explicit polls establish contention. Hold the queue long enough to
    // distinguish measured milliseconds from a constant zero.
    tokio::time::sleep(Duration::from_millis(2)).await;
    drop(cancelled);
    let cancelled = cancelled_receipt.await.unwrap();
    assert_eq!(cancelled.end, ResponseEnd::Abandoned);
    assert_eq!(cancelled.dispatch_attempted, Some(false));
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    drop(held.pop().unwrap());
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    // CountingAuth stops the request immediately after admission, before any HTTP.
    assert!(matches!(
        survivor.await,
        Err(TransportError::Authentication)
    ));
    let observed = survivor_receipt.await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (immediate, _) = issue("immediate");
    assert!(matches!(
        immediate.await,
        Err(TransportError::Authentication)
    ));
    for (id, state, receipt) in [
        ("cancelled", "abandoned", cancelled),
        ("survivor", "acquired", observed),
    ] {
        let mut finish = event(id, state);
        let queue_ms = receipt.queue_ms.unwrap();
        assert!(queue_ms > 0);
        assert!(queue_ms <= receipt.total_ms.unwrap());
        finish["queue_ms"] = json!(queue_ms);
        expected.push(finish);
    }
    assert_eq!(trace.events(), expected);
}
