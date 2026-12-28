//! Durable model request outcomes and bounded, ordered reads of exact Items.

use super::{Request, Result, Store, StoreError};
use crate::{item::Item, model::RequestId};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

pub const MAX_HISTORY_ITEMS: usize = 100;
pub const MAX_HISTORY_BYTES: usize = 256 * 1024;
const ITEM_BUDGET: usize = MAX_HISTORY_BYTES - 16 * 1024;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    pub position: u64,
    pub hash: String,
    pub byte_len: usize,
    pub item: Item,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_item: Option<Item>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OversizedItem {
    pub position: u64,
    pub hash: String,
    pub byte_len: usize,
    /// The client must explicitly request this offset to omit the large Item.
    pub skip_offset: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_item: Option<Item>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_operation: Option<crate::model::OperationId>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    pub request_id: String,
    pub parent_id: Option<String>,
    pub branch: String,
    pub items: Vec<HistoryItem>,
    pub next_offset: Option<u64>,
    pub oversized_item: Option<OversizedItem>,
}

pub(crate) struct ModelRequestObservation {
    pub request: Request,
    pub failure: Option<crate::transport::RequestFailure>,
    pub interruption: Option<crate::transport::StreamInterruption>,
}

/// The recording transaction returns any block it actually issued; a later
/// projection cannot substitute for this exact generation and request.
#[derive(Debug)]
pub(crate) enum ModelRequestRecording<T> {
    StaleFrontier,
    RecordedStandalone,
    RecordedEmbedded(T),
}
#[derive(Debug)]
pub(crate) struct InterruptedRecording {
    block: crate::embedding::InferenceBlock,
}
impl InterruptedRecording {
    pub(crate) fn into_block(self) -> crate::embedding::InferenceBlock {
        self.block
    }
}
#[derive(Debug)]
pub(crate) struct RejectedRecording {
    block: crate::embedding::InferenceBlock,
    settlement: super::EmbeddedRoundSettlement,
}
impl RejectedRecording {
    pub(crate) fn into_parts(
        self,
    ) -> (
        crate::embedding::InferenceBlock,
        super::EmbeddedRoundSettlement,
    ) {
        (self.block, self.settlement)
    }
}
#[cfg(test)]
impl<T> ModelRequestRecording<T> {
    pub(crate) fn was_recorded(&self) -> bool {
        match self {
            Self::StaleFrontier => false,
            Self::RecordedStandalone | Self::RecordedEmbedded(_) => true,
        }
    }
}

