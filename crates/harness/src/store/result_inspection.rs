//! Canonical tool results and their separately certified model presentation.

use super::*;
use crate::{embedding::HostIdentity, provider::ModelVisibleItemCandidate};

pub(super) fn output_kind(item: &Item) -> Result<crate::item::ToolKind> {
    match item.0["type"].as_str() {
        Some("function_call_output") => Ok(crate::item::ToolKind::Function),
        Some("custom_tool_call_output") => Ok(crate::item::ToolKind::Custom),
        _ => Err(StoreError::OperationOriginMismatch),
    }
}

impl Store {
    /// Observe retained settlement and delivery under one current binding. This
    /// reads existing evidence and never settles claims or publishes output.
    pub fn observe_embedded_operation(
        &self,
        host: &HostIdentity,
        operation: &OperationId,
    ) -> Result<crate::operation_observation::OperationObservation> {
        use crate::operation_observation::*;
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
            let (history_head, membership) = operation_membership(tx, host, operation)?;
            let settlement = match terminal::exact_terminal(tx, operation)? {
                None => OperationSettlement::Pending,
                Some((_, terminal, _)) => {
                    use super::TerminalOutcome as T;
                    let outcome = match terminal {
                        T::NotStarted => OperationOutcome::NotStarted,
                        T::Success => OperationOutcome::Success,
                        T::Failure(_) => OperationOutcome::Failure,
                        T::Cancelled => OperationOutcome::Cancelled,
                        T::CancelledWithReceipt(_) | T::CancelledWithValueReceipt => {
                            OperationOutcome::CancelledWithReceipt
                        }
                        T::Interrupted => OperationOutcome::Interrupted,
                        T::CancellationUnconfirmed(_) => OperationOutcome::CancellationUnconfirmed,
                    };
                    OperationSettlement::Retained { outcome }
                }
            };
            let delivery = if membership
                .iter()
                .any(|item| item.output_operation.as_ref() == Some(operation))
            {
                OperationDelivery::InHistory
            } else {
                OperationDelivery::NotInCurrentHistory
            };
            Ok(OperationObservation {
                operation: operation.clone(),
                observer: host.clone(),
                execution: OperationExecution::Unknown,
                native_execution: NativeOperationExecution::Unknown,
                finalization: OperationFinalization::Unknown,
                settlement,
                delivery,
                history_head,
                provenance: OperationObservationProvenance {
                    store: true,
                    scheduler: false,
                    native: false,
                },
            })
        })
    }

    /// Publish an alternate model body for one already durable exact operation.
    /// The canonical output remains the operation's immutable settlement.
    pub fn publish_model_output_projection(
        &self,
        operation: &OperationId,
        replacement: serde_json::Value,
    ) -> Result<ModelVisibleItemCandidate> {
        self.publish_projection(operation, replacement, None)
    }

    /// Select verbatim provider text by JSON Pointer in the host's projected
    /// receipt. Reflection keeps that receipt and inspection keeps settlement.
    pub fn publish_model_output_text(
        &self,
        operation: &OperationId,
        replacement: serde_json::Value,
        pointer: &str,
    ) -> Result<ModelVisibleItemCandidate> {
        self.publish_projection(operation, replacement, Some(pointer))
    }

    fn publish_projection(
        &self,
        operation: &OperationId,
        replacement: serde_json::Value,
        pointer: Option<&str>,
    ) -> Result<ModelVisibleItemCandidate> {
        let original = self
            .replay_output_operation(operation)?
            .ok_or(StoreError::OperationOriginMismatch)?;
        let (candidate, selection) =
            project_output(operation, &original, replacement.clone(), pointer)?;
        let result = serde_json::to_string(&serde_json::json!({
            "operation": operation, "output": original,
        }))?;
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
            if let Some(existing) = retained_candidates(tx, operation, &original)?.into_iter().next() {
                if existing.checked_item()? == &candidate && existing.selection == selection {
                    return Ok(existing.candidate);
                }
                return Err(StoreError::OperationOriginMismatch);
            }
            tx.execute(
                "INSERT INTO events(request_id,kind,payload,created_at) VALUES (?1,'model_tool_result',?2,?3)",
                params![operation.request.0, result, utc_millis()],
            )?;
            let result_event = tx.last_insert_rowid();
            let annotation = crate::invocation::HookAnnotation::Pruned {
                replacement, annotation: String::new(),
            };
            let mut payload = serde_json::json!({"ordinal": result_event, "annotation": annotation});
            if let Some(pointer) = pointer {
                payload["text_pointer"] = pointer.into();
            }
            tx.execute(
                "INSERT INTO events(request_id,kind,payload,created_at) VALUES (?1,'model_tool_annotation',?2,?3)",
                params![operation.request.0, serde_json::to_string(&payload)?, utc_millis()],
            )?;
            Ok(ModelVisibleItemCandidate {
                item: candidate, result_event, annotation_event: tx.last_insert_rowid(),
            })
        })
    }

    /// Read canonical output only through the caller's current exact binding.
    /// Membership follows retained original calls through certified binding
    /// transfers; a matching path or reused call ID alone never authorizes it.
    pub fn inspect_embedded_result(
        &self,
        host: &HostIdentity,
        operation: &OperationId,
    ) -> Result<Option<RecordedToolOutput>> {
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
            let _ = operation_membership(tx, host, operation)?;
            let raw: Option<String> = tx.query_row(
                "SELECT i.json FROM claims c JOIN items i ON i.hash=c.output_hash WHERE c.origin=?1 AND c.origin_request_id=?2 AND c.call_id=?3 AND c.state='settled' LIMIT 1",
                params![serde_json::to_string(&operation.origin)?, operation.request.0, operation.call.0],
                |row| row.get(0),
            ).optional()?;
            raw.map(|raw| {
                let item: Item = serde_json::from_str(&raw)?;
                let kind = invocation_kind(tx, &operation.request, &operation.call)?
                    .ok_or(StoreError::OperationOriginMismatch)?;
                validate_replay_output(&operation.call, kind, &item)?;
                let (_, terminal, output_format) = terminal::exact_terminal(tx, operation)?
                    .ok_or(StoreError::OperationOriginMismatch)?;
                if item.output_format()? != output_format {
                    return Err(StoreError::ConflictingReplayOutcome { operation: operation.clone() });
                }
                Ok(RecordedToolOutput { item, terminal, output_format })
            }).transpose()
        })
    }
}

