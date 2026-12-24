use super::*;
use crate::{invocation::HookAnnotation, item::ToolKind, model::CallId, store::Usage};

#[test]
fn pruning_requires_the_exact_durable_operation_and_preserves_native_ownership() {
    let store = Store::memory().unwrap();
    let mut originals = Vec::new();
    for label in ["first", "second"] {
        let request = RequestId(label.into());
        let call = CallId("reused".into());
        store
            .write_request(
                &request,
                None,
                "/root",
                &[Item(json!({
                    "type":"function_call", "call_id":call.0, "name":"read", "arguments":"{}"
                }))],
                Usage::default(),
            )
            .unwrap();
        let operation = store.claim(&call, &request).unwrap();
        store
            .write_job_output(
                &operation,
                ToolKind::Function,
                &JobOutput::Completed(Ok(json!({"full":"same original"}))),
            )
            .unwrap();
        store
            .append_operation_output(&operation, &request, &request)
            .unwrap();
        let occurrence = history(&store.lock().unwrap(), &request, true)
            .unwrap()
            .into_iter()
            .find(|item| item.output_operation.as_ref() == Some(&operation))
            .unwrap();
        originals.push((operation, occurrence));
    }
    let (operation, occurrence) = &originals[0];
    let mut candidate = crate::provider::ModelVisibleItemCandidate {
        item: Item::tool_output(
            &operation.call,
            ToolKind::Function,
            &JobOutput::Completed(Ok(json!("short"))),
        ),
        result_event: -1,
        annotation_event: -1,
    };
    assert!(matches!(
        store.qualify_model_visible_item(occurrence, &candidate),
        Err(StoreError::Context(ContextError::Replay(
            ContextReplayRejection::InvalidMembership
        )))
    ));

    let foreign = store
        .record_event(
            Some(&originals[1].0.request),
            "model_tool_result",
            &json!({"operation":originals[1].0,"output":originals[1].1.item}),
        )
        .unwrap();
    candidate.result_event = foreign;
    candidate.annotation_event = store
        .record_event(
            Some(&operation.request),
            "model_tool_annotation",
            &json!({"ordinal":foreign,"annotation":HookAnnotation::Pruned {
                replacement:json!("short"), annotation:"retain full output".into()
            }}),
        )
        .unwrap();
    assert!(matches!(
        store.qualify_model_visible_item(occurrence, &candidate),
        Err(StoreError::Context(ContextError::Replay(
            ContextReplayRejection::InvalidMembership
        )))
    ));

    let result = store
        .record_event(
            Some(&operation.request),
            "model_tool_result",
            &json!({"operation":operation,"output":occurrence.item}),
        )
        .unwrap();
    candidate.result_event = result;
    candidate.annotation_event = store
        .record_event(
            Some(&operation.request),
            "model_tool_annotation",
            &json!({"ordinal":result,"annotation":HookAnnotation::Pruned {
                replacement:json!("short"), annotation:"retain full output".into()
            }}),
        )
        .unwrap();
    let (rendered, qualified) = store
        .qualify_model_visible_item(occurrence, &candidate)
        .unwrap()
        .into_parts();
    assert_eq!(rendered, candidate.item);
    assert_eq!(qualified.origin, occurrence.origin);
    assert_eq!(qualified.hash, occurrence.hash);
    assert_eq!(qualified.output_operation, occurrence.output_operation);
    assert_eq!(qualified.item, occurrence.item);
    assert_eq!(
        store.replay_output_operation(operation).unwrap(),
        Some(occurrence.item.clone())
    );

    let canonical = history(&store.lock().unwrap(), &operation.request, true).unwrap();
    let mut selected = canonical.clone();
    *selected
        .iter_mut()
        .find(|item| item.output_operation.as_ref() == Some(operation))
        .unwrap() = qualified.clone();
    let aligned = selected.iter().cloned().map(Some).collect::<Vec<_>>();
    let request = crate::transport::ResponsesRequest {
        input: selected
            .iter()
            .map(project_context_note)
            .collect::<Result<Vec<_>>>()
            .unwrap(),
        instructions: "fixed".into(),
        tools: vec![].into(),
        tools_allowed: None,
        model: "offline".into(),
        pinned_effort: crate::model::Effort::Low,
        session_id: "test".into(),
        prompt_cache_comparison: None,
    };
    let hashes = vec![None; request.input.len()];
    // The raw owner cannot admit an unpersisted overlay, even when its bytes are plausible.
    assert!(matches!(
        store.seal_replay_request_with_occurrences(
            &operation.request,
            &request,
            &hashes,
            None,
            &aligned
        ),
        Err(StoreError::OperationOriginMismatch)
    ));
    let make_projection = || {
        checked_projection(
            &store.lock().unwrap(),
            &operation.request,
            &selected,
            Some(&request.model),
            None,
            Some((
                crate::transport::ResponsesRoute::ChatGptPlan,
                crate::transport::ResponsesProtocol::Standard,
            )),
            None,
        )
        .unwrap()
    };
    store
        .seal_replay_request_with_checked_projection(
            &operation.request,
            &request,
            &hashes,
            None,
            &aligned,
            make_projection(),
        )
        .unwrap();
    let foreign_store = Store::memory().unwrap();
    assert!(matches!(
        foreign_store.seal_replay_request_with_checked_projection(
            &operation.request,
            &request,
            &hashes,
            None,
            &aligned,
            make_projection()
        ),
        Err(StoreError::OperationOriginMismatch)
    ));
    assert!(matches!(
        store.seal_replay_request_with_checked_projection(
            &originals[1].0.request,
            &request,
            &hashes,
            None,
            &aligned,
            make_projection()
        ),
        Err(StoreError::OperationOriginMismatch)
    ));
    let mut unrelated = aligned.clone();
    unrelated
        .iter_mut()
        .flatten()
        .find(|item| item.output_operation.as_ref() == Some(operation))
        .unwrap()
        .origin = originals[1].1.origin.clone();
    assert!(
        store
            .seal_replay_request_with_checked_projection(
                &operation.request,
                &request,
                &hashes,
                None,
                &unrelated,
                make_projection()
            )
            .is_err()
    );
    let unchanged = crate::transport::ResponsesRequest {
        input: canonical
            .iter()
            .map(project_context_note)
            .collect::<Result<Vec<_>>>()
            .unwrap(),
        ..request.clone()
    };
    store
        .seal_replay_request_with_occurrences(
            &operation.request,
            &unchanged,
            &hashes,
            None,
            &canonical.iter().cloned().map(Some).collect::<Vec<_>>(),
        )
        .unwrap();

    // An exact selected pair cannot borrow an older valid same-byte annotation.
    let wrong_result = store
        .record_event(
            Some(&operation.request),
            "model_tool_result",
            &json!({"operation":originals[1].0,"output":occurrence.item}),
        )
        .unwrap();
    let wrong_annotation = store
        .record_event(
            Some(&operation.request),
            "model_tool_annotation",
            &json!({"ordinal":wrong_result,"annotation":HookAnnotation::Pruned {
                replacement:json!("short"), annotation:"same visible bytes".into()
            }}),
        )
        .unwrap();
    let mut wrong_selection = candidate.clone();
    wrong_selection.result_event = wrong_result;
    wrong_selection.annotation_event = wrong_annotation;
    assert!(matches!(
        store.qualify_model_visible_item(occurrence, &wrong_selection),
        Err(StoreError::Context(ContextError::Replay(
            ContextReplayRejection::InvalidMembership
        )))
    ));
    assert_eq!(
        store
            .qualify_model_visible_item(occurrence, &candidate)
            .unwrap()
            .into_parts()
            .0,
        candidate.item
    );

    // Discovery ignores additional metadata on unrelated pairs. Explicitly
    // selecting that same pair still checks the closed event schema.
    store
        .lock()
        .unwrap()
        .execute(
            "UPDATE events SET payload=json_set(payload,'$.extra',1) WHERE id=?1",
            [wrong_annotation],
        )
        .unwrap();
    assert_eq!(
        store
            .model_output_projection(operation)
            .unwrap()
            .unwrap()
            .item,
        candidate.item
    );
    assert!(matches!(
        store.qualify_model_visible_item(occurrence, &wrong_selection),
        Err(StoreError::Json(_))
    ));
    store
        .lock()
        .unwrap()
        .execute(
            "UPDATE events SET payload=json_set(payload,'$.extra',1) WHERE id=?1",
            [candidate.result_event],
        )
        .unwrap();
    assert!(matches!(
        store.project_retained_outputs(std::slice::from_ref(occurrence)),
        Err(StoreError::Json(_))
    ));
    store
        .lock()
        .unwrap()
        .execute(
            "UPDATE events SET payload=json_remove(payload,'$.extra') WHERE id=?1",
            [candidate.result_event],
        )
        .unwrap();

    let mut forged = candidate.clone();
    forged.item.0["call_id"] = json!("other");
    assert!(matches!(
        store.qualify_model_visible_item(occurrence, &forged),
        Err(StoreError::Context(ContextError::Replay(
            ContextReplayRejection::InvalidMembership
        )))
    ));
}