impl Store {
    /// Retain a stopped provider attempt without certifying its request as
    /// completed, cancelled or rejected. The exact pending frontier is fenced
    /// in the same transaction as the diagnostic publication.
    pub(crate) fn record_interrupted_model_request(
        &self,
        request: &RequestId,
        cause: crate::transport::StreamInterruption,
        agent_head: Option<(&crate::embedding::HostIdentity, Option<&RequestId>)>,
    ) -> Result<ModelRequestRecording<InterruptedRecording>> {
        let mut connection = self.lock()?;
        connection.write_transaction(|transaction| {
            if let Some((identity, expected)) = agent_head {
                let frontier = super::embedded_round::frontier(&transaction, identity)?;
                if frontier.settled_head.as_ref() != expected
                    || frontier.pending_head.as_ref() != Some(request)
                {
                    return Ok(ModelRequestRecording::StaleFrontier);
                }
            }
            transaction.execute(
                "INSERT INTO events(request_id,kind,payload,created_at) VALUES (?1,'model_interrupted',?2,?3)",
                params![request.0, serde_json::to_string(&cause)?, super::utc_millis()],
            )?;
            if let Some((identity, _)) = agent_head {
                let block = super::inference::block_tx(transaction, identity, request,
                    crate::embedding::InferenceBlockReason::StreamInterrupted { cause })?;
                return Ok(ModelRequestRecording::RecordedEmbedded(InterruptedRecording { block }));
            }

            Ok(ModelRequestRecording::RecordedStandalone)
        })
    }
    /// Failure publication and an embedded actor's head advance share one
    /// transaction. A failed CAS or event write publishes neither fact.
    pub(crate) fn record_failed_model_request(
        &self,
        request: &RequestId,
        failure: &crate::transport::RequestFailure,
        agent_head: Option<(&crate::embedding::HostIdentity, Option<&RequestId>)>,
    ) -> Result<ModelRequestRecording<RejectedRecording>> {
        let mut connection = self.lock()?;
        connection.write_transaction(|transaction| {
            let settlement = if let Some((identity, expected)) = agent_head {
                match super::embedded_round::settle_tx(
                    &transaction, &self.store_id, identity, expected, request,
                    super::EmbeddedRoundOutcome::Rejected,
                )? {
                    super::EmbeddedRoundSettlementResult::Committed(receipt) => Some(receipt),
                    super::EmbeddedRoundSettlementResult::AlreadySettled
                    | super::EmbeddedRoundSettlementResult::StaleFrontier =>
                        return Ok(ModelRequestRecording::StaleFrontier),
                }
            } else { None };
            transaction.execute(
                "INSERT INTO events(request_id,kind,payload,created_at) VALUES (?1,'request_failed',?2,?3)",
                params![request.0, serde_json::to_string(failure)?, super::utc_millis()],
            )?;
            if let Some((identity, _)) = agent_head {
                let block = super::inference::block_tx(transaction, identity, request,
                    crate::embedding::InferenceBlockReason::RequestRejected { failure: failure.clone() })?;
                return Ok(ModelRequestRecording::RecordedEmbedded(RejectedRecording { block, settlement: settlement.expect("embedded rejection settled in this transaction") }));
            }

            Ok(ModelRequestRecording::RecordedStandalone)
        })
    }