/// Both callback-selected annotations and Store-selected history use this
/// same event pair and decoder. The request and call narrow the scan;
/// only matching the complete operation and canonical item qualifies a row.
const MODEL_EVENTS: &str =
    "SELECT r.id,a.id,r.payload,a.payload,r.request_id,json_extract(r.payload,'$.operation.call')
     FROM events a JOIN events r ON r.id=json_extract(a.payload,'$.ordinal')
     WHERE a.kind='model_tool_annotation' AND r.kind='model_tool_result'
     AND a.request_id=r.request_id";

pub(super) struct RetainedCandidate {
    candidate: ModelVisibleItemCandidate,
    selection: Option<TextSelection>,
    extra: Option<String>,
}

#[derive(PartialEq)]
struct TextSelection {
    pointer: String,
    receipt: serde_json::Value,
}

// Use the same projection for first publication, callback validation and
// retained replay. A changed selector or receipt is a different publication
// even when the selected strings happen to match.
fn project_output(
    operation: &OperationId,
    canonical: &Item,
    receipt: serde_json::Value,
    pointer: Option<&str>,
) -> Result<(Item, Option<TextSelection>)> {
    let kind = output_kind(canonical)?;
    if let Some(pointer) = pointer {
        let text = receipt
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                StoreError::Json(serde::de::Error::custom(
                    "model output selector must resolve to a string",
                ))
            })?;
        Ok((
            Item::tool_output_text(&operation.call, kind, text),
            Some(TextSelection {
                pointer: pointer.to_owned(),
                receipt,
            }),
        ))
    } else {
        Ok((
            Item::tool_output(
                &operation.call,
                kind,
                &crate::turn::JobOutput::Completed(Ok(receipt)),
            ),
            None,
        ))
    }
}

impl RetainedCandidate {
    pub(super) fn checked_item(&self) -> Result<&Item> {
        check_fields(self.extra.as_deref())?;
        Ok(&self.candidate.item)
    }
}

// Discovery tolerates historical metadata, including on older or unrelated
// rows. Only the selected pair must satisfy the closed membership schema.
fn check_fields(extra: Option<&str>) -> Result<()> {
    if let Some(field) = extra {
        return Err(StoreError::Json(serde::de::Error::custom(format!(
            "unknown field `{field}` in selected model event"
        ))));
    }
    Ok(())
}

struct ModelEvent {
    result_event: i64,
    annotation_event: i64,
    original: String,
    annotation: String,
}

impl ModelEvent {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            result_event: row.get(0)?,
            annotation_event: row.get(1)?,
            original: row.get(2)?,
            annotation: row.get(3)?,
        })
    }

    fn authorize(
        &self,
        operation: &OperationId,
        canonical: &Item,
        selected: Option<&ModelVisibleItemCandidate>,
    ) -> Result<Option<RetainedCandidate>> {
        type Metadata = std::collections::BTreeMap<String, serde::de::IgnoredAny>;
        #[derive(serde::Deserialize)]
        struct Original {
            operation: OperationId,
            output: Item,
            #[serde(flatten)]
            extra: Metadata,
        }
        #[derive(serde::Deserialize)]
        struct Annotation {
            ordinal: i64,
            annotation: crate::invocation::HookAnnotation,
            text_pointer: Option<String>,
            #[serde(flatten)]
            extra: Metadata,
        }
        let original: Original = serde_json::from_str(&self.original)?;
        let annotation: Annotation = serde_json::from_str(&self.annotation)?;
        let extra = original
            .extra
            .into_keys()
            .chain(annotation.extra.into_keys())
            .next();
        if selected.is_some() {
            check_fields(extra.as_deref())?;
        }
        if original.operation != *operation
            || original.output != *canonical
            || annotation.ordinal != self.result_event
        {
            return Ok(None);
        }
        let crate::invocation::HookAnnotation::Pruned { replacement, .. } = annotation.annotation
        else {
            return Ok(None);
        };
        let (item, selection) = project_output(
            operation,
            canonical,
            replacement,
            annotation.text_pointer.as_deref(),
        )?;
        let candidate = ModelVisibleItemCandidate {
            item,
            result_event: self.result_event,
            annotation_event: self.annotation_event,
        };
        if selected.is_some_and(|requested| requested.item != candidate.item) {
            return Ok(None);
        }
        Ok(Some(RetainedCandidate {
            candidate,
            selection,
            extra,
        }))
    }
}

