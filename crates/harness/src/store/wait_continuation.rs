//! Replay continuation authority is bounded by the next immutable issued window.
use super::{RecordedReplayTurn, Result, Store, StoreError};
use crate::{
    item::{Item, ItemHash},
    model::OperationId,
};

#[derive(Clone, Debug)]
pub(crate) struct RecordedWaitContinuation {
    local: OperationId,
    original: OperationId,
    output_hash: ItemHash,
    issued_cut: Vec<ItemHash>,
    items: Vec<Item>,
}

fn hash(item: &Item) -> Result<ItemHash> {
    Ok(ItemHash(
        blake3::hash(&serde_json::to_vec(item)?)
            .to_hex()
            .to_string(),
    ))
}

impl RecordedWaitContinuation {
    pub(crate) fn into_items(self, local: &OperationId, output: &Item) -> Result<Vec<Item>> {
        if local != &self.local
            || local.call != self.original.call
            || hash(output)? != self.output_hash
        {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        }
        let mut cut = vec![self.output_hash];
        cut.extend(self.items.iter().map(hash).collect::<Result<Vec<_>>>()?);
        if cut != self.issued_cut {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        }
        Ok(self.items)
    }
}

impl Store {
    /// Only the replay owner supplies a next turn read through typed Store replay.
    /// Later history messages cannot extend the immutable issued input cut.
    pub(crate) fn replay_wait_continuation(
        &self,
        local: &OperationId,
        original: &OperationId,
        next: Option<&RecordedReplayTurn>,
    ) -> Result<Option<RecordedWaitContinuation>> {
        let invocation = self.invocation_item(&original.request, &original.call)?;
        if invocation.as_ref().map(|call| call.name.as_str()) != Some("wait_agent")
            || local.call != original.call
        {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        }
        let Some(recorded) = self.replay_tool_output_operation(original)? else {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        };
        let history = {
            let c = self.lock()?;
            let history = super::context::request_occurrences(&c, &original.request)?;
            super::context::validate_canonical_history(&c, &history)?;
            history
        };
        let outputs = history
            .iter()
            .enumerate()
            .filter(|(_, occurrence)| occurrence.output_operation.as_ref() == Some(original))
            .collect::<Vec<_>>();
        let [(position, output)] = outputs.as_slice() else {
            // An interrupted claim can be retained before its synthetic Item is
            // attached; that tombstone has no message continuation authority.
            if outputs.is_empty() && recorded.terminal == super::TerminalOutcome::Interrupted {
                return Ok(None);
            }
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        };
        if output.item != recorded.item {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        }
        let following = history[position + 1..]
            .iter()
            .map(|occurrence| &occurrence.item)
            .take_while(|item| item.0["type"] == "message")
            .collect::<Vec<_>>();
        let Some(next) = next else {
            if following.is_empty() {
                return Ok(None);
            }
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        };
        // A caller cannot turn a reconstructed or edited view into authority.
        // Match the cut against the immutable reference event owned by Store.
        let records = {
            let c = self.lock()?;
            let descendant: bool = c.query_row(
                "WITH RECURSIVE ancestry(id) AS (SELECT ?1 UNION ALL SELECT r.parent_id FROM requests r JOIN ancestry a ON r.id=a.id WHERE r.parent_id IS NOT NULL) SELECT EXISTS(SELECT 1 FROM ancestry WHERE id=?2) AND (SELECT branch FROM requests WHERE id=?1)=(SELECT branch FROM requests WHERE id=?2)",
                rusqlite::params![next.request.0,original.request.0], |row| row.get(0),
            )?;
            if !descendant {
                return Err(StoreError::InvalidWaitContinuation {
                    operation: local.clone(),
                });
            }
            let mut query = c.prepare("SELECT id,payload FROM events WHERE request_id=?1 AND kind='model_turn' ORDER BY id")?;
            query
                .query_map([&next.request.0], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut authorized = false;
        for (event, payload) in records {
            if next.replay_event != Some(event) {
                continue;
            }
            let issued = self.decode_replay_record(event, &payload)?;
            if issued.model_request.input == next.model_request.input
                && issued.issued_outputs == next.issued_outputs
            {
                authorized = true;
                break;
            }
        }
        if !authorized {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        }
        let Some(owners) = &next.issued_outputs else {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        };
        let positions = owners
            .iter()
            .enumerate()
            .filter_map(|(index, owner)| {
                owner
                    .as_ref()
                    .filter(|owner| owner.operation == *original && owner.origin == output.origin)
                    .map(|_| index)
            })
            .collect::<Vec<_>>();
        let [cut_start] = positions.as_slice() else {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        };
        let issued_messages = next.model_request.input[cut_start + 1..]
            .iter()
            .take_while(|item| item.0["type"] == "message")
            .collect::<Vec<_>>();
        if issued_messages.is_empty() {
            return Ok(None);
        }
        // Ephemeral wakes share the wait request. Durable inbox rows are
        // published at the next inference boundary, after the wait has settled.
        let matches = if position + 1 == history.len() {
            self.matches_wait_inbox(original, next, &issued_messages)?
        } else {
            following.starts_with(&issued_messages)
        };
        if !matches {
            return Err(StoreError::InvalidWaitContinuation {
                operation: local.clone(),
            });
        }
        let items = issued_messages.into_iter().cloned().collect::<Vec<_>>();
        let output_hash = hash(&recorded.item)?;
        let mut issued_cut = vec![output_hash.clone()];
        issued_cut.extend(items.iter().map(hash).collect::<Result<Vec<_>>>()?);
        Ok(Some(RecordedWaitContinuation {
            local: local.clone(),
            original: original.clone(),
            output_hash,
            issued_cut,
            items,
        }))
    }

    /// A matching message body alone cannot transfer a successor's content.
    /// Require the direct successor's original, ordered envelope publications
    /// at the exact prefix positions, before its recorded model response.
    fn matches_wait_inbox(
        &self,
        original: &OperationId,
        next: &RecordedReplayTurn,
        messages: &[&Item],
    ) -> Result<bool> {
        let c = self.lock()?;
        let mut query = c.prepare(
            "SELECT ri.position, ri.item_hash, e.id
             FROM requests r JOIN request_items ri ON ri.request_id=r.id
             JOIN events p ON p.request_id=r.id AND p.kind='chat_message'
                AND json_extract(p.payload,'$.position')=ri.position
                AND json_extract(p.payload,'$.hash')=ri.item_hash
             JOIN envelopes e ON e.id=json_extract(p.payload,'$.envelopeId')
                AND e.recipient=r.branch AND e.delivered_request=r.id AND e.item_hash=ri.item_hash
             WHERE r.id=?1 AND r.parent_id=?2 AND p.id<?3 AND ri.position<?4
                AND ri.source_request IS NULL AND ri.source_position IS NULL
                AND ri.context_note=0 AND ri.context_overlays IS NULL
             ORDER BY ri.position",
        )?;
        let mut rows = query.query(rusqlite::params![
            next.request.0,
            original.request.0,
            next.replay_event,
            messages.len()
        ])?;
        let mut previous = 0;
        for (position, item) in messages.iter().enumerate() {
            let Some(row) = rows.next()? else {
                return Ok(false);
            };
            let envelope = row.get::<_, i64>(2)?;
            if row.get::<_, usize>(0)? != position
                || row.get::<_, String>(1)? != hash(item)?.0
                || envelope <= previous
            {
                return Ok(false);
            }
            previous = envelope;
        }
        Ok(rows.next()?.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        item::ToolKind,
        model::{CallId, Effort, RequestId},
        transport::{ResponsesRequest, ResponsesTurn, Usage},
        turn::JobOutput,
    };
    use serde_json::json;

    enum Wake {
        Absent,
        Inline,
        Inbox,
    }

    fn fixture(
        wake: Wake,
    ) -> (
        Store,
        OperationId,
        OperationId,
        RecordedReplayTurn,
        Item,
        Item,
    ) {
        let store = Store::memory().unwrap();
        let source = RequestId("wait-source".into());
        let next = RequestId("wait-next".into());
        let local_request = RequestId("replay-local".into());
        store.create_request(&source, None, "/root").unwrap();
        store.create_request(&next, Some(&source), "/root").unwrap();
        store
            .create_request(&local_request, None, "/replay")
            .unwrap();
        let call = CallId("wait-id".into());
        let invocation = Item(
            json!({"type":"function_call","name":"wait_agent","call_id":call.0,"arguments":"{}"}),
        );
        store.append_items(&source, &[invocation.clone()]).unwrap();
        let original = store.claim(&call, &source).unwrap();
        let local = store.operation_for_request(&local_request, &call).unwrap();
        let terminal = JobOutput::Completed(Ok(json!({"resumed_by":"user_input"})));
        let output = Item::tool_output(&call, ToolKind::Function, &terminal);
        store
            .write_job_output(&original, ToolKind::Function, &terminal)
            .unwrap();
        let message = Item::user_text("recorded wake");
        let mut input = vec![invocation, output.clone()];
        store
            .append_operation_output(&original, &source, &source)
            .unwrap();
        match wake {
            Wake::Absent => {}
            Wake::Inline => {
                store
                    .append_items(&source, std::slice::from_ref(&message))
                    .unwrap();
                input.push(message.clone());
            }
            Wake::Inbox => {
                store
                    .add_envelope("/operator", "/root", "AtBoundary", &message, None)
                    .unwrap();
                input.extend(
                    store
                        .append_unread_envelopes(&crate::model::AgentPath("/root".into()), &next)
                        .unwrap(),
                );
            }
        }
        let request = ResponsesRequest {
            input,
            instructions: String::new(),
            tools: vec![].into(),
            tools_allowed: None,
            model: "test".into(),
            pinned_effort: Effort::Low,
            session_id: "test".into(),
            prompt_cache_comparison: None,
        };
        let occurrences = store
            .history_occurrences(&next)
            .unwrap()
            .into_iter()
            .map(Some)
            .collect::<Vec<_>>();
        let issued = store
            .seal_replay_request_with_occurrences(
                &next,
                &request,
                &vec![None; request.input.len()],
                None,
                &occurrences,
            )
            .unwrap();
        store
            .record_issued_replay_turn(
                &next,
                issued,
                &ResponsesTurn {
                    response_id: "next".into(),
                    items: vec![],
                    usage: Usage::default(),
                },
            )
            .unwrap();
        let next = store.replay_turns(&next).unwrap().remove(0);
        (store, local, original, next, output, message)
    }

    #[test]
    fn durable_wait_requires_the_issued_successor_envelope_publication() {
        for corruption in [
            "UPDATE envelopes SET delivered_request=NULL WHERE delivered_request=?1",
            "UPDATE events SET payload=json_set(payload,'$.envelopeId',NULL)
             WHERE request_id=?1 AND kind='chat_message'",
        ] {
            let (store, local, original, next, output, message) = fixture(Wake::Inbox);
            let witness = store
                .replay_wait_continuation(&local, &original, Some(&next))
                .unwrap()
                .unwrap();
            assert_eq!(witness.into_items(&local, &output).unwrap(), vec![message]);
            assert_eq!(
                store
                    .lock()
                    .unwrap()
                    .execute(corruption, [&next.request.0])
                    .unwrap(),
                1
            );
            assert!(matches!(
                store.replay_wait_continuation(&local, &original, Some(&next)),
                Err(StoreError::InvalidWaitContinuation { .. })
            ));
        }
    }

    #[test]
    fn immutable_issued_cut_excludes_later_history_messages() {
        let (store, local, original, next, output, message) = fixture(Wake::Inline);
        let late = Item(json!({"type":"message","role":"user","content":"late mutation"}));
        store.append_items(&original.request, &[late]).unwrap();
        let witness = store
            .replay_wait_continuation(&local, &original, Some(&next))
            .unwrap()
            .unwrap();
        assert_eq!(witness.into_items(&local, &output).unwrap(), vec![message]);
    }

    #[test]
    fn late_message_cannot_enlarge_an_empty_issued_continuation() {
        let (store, local, original, next, _, message) = fixture(Wake::Absent);
        store.append_items(&original.request, &[message]).unwrap();
        assert!(
            store
                .replay_wait_continuation(&local, &original, Some(&next))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn wait_continuation_stops_at_first_non_message() {
        let (store, local, original, next, output, message) = fixture(Wake::Inline);
        let late = Item(json!({"type":"message","role":"user","content":"after parallel output"}));
        store
            .append_items(
                &original.request,
                &[
                    Item(json!({"type":"function_call","call_id":"other","name":"other","arguments":"{}"})),
                    late.clone(),
                ],
            )
            .unwrap();
        let witness = store
            .replay_wait_continuation(&local, &original, Some(&next))
            .unwrap()
            .unwrap();
        assert_eq!(witness.into_items(&local, &output).unwrap(), vec![message]);
    }

    #[test]
    fn edited_next_request_cannot_issue_continuation_authority() {
        let (store, local, original, mut next, _, _) = fixture(Wake::Inline);
        next.model_request.input.push(Item(
            json!({"type":"message","role":"user","content":"forged cut"}),
        ));
        assert!(matches!(
            store.replay_wait_continuation(&local, &original, Some(&next)),
            Err(StoreError::InvalidWaitContinuation { .. })
        ));
    }

    #[test]
    fn wait_continuation_refuses_duplicate_output_or_missing_cut() {
        let (store, local, original, next, _, _) = fixture(Wake::Inline);
        assert!(
            store
                .replay_wait_continuation(&local, &original, None)
                .is_err()
        );
        let c = store.lock().unwrap();
        let row: (String, String) = c.query_row("SELECT item_hash,output_operation FROM request_items WHERE request_id=?1 AND position=1", [&original.request.0], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
        c.execute("INSERT INTO request_items(request_id,position,item_hash,output_operation) VALUES(?1,3,?2,?3)", rusqlite::params![original.request.0,row.0,row.1]).unwrap();
        drop(c);
        assert!(
            store
                .replay_wait_continuation(&local, &original, Some(&next))
                .is_err()
        );
    }

    #[test]
    fn wait_continuation_is_bound_to_local_operation_and_exact_output() {
        let (store, local, original, next, output, _) = fixture(Wake::Inline);
        let witness = store
            .replay_wait_continuation(&local, &original, Some(&next))
            .unwrap()
            .unwrap();
        let mut foreign = local.clone();
        foreign.request = RequestId("foreign".into());
        assert!(witness.clone().into_items(&foreign, &output).is_err());
        assert!(
            witness
                .into_items(&local, &Item(json!({"changed":true})))
                .is_err()
        );
    }
    #[test]
    fn issued_wait_cut_keeps_original_owner_after_equal_late_output() {
        let (store, local, original, next, output, message) = fixture(Wake::Inline);
        store.append_items(&next.request, &[Item(json!({"type":"function_call","name":"wait_agent","call_id":original.call.0,"arguments":"{}"}))]).unwrap();
        let other = store.claim(&original.call, &next.request).unwrap();
        store
            .write_output(&other, &output, super::super::TerminalOutcome::Success)
            .unwrap();
        store
            .append_operation_output(&other, &next.request, &next.request)
            .unwrap();
        assert_ne!(other, original);
        let continuation = store
            .replay_wait_continuation(&local, &original, Some(&next))
            .unwrap()
            .unwrap();
        assert_eq!(
            continuation.into_items(&local, &output).unwrap(),
            vec![message]
        );
        let outputs = store
            .recovery_history(&next.request)
            .unwrap()
            .into_iter()
            .filter_map(|record| record.output)
            .collect::<Vec<_>>();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].item, outputs[1].item);
        assert_ne!(outputs[0].operation, outputs[1].operation);
    }
    #[test]
    fn historical_issued_cut_is_readable_but_cannot_issue_wait_authority() {
        let (store, local, original, next, _, _) = fixture(Wake::Inline);
        let event = next.replay_event.unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(&store.events(Some(&next.request)).unwrap()[0].payload).unwrap();
        value["issued"].as_object_mut().unwrap().remove("outputs");
        let payload = serde_json::to_string(&value).unwrap();
        store
            .lock()
            .unwrap()
            .execute(
                "UPDATE events SET payload=?2 WHERE id=?1",
                rusqlite::params![event, payload],
            )
            .unwrap();
        let old = store.replay_turns(&next.request).unwrap().remove(0);
        assert_eq!(old.model_request.input, next.model_request.input);
        assert!(old.issued_outputs.is_none());
        assert!(matches!(
            store.replay_wait_continuation(&local, &original, Some(&old)),
            Err(StoreError::InvalidWaitContinuation { .. })
        ));
        assert_eq!(
            store.events(Some(&next.request)).unwrap()[0].payload,
            payload
        );
    }

    #[test]
    fn edited_ownership_cannot_borrow_an_authentic_issued_input() {
        let (store, local, original, mut next, _, _) = fixture(Wake::Inline);
        next.issued_outputs.as_mut().unwrap()[1]
            .as_mut()
            .unwrap()
            .operation
            .request = next.request.clone();
        assert!(matches!(
            store.replay_wait_continuation(&local, &original, Some(&next)),
            Err(StoreError::InvalidWaitContinuation { .. })
        ));
    }
    #[test]
    fn wait_publication_is_atomic_owned_and_retryable() {
        for crossed in [true, false] {
            let (store, local, original, next, output, message) = fixture(Wake::Inline);
            let invocation = store.items(&original.request).unwrap().remove(0);
            store
                .append_items(&local.request, &[invocation.clone()])
                .unwrap();
            store.claim_operation(&local, &local.request).unwrap();
            store
                .write_job_output(
                    &local,
                    ToolKind::Function,
                    &JobOutput::Completed(Ok(json!({"resumed_by":"user_input"}))),
                )
                .unwrap();
            let mut witness = store
                .replay_wait_continuation(&local, &original, Some(&next))
                .unwrap()
                .unwrap();
            if crossed {
                witness.local.request = RequestId("foreign".into());
            }
            let result = store.append_wait_output(
                &local,
                &local.request,
                &local.request,
                Some(witness.clone()),
            );
            if crossed {
                assert!(result.is_err());
                assert_eq!(store.items(&local.request).unwrap(), vec![invocation]);
            } else {
                assert_eq!(result.unwrap().0, output);
                let retry = store
                    .append_wait_output(&local, &local.request, &local.request, Some(witness))
                    .unwrap();
                assert!(retry.1.is_empty());
                assert_eq!(
                    store.items(&local.request).unwrap(),
                    vec![invocation, output, message]
                );
                store.recovery_history(&local.request).unwrap();
            }
        }
    }
}