    /// Read durable success, rejection and interruption metadata without loading
    /// model inputs or Items. An interruption does not settle the request.
    pub(crate) fn model_request_outcomes(
        &self,
        limit: usize,
    ) -> Result<Vec<ModelRequestObservation>> {
        let c = self.lock()?;
        let mut query = c.prepare(
            "WITH recent AS (
                SELECT request_id,MAX(id) AS sequence FROM (
                    SELECT id,request_id FROM events WHERE kind IN ('model_turn','request_failed','model_interrupted')
                    ORDER BY id DESC LIMIT ?1
                ) GROUP BY request_id
             ) SELECT r.id,r.parent_id,r.branch,CASE WHEN e.kind='request_failed' THEN e.payload ELSE NULL END,
                      CASE WHEN e.kind='model_interrupted' THEN e.payload ELSE NULL END FROM recent
             JOIN requests r ON r.id=recent.request_id JOIN events e ON e.id=recent.sequence
             ORDER BY recent.sequence",
        )?;
        let rows = query.query_map([limit.clamp(1, 128) as i64], |row| {
            Ok((
                Request {
                    id: RequestId(row.get(0)?),
                    parent: row.get::<_, Option<String>>(1)?.map(RequestId),
                    branch: row.get(2)?,
                },
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        rows.map(|row| {
            let (request, payload, interruption) = row?;
            Ok(ModelRequestObservation {
                request,
                failure: payload
                    .map(|payload| serde_json::from_str(&payload))
                    .transpose()?,
                interruption: interruption
                    .map(|payload| serde_json::from_str(&payload))
                    .transpose()?,
            })
        })
        .collect()
    }
    /// Read at most `MAX_HISTORY_ITEMS` and `MAX_HISTORY_BYTES` from one request.
    /// An oversized Item is identified by its content hash and position. It is
    /// never silently skipped, and a caller can explicitly request `skip_offset`.
    pub fn history_page(&self, id: &RequestId, offset: u64, limit: usize) -> Result<HistoryPage> {
        self.history_page_at(id, offset, limit, false)
    }

    /// Read unsequenced chat items with the request's original positions and parent.
    pub(crate) fn legacy_history_page(
        &self,
        id: &RequestId,
        offset: u64,
        limit: usize,
    ) -> Result<HistoryPage> {
        self.history_page_at(id, offset, limit, true)
    }

    fn history_page_at(
        &self,
        id: &RequestId,
        offset: u64,
        limit: usize,
        legacy: bool,
    ) -> Result<HistoryPage> {
        let limit = limit.clamp(1, MAX_HISTORY_ITEMS);
        let offset = i64::try_from(offset).map_err(|_| StoreError::InvalidHistoryOffset)?;
        let c = self.lock()?;
        let request: Request = c
            .query_row(
                "SELECT id,parent_id,branch FROM requests WHERE id=?1",
                [&id.0],
                |row| {
                    Ok(Request {
                        id: RequestId(row.get(0)?),
                        parent: row.get::<_, Option<String>>(1)?.map(RequestId),
                        branch: row.get(2)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| StoreError::MissingRequest(id.0.clone()))?;
        let metadata = {
            let membership = if legacy {
                super::chat::LEGACY_CHAT_ITEM
            } else {
                "1"
            };
            let mut query = c.prepare(&format!(
                "SELECT ri.position,ri.item_hash,length(CAST(i.json AS BLOB)) \
                 FROM request_items ri JOIN items i ON i.hash=ri.item_hash \
                 WHERE ri.request_id=?1 AND ri.position>=?2 AND ({membership}) \
                 ORDER BY ri.position LIMIT ?3"
            ))?;
            query
                .query_map(
                    params![id.0, offset, i64::try_from(limit + 1).unwrap()],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut page = HistoryPage {
            request_id: request.id.0,
            parent_id: request.parent.map(|id| id.0),
            branch: request.branch,
            items: Vec::new(),
            next_offset: None,
            oversized_item: None,
        };
        let mut used = 0usize;
        for (position, hash, byte_len) in metadata.iter().take(limit) {
            let position =
                u64::try_from(*position).map_err(|_| StoreError::InvalidHistoryOffset)?;
            let byte_len =
                usize::try_from(*byte_len).map_err(|_| StoreError::InvalidHistoryOffset)?;
            if byte_len > ITEM_BUDGET.saturating_sub(used) {
                page.next_offset = Some(position);
                if byte_len > ITEM_BUDGET {
                    let operation: Option<String> = c.query_row(
                        "SELECT output_operation FROM request_items WHERE request_id=?1 AND position=?2 AND item_hash=?3",
                        params![id.0, position as i64, hash], |row| row.get(0),
                    )?;
                    let mut oversized = OversizedItem {
                        position,
                        hash: hash.clone(),
                        byte_len,
                        skip_offset: position + 1,
                        model_item: None,
                        output_operation: None,
                    };
                    if let Some(operation) = operation {
                        let operation = serde_json::from_str(&operation)?;
                        let raw: String =
                            c.query_row("SELECT json FROM items WHERE hash=?1", [hash], |row| {
                                row.get(0)
                            })?;
                        let canonical = serde_json::from_str(&raw)?;
                        oversized.model_item = super::result_inspection::model_output_projection(
                            &c, &operation, &canonical,
                        )?
                        .map(|candidate| candidate.item);
                        oversized.output_operation = Some(operation);
                    }
                    if serde_json::to_vec(&oversized)?.len() > ITEM_BUDGET {
                        oversized.model_item = None;
                    }
                    page.oversized_item = Some(oversized);
                    if serde_json::to_vec(&page)?.len() > MAX_HISTORY_BYTES {
                        // Retry this occurrence on the next page rather than omit its presentation.
                        page.oversized_item = None;
                    }
                }
                break;
            }
            let raw: String =
                c.query_row("SELECT json FROM items WHERE hash=?1", [hash], |row| {
                    row.get(0)
                })?;
            let item: Item = serde_json::from_str(&raw)?;
            let operation: Option<String> = c.query_row(
                "SELECT output_operation FROM request_items WHERE request_id=?1 AND position=?2 AND item_hash=?3",
                params![id.0, position as i64, hash], |row| row.get(0),
            )?;
            let model_item = operation
                .map(|raw| -> Result<_> {
                    let operation = serde_json::from_str(&raw)?;
                    Ok(
                        super::result_inspection::model_output_projection(&c, &operation, &item)?
                            .map(|candidate| candidate.item),
                    )
                })
                .transpose()?
                .flatten();
            used += byte_len;
            page.items.push(HistoryItem {
                position,
                hash: hash.clone(),
                byte_len,
                item,
                model_item,
            });
        }
        if page.next_offset.is_none() && metadata.len() > limit {
            page.next_offset = u64::try_from(metadata[limit].0).ok();
        }
        // The canonical byte length remains evidence about the retained item.
        // Certified model items also consume the HTTP envelope's wire budget.
        while serde_json::to_vec(&page)?.len() > MAX_HISTORY_BYTES {
            let omitted = page.items.pop().ok_or(StoreError::InvalidActorOutput)?;
            page.next_offset = Some(omitted.position);
            page.oversized_item = None;
            if page.items.is_empty() {
                return Err(StoreError::InvalidActorOutput);
            }
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejection_failure_and_head_are_atomic_and_survive_reopen() {
        use crate::{model::AgentPath, transport::RequestFailure};
        let path =
            std::env::temp_dir().join(format!("rejected-head-{}.sqlite", uuid::Uuid::new_v4()));
        let agent = AgentPath("/root".into());
        let request = RequestId("rejected-head".into());
        let identity = crate::embedding::HostIdentity {
            run: "run".into(),
            actor: agent.clone(),
            incarnation: "1".into(),
        };
        let committed_receipt;
        let committed_block;
        let old_selection;
        {
            let store = Store::open(&path).unwrap();
            store.bind_embedded_actor(&identity, None).unwrap();
            store
                .write_embedded_request(
                    &identity,
                    &request,
                    None,
                    &[],
                    super::super::Usage::default(),
                )
                .unwrap();
            let mut stale = identity.clone();
            stale.incarnation = "0".into();
            assert!(matches!(
                store.record_failed_model_request(
                    &request,
                    &RequestFailure::Authentication,
                    Some((&stale, None))
                ),
                Err(StoreError::InvalidEmbeddedBinding)
            ));

            store.lock().unwrap().execute_batch("CREATE TRIGGER reject_failure BEFORE INSERT ON events WHEN NEW.kind='request_failed' BEGIN SELECT RAISE(ABORT,'refuse'); END;").unwrap();
            assert!(
                store
                    .record_failed_model_request(
                        &request,
                        &RequestFailure::Authentication,
                        Some((&identity, None))
                    )
                    .is_err()
            );
            assert!(store.agent(&agent).unwrap().unwrap().head_request.is_none());
            assert!(store.events(Some(&request)).unwrap().is_empty());
            store
                .lock()
                .unwrap()
                .execute_batch("DROP TRIGGER reject_failure")
                .unwrap();
            assert!(
                !store
                    .record_failed_model_request(
                        &request,
                        &RequestFailure::Authentication,
                        Some((&identity, Some(&RequestId("stale".into()))))
                    )
                    .unwrap()
                    .was_recorded()
            );
            assert!(store.events(Some(&request)).unwrap().is_empty());
            let ModelRequestRecording::RecordedEmbedded(RejectedRecording { block, settlement }) =
                store
                    .record_failed_model_request(
                        &request,
                        &RequestFailure::Authentication,
                        Some((&identity, None)),
                    )
                    .unwrap()
            else {
                panic!("rejection must return actual committed settlement");
            };
            assert_eq!(settlement.request(), &request);
            assert_eq!(settlement.previous(), None);
            assert_eq!(
                settlement.outcome(),
                super::super::EmbeddedRoundOutcome::Rejected
            );
            assert!(store.matches_embedded_settlement_issuer(&identity, &settlement));
            let mut foreign_identity = identity.clone();
            foreign_identity.incarnation = "foreign".into();
            assert!(!store.matches_embedded_settlement_issuer(&foreign_identity, &settlement));
            assert!(
                !Store::memory()
                    .unwrap()
                    .matches_embedded_settlement_issuer(&identity, &settlement)
            );
            assert!(matches!(
                store
                    .settle_embedded_round_receipt(
                        &identity,
                        None,
                        &request,
                        super::super::EmbeddedRoundOutcome::Rejected
                    )
                    .unwrap(),
                super::super::EmbeddedRoundSettlementResult::AlreadySettled
            ));
            committed_receipt = settlement;
            committed_block = block;
            old_selection = store.select_embedded_round(&identity).unwrap();
        }
        let store = Store::open(&path).unwrap();
        // Reopening preserves database provenance and committed facts. Neither
        // the historical receipt nor an unchanged observation authorizes resume.
        assert!(store.matches_embedded_settlement_issuer(&identity, &committed_receipt));
        assert!(matches!(
            store.begin_selected_embedded_inference(&identity, &old_selection),
            Err(StoreError::InferenceBlocked { block }) if block == committed_block
        ));
        let reopened_selection = store.select_embedded_round(&identity).unwrap();
        assert!(
            matches!(store.begin_selected_embedded_inference(&identity, &reopened_selection), Err(StoreError::InferenceBlocked { block }) if block == committed_block)
        );
        assert_eq!(
            store.embedded_inference_state(&identity).unwrap(),
            crate::embedding::HostInferenceState::Blocked {
                block: committed_block.clone()
            }
        );
        assert_eq!(
            store.agent(&agent).unwrap().unwrap().head_request,
            Some(request.clone())
        );
        assert_eq!(
            store
                .events(Some(&request))
                .unwrap()
                .iter()
                .filter(|event| event.kind == "request_failed")
                .count(),
            1
        );
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn pages_exact_items_and_identifies_large_item_without_skipping_it() {
        let store = Store::memory().unwrap();
        let request = RequestId("history-page".into());
        store.create_request(&request, None, "/root").unwrap();
        let first = Item(json!({"type":"message","role":"user","content":"first"}));
        let large =
            Item(json!({"type":"message","role":"user","content":"z".repeat(MAX_HISTORY_BYTES)}));
        let last = Item(json!({"type":"message","role":"user","content":"last"}));
        store
            .append_items(&request, &[first.clone(), large, last.clone()])
            .unwrap();

        let page = store.history_page(&request, 0, 100).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].item, first);
        assert_eq!(page.next_offset, Some(1));
        let oversized = page.oversized_item.unwrap();
        assert_eq!(oversized.position, 1);
        assert_eq!(oversized.skip_offset, 2);
        assert_eq!(oversized.hash.len(), 64);
        assert!(oversized.byte_len > ITEM_BUDGET);

        let blocked = store.history_page(&request, 1, 100).unwrap();
        assert!(blocked.items.is_empty());
        assert_eq!(blocked.next_offset, Some(1));
        assert_eq!(blocked.oversized_item.unwrap().hash, oversized.hash);
        let skipped = store.history_page(&request, 2, 100).unwrap();
        assert_eq!(skipped.items.len(), 1);
        assert_eq!(skipped.items[0].item, last);
        assert_eq!(skipped.next_offset, None);
    }

    #[test]
    fn count_limit_and_missing_request_are_explicit() {
        let store = Store::memory().unwrap();
        let request = RequestId("count-page".into());
        store.create_request(&request, None, "/root").unwrap();
        store
            .append_items(
                &request,
                &[
                    Item(json!({"type":"message","content":"one"})),
                    Item(json!({"type":"message","content":"two"})),
                ],
            )
            .unwrap();
        let page = store.history_page(&request, 0, 1).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_offset, Some(1));
        assert!(matches!(
            store.history_page(&RequestId("missing".into()), 0, 1),
            Err(StoreError::MissingRequest(_))
        ));
    }

    #[test]
    fn page_limits_serialized_response_bytes() {
        let store = Store::memory().unwrap();
        let request = RequestId("byte-page".into());
        store.create_request(&request, None, "/root").unwrap();
        let items: Vec<_> = (0..100).map(|index| Item(json!({
            "type":"message", "role":"user", "content":format!("{index}:{}", "x".repeat(3000))
        }))).collect();
        store.append_items(&request, &items).unwrap();
        let page = store.history_page(&request, 0, 100).unwrap();
        assert!(page.items.len() < 100);
        assert!(page.next_offset.is_some());
        assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_HISTORY_BYTES);
    }

    #[test]
    fn item_that_fits_a_fresh_page_is_not_marked_oversized() {
        let store = Store::memory().unwrap();
        let request = RequestId("fresh-page".into());
        store.create_request(&request, None, "/root").unwrap();
        let first = Item(json!({"type":"message","content":"a".repeat(150_000)}));
        let second = Item(json!({"type":"message","content":"b".repeat(150_000)}));
        store
            .append_items(&request, &[first.clone(), second.clone()])
            .unwrap();
        let page = store.history_page(&request, 0, 100).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].item, first);
        assert_eq!(page.next_offset, Some(1));
        assert!(page.oversized_item.is_none());

        let next = store.history_page(&request, 1, 100).unwrap();
        assert_eq!(next.items.len(), 1);
        assert_eq!(next.items[0].item, second);
        assert_eq!(next.next_offset, None);
        assert!(next.oversized_item.is_none());
    }
}

#[cfg(test)]
mod interruption_fencing_tests {
    use super::*;
    use crate::{embedding::HostIdentity, model::AgentPath, transport::StreamInterruption};
    #[test]
    fn interrupted_publication_is_fenced_and_survives_store_reopen_without_settlement() {
        let path = std::env::temp_dir().join(format!(
            "interrupted-frontier-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let identity = HostIdentity {
            run: "interrupted".into(),
            actor: AgentPath("/root".into()),
            incarnation: "1".into(),
        };
        let request = RequestId("pending".into());
        {
            let store = Store::open(&path).unwrap();
            store.bind_embedded_actor(&identity, None).unwrap();
            store
                .write_embedded_request(&identity, &request, None, &[], Default::default())
                .unwrap();
            let mut stale = identity.clone();
            stale.incarnation = "0".into();
            assert!(
                store
                    .record_interrupted_model_request(
                        &request,
                        StreamInterruption::MissingCompletion,
                        Some((&stale, None))
                    )
                    .is_err()
            );
            assert!(
                !store
                    .record_interrupted_model_request(
                        &request,
                        StreamInterruption::MissingCompletion,
                        Some((&identity, Some(&RequestId("stale".into()))))
                    )
                    .unwrap()
                    .was_recorded()
            );
            store.lock().unwrap().execute_batch("CREATE TRIGGER reject_interruption BEFORE INSERT ON events WHEN NEW.kind='model_interrupted' BEGIN SELECT RAISE(ABORT,'refuse'); END;").unwrap();
            assert!(
                store
                    .record_interrupted_model_request(
                        &request,
                        StreamInterruption::MissingCompletion,
                        Some((&identity, None))
                    )
                    .is_err()
            );
            assert!(store.events(Some(&request)).unwrap().is_empty());
            store
                .lock()
                .unwrap()
                .execute_batch("DROP TRIGGER reject_interruption")
                .unwrap();
            assert!(
                store
                    .record_interrupted_model_request(
                        &request,
                        StreamInterruption::MissingCompletion,
                        Some((&identity, None))
                    )
                    .unwrap()
                    .was_recorded()
            );
            // Emulate the previous v9 outcome index at a durable reopen cut.
            store.lock().unwrap().execute_batch("DROP INDEX events_model_outcomes_recent; CREATE INDEX events_model_settled_recent ON events(id DESC,request_id) WHERE kind IN ('model_turn','request_failed');").unwrap();
        }
        let store = Store::open(&path).unwrap();
        let frontier = store.embedded_round_frontier(&identity).unwrap();
        assert!(frontier.settled_head.is_none());
        assert_eq!(frontier.pending_head, Some(request.clone()));
        assert_eq!(
            frontier.pending_interruption,
            Some(StreamInterruption::MissingCompletion)
        );
        let outcomes = store.model_request_outcomes(128).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            outcomes[0].interruption,
            Some(StreamInterruption::MissingCompletion)
        );
        assert!(outcomes[0].failure.is_none());
        assert_eq!(store.events(Some(&request)).unwrap().len(), 1);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }
}