pub(super) fn selected_candidate(
    connection: &Connection,
    operation: &OperationId,
    canonical: &Item,
    candidate: &ModelVisibleItemCandidate,
) -> Result<Option<RetainedCandidate>> {
    let row = connection.query_row(
        &format!("{MODEL_EVENTS} AND r.request_id=?1 AND json_extract(r.payload,'$.operation.call')=?2
            AND r.id=?3 AND a.id=?4"),
        params![operation.request.0,operation.call.0,candidate.result_event,candidate.annotation_event],
        ModelEvent::read,
    ).optional()?;
    let Some(row) = row else { return Ok(None) };
    row.authorize(operation, canonical, Some(candidate))
}

#[cfg(test)]
thread_local! {
    pub(super) static MODEL_EVENT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) struct RetainedEvents(std::collections::HashMap<(RequestId, CallId), Vec<ModelEvent>>);

impl RetainedEvents {
    pub(super) fn read<'a>(
        connection: &Connection,
        operations: impl IntoIterator<Item = &'a OperationId>,
    ) -> Result<Self> {
        let mut rows = std::collections::HashMap::new();
        for operation in operations {
            rows.entry((operation.request.clone(), operation.call.clone()))
                .or_insert_with(Vec::new);
        }
        // Stay under SQLite's variable limit with two parameters per selected
        // operation. Never decode unrelated event metadata in these requests.
        let keys = rows.keys().cloned().collect::<Vec<_>>();
        for chunk in keys.chunks(250) {
            let values = std::iter::repeat_n("(?,?)", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let mut query = connection.prepare(&format!(
                "{MODEL_EVENTS} AND (a.request_id,json_extract(r.payload,'$.operation.call'))
                 IN (VALUES {values}) ORDER BY a.id DESC"
            ))?;
            let params = chunk
                .iter()
                .flat_map(|(request, call)| [&request.0, &call.0]);
            #[cfg(test)]
            MODEL_EVENT_READS.with(|reads| reads.set(reads.get() + 1));
            let mut selected = query.query(rusqlite::params_from_iter(params))?;
            while let Some(row) = selected.next()? {
                let key = (RequestId(row.get(4)?), CallId(row.get(5)?));
                rows.get_mut(&key)
                    .ok_or(StoreError::OperationOriginMismatch)?
                    .push(ModelEvent::read(row)?);
            }
        }
        Ok(Self(rows))
    }

    pub(super) fn candidates(
        &self,
        operation: &OperationId,
        canonical: &Item,
    ) -> Result<Vec<RetainedCandidate>> {
        self.0
            .get(&(operation.request.clone(), operation.call.clone()))
            .ok_or(StoreError::OperationOriginMismatch)?
            .iter()
            .filter_map(|row| row.authorize(operation, canonical, None).transpose())
            .collect()
    }
}

fn retained_candidates(
    connection: &Connection,
    operation: &OperationId,
    canonical: &Item,
) -> Result<Vec<RetainedCandidate>> {
    RetainedEvents::read(connection, [operation])?.candidates(operation, canonical)
}

pub(super) fn unprojected<T>(operation: &OperationId, canonical: &Item) -> Result<Option<T>> {
    if canonical.output_format()? == crate::provider::OutputFormat::NativeReceiptV1 {
        Err(StoreError::MissingModelOutputProjection {
            operation: operation.clone(),
        })
    } else {
        Ok(None)
    }
}

pub(super) fn model_output_projection(
    connection: &Connection,
    operation: &OperationId,
    canonical: &Item,
) -> Result<Option<ModelVisibleItemCandidate>> {
    Ok(qualified_output(connection, operation, canonical)?.map(|retained| retained.candidate))
}

pub(super) fn reflected_output(
    connection: &Connection,
    operation: &OperationId,
    canonical: &Item,
) -> Result<Option<Item>> {
    let Some(retained) = qualified_output(connection, operation, canonical)? else {
        return Ok(None);
    };
    Ok(Some(match retained.selection {
        Some(selection) => Item::tool_output(
            &operation.call,
            output_kind(canonical)?,
            &crate::turn::JobOutput::Completed(Ok(selection.receipt)),
        ),
        None => retained.candidate.item,
    }))
}

fn qualified_output(
    connection: &Connection,
    operation: &OperationId,
    canonical: &Item,
) -> Result<Option<RetainedCandidate>> {
    let candidates = retained_candidates(connection, operation, canonical)?;
    if candidates.is_empty() {
        return unprojected(operation, canonical);
    }
    // An interrupted claimant's publication may sort before the settled
    // one. Keep a mismatching publication distinguishable from no publication.
    let published_request: Option<String> = connection
        .query_row(
            "SELECT request_id FROM request_items WHERE output_operation=?1
         ORDER BY (item_hash=?2) DESC,request_id,position LIMIT 1",
            params![
                serde_json::to_string(operation)?,
                Store::put_item_tx_hash(canonical)?.0
            ],
            |row| row.get(0),
        )
        .optional()?;
    let Some(published_request) = published_request else {
        return unprojected(operation, canonical);
    };
    let occurrence = context::request_occurrences(connection, &RequestId(published_request))?
        .into_iter()
        .find(|item| item.output_operation.as_ref() == Some(operation) && item.item == *canonical);
    let Some(occurrence) = occurrence else {
        return Err(StoreError::OperationOriginMismatch);
    };
    context::validate_canonical_history(connection, std::slice::from_ref(&occurrence))?;
    for candidate in candidates {
        match context::apply_model_candidate(&occurrence, &candidate) {
            Ok(_) => return Ok(Some(candidate)),
            Err(StoreError::Context(crate::context::ContextError::Replay(
                crate::context::ContextReplayRejection::InvalidMembership,
            ))) => continue,
            Err(error) => return Err(error),
        }
    }
    unprojected(operation, canonical)
}

impl Store {
    pub(crate) fn model_output_for_item(
        &self,
        request: &RequestId,
        item: &Item,
    ) -> Result<Option<ModelVisibleItemCandidate>> {
        let Some(call) = item.0["call_id"]
            .as_str()
            .filter(|_| super::output_publication::is_tool_output(item))
        else {
            return Ok(None);
        };
        let Some(operation) = self.recorded_operation_for_request(request, &CallId(call.into()))?
        else {
            return Ok(None);
        };
        self.model_output_projection(&operation)
    }

    /// The existing exact operation's certified ordinary presentation, if any.
    pub fn model_output_projection(
        &self,
        operation: &OperationId,
    ) -> Result<Option<ModelVisibleItemCandidate>> {
        let Some(canonical) = self.replay_output_operation(operation)? else {
            return Ok(None);
        };
        let connection = self.lock()?;
        model_output_projection(&connection, operation, &canonical)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        embedding::BindingSuccessorAuthority,
        model::{AgentPath, CallId},
    };

    struct Transfer;
    impl BindingSuccessorAuthority for Transfer {
        fn validate_successor(
            &self,
            _: &HostIdentity,
            _: &HostIdentity,
        ) -> std::result::Result<bool, String> {
            Ok(true)
        }
    }

    #[test]
    fn operation_observation_histories_keep_settlement_delivery_and_exact_call_ownership_separate()
    {
        use crate::operation_observation::{
            OperationDelivery as Delivery, OperationSettlement as Settlement,
        };
        for seed in 0..64 {
            let store = Store::memory().unwrap();
            let host = HostIdentity {
                run: format!("observation-{seed}"),
                actor: AgentPath("/root".into()),
                incarnation: "1".into(),
            };
            store.bind_embedded_actor(&host, None).unwrap();
            let mut previous = None;
            let mut operations = Vec::new();
            for index in 0..2 {
                let request = RequestId(format!("request-{index}"));
                store.write_request(&request, previous.as_ref(), "/root", &[Item(serde_json::json!({
                    "type":"function_call", "call_id":"same-call", "name":"read", "arguments":"{}"
                }))], Usage::default()).unwrap();
                operations.push(store.claim(&CallId("same-call".into()), &request).unwrap());
                assert!(
                    store
                        .advance_agent_head(&host.actor, previous.as_ref(), Some(&request))
                        .unwrap()
                );
                previous = Some(request);
            }
            let mut retained = [false; 2];
            let mut delivered = [false; 2];
            // Generated orders and repeated reads use an independent two-bit oracle.
            for step in 0..8 {
                let index = ((seed >> (step % 6)) ^ step) & 1;
                if !retained[index] {
                    store
                        .write_job_output(
                            &operations[index],
                            crate::item::ToolKind::Function,
                            &crate::turn::JobOutput::Completed(Ok(
                                serde_json::json!({"value":index}),
                            )),
                        )
                        .unwrap();
                    retained[index] = true;
                } else if !delivered[index] {
                    store
                        .append_operation_output(
                            &operations[index],
                            &operations[index].request,
                            &operations[index].request,
                        )
                        .unwrap();
                    delivered[index] = true;
                }
                for (index, operation) in operations.iter().enumerate() {
                    let claims = store.claims_for_operation(operation).unwrap();
                    let observation = store.observe_embedded_operation(&host, operation).unwrap();
                    assert_eq!(
                        matches!(observation.settlement, Settlement::Retained { .. }),
                        retained[index]
                    );
                    assert_eq!(
                        observation.delivery == Delivery::InHistory,
                        delivered[index]
                    );
                    assert_eq!(&observation.operation, operation);
                    assert_eq!(observation.history_head, previous.clone().unwrap());
                    assert_eq!(
                        store.claims_for_operation(operation).unwrap(),
                        claims,
                        "inspection must not acknowledge or settle"
                    );
                    let forged = OperationId {
                        origin: crate::model::ConversationIdentity::Embedded {
                            run: host.run.clone(),
                            actor: host.actor.clone(),
                            incarnation: "other".into(),
                        },
                        ..operation.clone()
                    };
                    assert!(matches!(
                        store.observe_embedded_operation(&host, &forged),
                        Err(StoreError::OperationOriginMismatch)
                    ));
                }
            }
            // Generated prefixes may leave one operation untouched. Establish
            // both actual deliveries before exercising history removal.
            for (index, operation) in operations.iter().enumerate() {
                if !retained[index] {
                    store
                        .write_job_output(
                            operation,
                            crate::item::ToolKind::Function,
                            &crate::turn::JobOutput::Completed(Ok(
                                serde_json::json!({"value":index}),
                            )),
                        )
                        .unwrap();
                }
                if !delivered[index] {
                    store
                        .append_operation_output(operation, &operation.request, &operation.request)
                        .unwrap();
                }
                assert_eq!(
                    store
                        .observe_embedded_operation(&host, operation)
                        .unwrap()
                        .delivery,
                    Delivery::InHistory
                );
            }
            // A compacted current window may omit an already delivered output.
            // Retain exact call occurrences through the production owner rather
            // than mistaking current absence for an unfinished delivery.
            let head = previous.as_ref().unwrap();
            let canonical = store
                .replay_output_operation(&operations[0])
                .unwrap()
                .unwrap();
            let issued = store.history_occurrences(head).unwrap();
            let retained: Vec<_> = issued
                .iter()
                .filter(|item| item.output_operation.as_ref() != Some(&operations[0]))
                .cloned()
                .enumerate()
                .collect();
            let items = retained
                .iter()
                .map(|(_, item)| item.item.clone())
                .collect::<Vec<_>>();
            let compact = RequestId(format!("current-window-{seed}"));
            store
                .write_compaction_request_with_evidence(
                    &compact,
                    head,
                    &host.actor.0,
                    &items,
                    &retained,
                    &[],
                    &issued.into_iter().map(Some).collect::<Vec<_>>(),
                    &[],
                    Some(&host),
                    None,
                )
                .unwrap();
            assert!(
                store
                    .advance_agent_head(&host.actor, Some(head), Some(&compact))
                    .unwrap()
            );
            let observed = store
                .observe_embedded_operation(&host, &operations[0])
                .unwrap();
            assert_eq!(observed.history_head, compact);
            assert_eq!(observed.delivery, Delivery::NotInCurrentHistory);
            assert!(matches!(observed.settlement, Settlement::Retained { .. }));
            assert_eq!(
                store
                    .observe_embedded_operation(&host, &operations[1])
                    .unwrap()
                    .delivery,
                Delivery::InHistory
            );
            assert_eq!(
                store.replay_output_operation(&operations[0]).unwrap(),
                Some(canonical)
            );
            let foreign = HostIdentity {
                incarnation: "other".into(),
                ..host.clone()
            };
            assert!(matches!(
                store.observe_embedded_operation(&foreign, &operations[0]),
                Err(StoreError::InvalidEmbeddedBinding)
            ));
        }
    }

    fn settled(store: &Store, attach: bool) -> (HostIdentity, OperationId, Item) {
        let host = HostIdentity {
            run: "result-test".into(),
            actor: AgentPath("/root".into()),
            incarnation: "1".into(),
        };
        store.bind_embedded_actor(&host, None).unwrap();
        let request = RequestId("result-request".into());
        let call = CallId("reused-call".into());
        store
            .write_request(
                &request,
                None,
                "/root",
                &[Item(serde_json::json!({
                    "type":"function_call", "call_id":call.0, "name":"read", "arguments":"{}"
                }))],
                Usage::default(),
            )
            .unwrap();
        let operation = store.claim(&call, &request).unwrap();
        store
            .write_job_output(
                &operation,
                crate::item::ToolKind::Function,
                &crate::turn::JobOutput::Completed(Ok(
                    serde_json::json!({"semantic":"λ".repeat(50_000)}),
                )),
            )
            .unwrap();
        if attach {
            store
                .append_operation_output(&operation, &request, &request)
                .unwrap();
        }
        assert!(
            store
                .advance_agent_head(&host.actor, None, Some(&request))
                .unwrap()
        );
        let original = store.replay_output_operation(&operation).unwrap().unwrap();
        (host, operation, original)
    }

    #[test]
    fn canonical_result_and_projection_survive_reopen_and_exact_binding_transfer() {
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let directory = Directory(std::env::temp_dir().join(format!(
            "harness-result-inspection-{}",
            uuid::Uuid::new_v4()
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let path = directory.0.join("store.sqlite");
        let store = Store::open(&path).unwrap();
        let (host, operation, original) = settled(&store, true);
        store
            .publish_model_output_projection(&operation, serde_json::json!({"output":"done"}))
            .unwrap();
        assert_eq!(
            store
                .inspect_embedded_result(&host, &operation)
                .map(|record| record.map(|record| record.item))
                .unwrap(),
            Some(original.clone())
        );
        let before = store
            .model_output_projection(&operation)
            .unwrap()
            .unwrap()
            .item;
        let reflected = store.embedded_conversation_history(&host).unwrap();
        assert_eq!(reflected.history.last().unwrap().2, before);
        assert_eq!(
            store
                .inspect_embedded_result(&host, &operation)
                .map(|record| record.map(|record| record.item))
                .unwrap(),
            Some(original.clone())
        );
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store
                .model_output_projection(&operation)
                .unwrap()
                .unwrap()
                .item,
            before
        );
        let successor = HostIdentity {
            incarnation: "2".into(),
            ..host.clone()
        };
        store
            .transfer_embedded_binding(&host, &successor, &Transfer)
            .unwrap();
        assert_eq!(
            store
                .inspect_embedded_result(&successor, &operation)
                .map(|record| record.map(|record| record.item))
                .unwrap(),
            Some(original)
        );
        assert!(matches!(
            store
                .inspect_embedded_result(&host, &operation)
                .map(|record| record.map(|record| record.item)),
            Err(StoreError::InvalidEmbeddedBinding)
        ));
    }

    #[test]
    fn projection_is_retained_before_history_and_retry_is_idempotent() {
        check_publication_retry(None);
    }

    #[test]
    fn text_projection_reopens_with_exact_receipt_and_selector() {
        check_publication_retry(Some("/output"));
    }

    fn check_publication_retry(pointer: Option<&str>) {
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let directory = Directory(std::env::temp_dir().join(format!(
            "harness-result-inspection-{}",
            uuid::Uuid::new_v4()
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let path = directory.0.join("store.sqlite");
        let store = Store::open(&path).unwrap();
        let (host, operation, original) = settled(&store, false);
        let replacement = serde_json::json!({"output":"authored presentation", "same":"authored presentation", "id":1});
        let publish = |store: &Store| match pointer {
            None => store.publish_model_output_projection(&operation, replacement.clone()),
            Some(path) => store.publish_model_output_text(&operation, replacement.clone(), path),
        };
        for invalid in ["/missing", "/id"] {
            assert!(
                store
                    .publish_model_output_text(&operation, replacement.clone(), invalid)
                    .is_err()
            );
        }
        let first = publish(&store).unwrap();
        let retry = publish(&store).unwrap();
        if pointer.is_some() {
            assert_eq!(first.item.0["output"], "authored presentation");
            let mut other = replacement.clone();
            other["id"] = serde_json::json!(2);
            for (view, path) in [(other, "/output"), (replacement.clone(), "/same")] {
                assert!(matches!(
                    store.publish_model_output_text(&operation, view, path),
                    Err(StoreError::OperationOriginMismatch)
                ));
            }
        } else {
            assert_eq!(first.item.0["output"], replacement.to_string());
        }
        assert_eq!(first.result_event, retry.result_event);
        assert!(store.model_output_projection(&operation).unwrap().is_none());
        drop(store);
        let store = Store::open(&path).unwrap();
        let successor = HostIdentity {
            incarnation: "2".into(),
            ..host
        };
        let predecessor = HostIdentity {
            incarnation: "1".into(),
            ..successor.clone()
        };
        store
            .transfer_embedded_binding(&predecessor, &successor, &Transfer)
            .unwrap();
        assert_eq!(
            store
                .inspect_embedded_result(&successor, &operation)
                .map(|record| record.map(|record| record.item))
                .unwrap(),
            Some(original)
        );
        let resumed = publish(&store).unwrap();
        assert_eq!(resumed.result_event, first.result_event);
        store
            .append_operation_output(&operation, &operation.request, &operation.request)
            .unwrap();
        assert_eq!(
            store
                .model_output_projection(&operation)
                .unwrap()
                .unwrap()
                .item,
            first.item
        );
    }

    #[test]
    fn result_inspection_refuses_foreign_origins_and_reused_call_ids() {
        let store = Store::memory().unwrap();
        let (host, operation, original) = settled(&store, true);
        for origin in [
            crate::model::ConversationIdentity::Embedded {
                run: "foreign".into(),
                actor: host.actor.clone(),
                incarnation: "1".into(),
            },
            crate::model::ConversationIdentity::Embedded {
                run: host.run.clone(),
                actor: AgentPath("/other".into()),
                incarnation: "1".into(),
            },
        ] {
            let foreign = OperationId {
                origin,
                ..operation.clone()
            };
            assert!(matches!(
                store
                    .inspect_embedded_result(&host, &foreign)
                    .map(|record| record.map(|record| record.item)),
                Err(StoreError::OperationOriginMismatch)
            ));
        }
        // A genuine second issuing request may reuse the call ID, but its
        // operation is not a member of this actor's current retained lineage.
        let other_request = RequestId("unretained-request".into());
        store
            .write_request(
                &other_request,
                None,
                &host.actor.0,
                &[Item(
                    serde_json::json!({"type":"function_call", "call_id":operation.call.0,
                "name":"read", "arguments":"{}"}),
                )],
                Usage::default(),
            )
            .unwrap();
        let other = store.claim(&operation.call, &other_request).unwrap();
        store
            .write_job_output(
                &other,
                crate::item::ToolKind::Function,
                &crate::turn::JobOutput::Completed(Ok(serde_json::json!({"other":true}))),
            )
            .unwrap();
        assert!(matches!(
            store
                .inspect_embedded_result(&host, &other)
                .map(|record| record.map(|record| record.item)),
            Err(StoreError::OperationOriginMismatch)
        ));
        let absent = OperationId {
            request: RequestId("absent".into()),
            ..operation.clone()
        };
        assert!(
            store
                .inspect_embedded_result(&host, &absent)
                .map(|record| record.map(|record| record.item))
                .is_err()
        );
        assert_eq!(
            store
                .inspect_embedded_result(&host, &operation)
                .map(|record| record.map(|record| record.item))
                .unwrap(),
            Some(original)
        );
    }

    #[test]
    fn marked_native_output_requires_certified_projection_without_losing_inspection() {
        for kind in [
            crate::item::ToolKind::Function,
            crate::item::ToolKind::Custom,
        ] {
            let store = Store::memory().unwrap();
            let host = HostIdentity {
                run: "guard".into(),
                actor: AgentPath("/root".into()),
                incarnation: "1".into(),
            };
            store.bind_embedded_actor(&host, None).unwrap();
            let request = RequestId("guard-request".into());
            let call = CallId("guard-call".into());
            let invocation = match kind {
                crate::item::ToolKind::Function => {
                    serde_json::json!({"type":"function_call","call_id":call.0,"name":"read","arguments":"{}"})
                }
                crate::item::ToolKind::Custom => {
                    serde_json::json!({"type":"custom_tool_call","call_id":call.0,"name":"read","input":"read once"})
                }
            };
            store
                .write_request(
                    &request,
                    None,
                    &host.actor.0,
                    &[Item(invocation)],
                    Usage::default(),
                )
                .unwrap();
            let operation = store.claim(&call, &request).unwrap();
            store
                .write_job_output_with_format(
                    &operation,
                    kind,
                    &crate::turn::JobOutput::Completed(Ok(
                        serde_json::json!({"canonical":"λ".repeat(50000)}),
                    )),
                    crate::provider::OutputFormat::NativeReceiptV1,
                )
                .unwrap();
            store
                .append_operation_output(&operation, &request, &request)
                .unwrap();
            store
                .advance_agent_head(&host.actor, None, Some(&request))
                .unwrap();
            assert!(matches!(
                store.model_output_projection(&operation),
                Err(StoreError::MissingModelOutputProjection { .. })
            ));
            assert!(
                store
                    .inspect_embedded_result(&host, &operation)
                    .map(|record| record.map(|record| record.item))
                    .unwrap()
                    .is_some()
            );
            let candidate = store
                .publish_model_output_projection(&operation, serde_json::json!("done"))
                .unwrap();
            assert_eq!(
                store
                    .model_output_projection(&operation)
                    .unwrap()
                    .unwrap()
                    .item,
                candidate.item
            );
        }
    }

    #[test]
    fn exact_inspection_keeps_real_settlement_when_original_claim_is_interrupted() {
        let store = Store::memory().unwrap();
        let host = HostIdentity {
            run: "inherited".into(),
            actor: AgentPath("/root".into()),
            incarnation: "1".into(),
        };
        store.bind_embedded_actor(&host, None).unwrap();
        let request = RequestId("original-result".into());
        let call = CallId("inherited-call".into());
        store.create_request(&request, None, &host.actor.0).unwrap();
        store
            .set_effort(&request, crate::model::Effort::Medium)
            .unwrap();
        store.append_items(&request, &[Item(serde_json::json!({"type":"function_call","call_id":call.0,"name":"read","arguments":"{}"}))]).unwrap();
        let operation = store.claim(&call, &request).unwrap();
        store
            .advance_agent_head(&host.actor, None, Some(&request))
            .unwrap();
        let cuts = store
            .capture_checkpoint_cuts(&operation, &serde_json::json!({}), std::sync::Arc::new(()))
            .unwrap();
        let (child, _) = store
            .attach_checkpoint_child(
                cuts.deferred(),
                crate::checkpoint::CheckpointChild {
                    path: &AgentPath("/root/reader".into()),
                    parent: &host.actor,
                    contract: &serde_json::json!({}),
                    checkout: &serde_json::json!({}),
                    task: None,
                    target: &crate::context::ContextProjectionTarget {
                        model: "test".into(),
                        route: crate::transport::ResponsesRoute::ChatGptPlan,
                        protocol: crate::transport::ResponsesProtocol::Standard,
                        native_transport: None,
                    },
                },
            )
            .unwrap();
        let child_request = child.head_request.unwrap();
        assert_eq!(
            store.claims_on(&child_request).unwrap()[0].operation,
            operation
        );
        store
            .interrupt_operation_claim(&operation, &request)
            .unwrap();
        let output =
            crate::turn::JobOutput::Completed(Ok(serde_json::json!({"semantic":"committed once"})));
        store
            .write_job_output_with_format(
                &operation,
                crate::item::ToolKind::Function,
                &output,
                crate::provider::OutputFormat::NativeReceiptV1,
            )
            .unwrap();
        assert_eq!(
            store
                .replay_tool_output_operation(&operation)
                .unwrap()
                .unwrap()
                .terminal,
            TerminalOutcome::Interrupted
        );
        let inspected = store
            .inspect_embedded_result(&host, &operation)
            .unwrap()
            .unwrap();
        assert_eq!(inspected.terminal, TerminalOutcome::Success);
        assert_eq!(
            inspected.output_format,
            crate::provider::OutputFormat::NativeReceiptV1
        );
        assert_eq!(
            inspected.item,
            Item::tool_output_with_format(
                &call,
                crate::item::ToolKind::Function,
                &output,
                crate::provider::OutputFormat::NativeReceiptV1
            )
        );
    }

    #[test]
    fn result_inspection_refuses_corrupt_canonical_output() {
        let store = Store::memory().unwrap();
        let (host, operation, original) = settled(&store, false);
        let mut corrupt = original.0;
        corrupt["call_id"] = serde_json::json!("different-call");
        // Corrupt the retained Item only; no replacement authority is issued.
        store.lock().unwrap().execute(
            "UPDATE items SET json=?1 WHERE hash=(SELECT output_hash FROM claims WHERE origin_request_id=?2 AND call_id=?3 AND state='settled')",
            params![serde_json::to_string(&corrupt).unwrap(), operation.request.0, operation.call.0],
        ).unwrap();
        assert!(
            store
                .inspect_embedded_result(&host, &operation)
                .map(|record| record.map(|record| record.item))
                .is_err()
        );
    }
}

/// The same current-binding and exact retained-call proof gates result reads
/// and pre-result observation. Output membership is separate from call membership.
fn operation_membership(
    connection: &Connection,
    host: &HostIdentity,
    operation: &OperationId,
) -> Result<(crate::model::RequestId, Vec<crate::context::Occurrence>)> {
    match &operation.origin {
        crate::model::ConversationIdentity::Embedded { run, actor, .. }
            if run == &host.run && actor == &host.actor => {}
        _ => return Err(StoreError::OperationOriginMismatch),
    }
    let frontier = embedded_round::frontier(connection, host)?;
    if super::validation::recorded_operation(connection, &operation.request, &operation.call)?
        .as_ref()
        != Some(operation)
    {
        return Err(StoreError::OperationOriginMismatch);
    }
    let head = frontier
        .pending_head
        .as_ref()
        .or(frontier.settled_head.as_ref())
        .ok_or(StoreError::OperationOriginMismatch)?;
    let call = context::original_call(connection, operation)?;
    // Inspect only exact retained membership. Decoding every historical
    // result here would make one terminal publication grow with all prior
    // semantic payloads in the conversation.
    let membership = context::query_occurrences(connection, "WITH RECURSIVE lineage(id,parent_id) AS (
        SELECT id,parent_id FROM requests WHERE id=?1
        UNION ALL SELECT r.id,r.parent_id FROM requests r JOIN lineage l ON r.id=l.parent_id
        WHERE NOT EXISTS(SELECT 1 FROM session_state s WHERE s.session_id='harness:compaction:'||l.id)
    ) SELECT ri.request_id,ri.position,ri.item_hash,i.json,COALESCE(ri.source_request,ri.request_id),COALESCE(ri.source_position,ri.position),ri.context_sources,ri.context_note,ri.context_overlays,ri.output_operation,ri.context_pin
    FROM lineage l JOIN request_items ri ON ri.request_id=l.id JOIN items i ON i.hash=ri.item_hash
    WHERE (COALESCE(ri.source_request,ri.request_id)=?2 AND COALESCE(ri.source_position,ri.position)=?3 AND ri.item_hash=?4)
       OR ri.output_operation=?5", params![head.0, call.request.0, call.position, call.hash.0, serde_json::to_string(operation)?])?;
    context::validate_canonical_history(connection, &membership)?;
    if membership.is_empty() {
        return Err(StoreError::OperationOriginMismatch);
    }
    Ok((head.clone(), membership))
}