#[test]
fn retained_projection_batches_exact_issuers_and_refuses_stale_evidence() {
    use crate::provider::OutputFormat;
    use crate::store::output_publication::LEDGER_READS;
    use crate::store::result_inspection::MODEL_EVENT_READS;
    let store = Store::memory().unwrap();
    let call = CallId("same-wire-id".into());
    let identity = store.standalone_identity(AgentPath("/root".into()));
    let mut heads = vec![RequestId("empty".into())];
    store
        .write_request(&heads[0], None, "/root", &[], Usage::default())
        .unwrap();
    let mut batch = Vec::new();
    let mut expected = Vec::new();
    for index in 0..128 {
        let label = format!("projection-{index}");
        let request = RequestId(label.clone());
        store
            .write_request(
                &request,
                heads.last(),
                "/root",
                &[Item(json!({
                    "type":"function_call", "call_id":call.0, "name":"read", "arguments":"{}"
                }))],
                Usage::default(),
            )
            .unwrap();
        let operation = store.claim(&call, &request).unwrap();
        let format = if index == 2 {
            OutputFormat::LegacyOpaque
        } else {
            OutputFormat::NativeReceiptV1
        };
        store
            .write_job_output_with_format(
                &operation,
                ToolKind::Function,
                &JobOutput::Completed(Ok(json!({"common":true}))),
                format,
            )
            .unwrap();
        store
            .append_operation_output(&operation, &request, &request)
            .unwrap();
        let occurrence = request_occurrences(&store.lock().unwrap(), &request)
            .unwrap()
            .into_iter()
            .find(|row| row.output_operation.as_ref() == Some(&operation))
            .unwrap();
        if index != 2 {
            if index == 0 {
                assert!(matches!(
                    store.project_retained_outputs(std::slice::from_ref(&occurrence)),
                    Err(StoreError::MissingModelOutputProjection { operation: missing }) if missing == operation
                ));
            }
            store
                .publish_model_output_projection(&operation, json!(label))
                .unwrap();
        }
        expected.push(
            store
                .model_output_projection(&operation)
                .unwrap()
                .map(|candidate| {
                    store
                        .qualify_model_visible_item(&occurrence, &candidate)
                        .unwrap()
                        .into_parts()
                }),
        );
        batch.push(occurrence);
        heads.push(request);
    }
    assert_eq!(batch[0].item, batch[1].item);
    assert_ne!(
        expected[0].as_ref().unwrap().0,
        expected[1].as_ref().unwrap().0
    );
    assert!(expected[2].is_none());
    for count in [0, 10, 60, 128] {
        LEDGER_READS.with(|reads| reads.set(0));
        let history = store
            .context_request_state(&heads[count], &identity)
            .unwrap();
        assert_eq!(LEDGER_READS.with(|reads| reads.get()), 1);
        assert_eq!(history.history.len(), count * 2);
        let outputs = history
            .occurrences
            .into_iter()
            .flatten()
            .filter(|row| row.output_operation.is_some())
            .collect::<Vec<_>>();
        assert_eq!(outputs, batch[..count]);
        LEDGER_READS.with(|reads| reads.set(0));
        MODEL_EVENT_READS.with(|reads| reads.set(0));
        let projected = store.project_retained_outputs(&outputs).unwrap();
        let batches = usize::from(count != 0);
        assert_eq!(LEDGER_READS.with(|reads| reads.get()), batches);
        assert_eq!(MODEL_EVENT_READS.with(|reads| reads.get()), batches);
        assert_eq!(
            projected
                .into_iter()
                .map(|row| row.map(CheckedModelItemProjection::into_parts))
                .collect::<Vec<_>>(),
            expected[..count],
        );
    }

    // One operation can be retained twice with different visible bodies.
    // Its ordinary presenter must never overwrite an explicit local edit.
    let mut edited = batch[0].clone();
    set_overlay(
        &mut edited,
        &ContextTextSelector::ToolResultText,
        "reading note",
    )
    .unwrap();
    let mixed = store
        .project_retained_outputs(&[batch[0].clone(), edited.clone()])
        .unwrap();
    assert!(mixed[0].is_some());
    assert!(mixed[1].is_none());
    assert_eq!(project_bodies(&edited).unwrap().0["output"], "reading note");
    assert_eq!(edited.item, batch[0].item);

    MODEL_EVENT_READS.with(|reads| reads.set(0));
    let edited_only = store
        .project_retained_outputs(std::slice::from_ref(&edited))
        .unwrap();
    assert!(edited_only[0].is_none());
    assert_eq!(MODEL_EVENT_READS.with(|reads| reads.get()), 0);
    edited.origin = batch[1].origin.clone();
    assert!(matches!(
        store.project_retained_outputs(&[edited]),
        Err(StoreError::InconsistentOutputPublication { .. })
    ));

    let mut crossed = batch.clone();
    crossed[0].origin = batch[1].origin.clone();
    assert!(matches!(
        store.project_retained_outputs(&crossed),
        Err(StoreError::InconsistentOutputPublication { .. })
    ));

    // A retained publication and its annotation cannot substitute for the
    // original settlement. With no matching claim there is nothing for
    // the provider to select, even with retained events for that operation.
    store
        .lock()
        .unwrap()
        .execute(
            "UPDATE claims SET state='pending' WHERE request_id IN ('projection-2','projection-3')",
            [],
        )
        .unwrap();
    for row in &batch[2..4] {
        assert!(
            store
                .model_output_projection(row.output_operation.as_ref().unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .project_retained_outputs(std::slice::from_ref(row))
                .unwrap()[0]
                .is_none()
        );
    }
    store
        .lock()
        .unwrap()
        .execute(
            "UPDATE claims SET output_hash=?1 WHERE request_id='projection-1'",
            [&batch[2].hash.0],
        )
        .unwrap();
    assert!(matches!(
        store.project_retained_outputs(&batch),
        Err(StoreError::OperationOriginMismatch)
    ));

    let operation = batch[0].output_operation.as_ref().unwrap();
    let foreign = store.standalone_identity(AgentPath("/foreign".into()));
    store.lock().unwrap().execute(
        "INSERT INTO claims(origin,origin_request_id,call_id,request_id,state) VALUES(?1,?2,?3,?2,'pending')",
        params![serde_json::to_string(&foreign).unwrap(),operation.request.0,call.0],
    ).unwrap();
    assert!(matches!(
        store.project_retained_outputs(&batch[..1]),
        Err(StoreError::AmbiguousReplayCall { .. })
    ));
    assert!(matches!(
        store.context_request_state(&operation.request, &operation.origin),
        Err(StoreError::AmbiguousReplayCall { .. })
    ));
}
