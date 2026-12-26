//! Context cuts and terminal publication share the Store connection and transaction.
use super::{Result, Store, StoreError, TerminalOutcome, embedded_round, terminal, utc_millis};
use crate::{
    context::{
        ContextBlock, ContextCommit, ContextCommitEvidence, ContextCommitReceipt, ContextDocument,
        ContextDraft, ContextError, ContextNativeKind, ContextProjectionTarget, ContextReference,
        ContextReplayRejection, ContextRequestState, ContextRole, ContextSnapshot,
        ContextTextOverlay, ContextTextSelector, ContextVisibleText, Occurrence, Origin,
        RecoveryProjectionReceipt, SnapshotSeal, StoredBlock,
    },
    item::{Item, ItemHash},
    model::{AgentPath, ConversationIdentity, OperationId, RequestId},
    turn::JobOutput,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};

mod compaction_reconciliation;
mod portability_note;
mod retained_exchange;
pub(super) mod retention;
mod transactions;
pub(super) use compaction_reconciliation::{CompactionItem, reconcile as reconcile_compaction};

/// A request's recorded model-response state, independent of timestamp availability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmbeddedModelResponseState {
    InProgress,
    Completed {
        response_id: Option<String>,
    },
    Interrupted,
    /// Retained or synthetic context without an original model-response observation.
    Unknown,
}

/// Effective history and response observations from one exact binding and SQLite snapshot.
#[derive(Clone, Debug)]
pub struct EmbeddedConversationHistory {
    pub head: Option<RequestId>,
    pub history: Vec<(RequestId, ItemHash, Item)>,
    pub responses: HashMap<RequestId, EmbeddedModelResponseState>,
}

#[derive(Default, Serialize, Deserialize)]
struct InferenceState {
    generation: u64,
    model: Option<String>,
    #[serde(default)]
    route: Option<crate::transport::ResponsesRoute>,
    #[serde(default)]
    protocol: Option<crate::transport::ResponsesProtocol>,
    // Version 3 retains exact selected transport evidence. Versions 1/2 have
    // no profile and cannot grant plaintext reasoning edit authority.
    #[serde(default)]
    native_transport: Option<crate::transport::NativeTransportContract>,
}

fn state_key(identity: &ConversationIdentity) -> Result<String> {
    Ok(format!(
        "harness:context:{}",
        serde_json::to_string(identity)?
    ))
}

fn state(c: &Connection, identity: &ConversationIdentity) -> Result<InferenceState> {
    let raw: Option<String> = c
        .query_row(
            "SELECT state FROM session_state WHERE session_id=?1",
            [state_key(identity)?],
            |r| r.get(0),
        )
        .optional()?;
    match raw {
        None => Ok(InferenceState::default()),
        Some(raw) => {
            let value: serde_json::Value = serde_json::from_str(&raw)?;
            if value["version"] != 1 && value["version"] != 2 && value["version"] != 3 {
                return Err(ContextError::UnsupportedState.into());
            }
            let state: InferenceState = serde_json::from_value(value["state"].clone())?;
            if let Some(native) = &state.native_transport {
                native.validate().map_err(StoreError::ProviderAdmission)?;
                if (Some(native.route), Some(native.protocol)) != (state.route, state.protocol) {
                    return Err(StoreError::ProviderAdmission(
                        crate::transport::TransportError::InvalidAdmission,
                    ));
                }
            }
            if value["version"] != 3 && state.native_transport.is_some() {
                return Err(ContextError::UnsupportedState.into());
            }
            Ok(state)
        }
    }
}

fn save_state(
    tx: &Transaction<'_>,
    identity: &ConversationIdentity,
    state: &InferenceState,
) -> Result<()> {
    tx.execute("INSERT INTO session_state(session_id,state,updated_at) VALUES(?1,?2,?3) ON CONFLICT(session_id) DO UPDATE SET state=excluded.state,updated_at=excluded.updated_at", params![state_key(identity)?, json!({"version":3,"state":state}).to_string(),utc_millis()])?;
    Ok(())
}

/// Called only by the authorized exact binding transfer, in its transaction.
/// Context seals and historical operations retain their issuing incarnation.
pub(super) fn transfer_embedded_state(
    tx: &Transaction<'_>,
    predecessor: &crate::embedding::HostIdentity,
    successor: &crate::embedding::HostIdentity,
) -> Result<()> {
    let identity = |host: &crate::embedding::HostIdentity| ConversationIdentity::Embedded {
        run: host.run.clone(),
        actor: host.actor.clone(),
        incarnation: host.incarnation.clone(),
    };
    let predecessor = identity(predecessor);
    let successor = identity(successor);
    save_state(tx, &successor, &state(tx, &predecessor)?)?;
    tx.execute(
        "DELETE FROM session_state WHERE session_id=?1",
        [state_key(&predecessor)?],
    )?;
    Ok(())
}

pub(crate) fn identity_for_branch(
    c: &Connection,
    store_id: &str,
    branch: &str,
) -> Result<ConversationIdentity> {
    let binding: Option<(String, String)> = c
        .query_row(
            "SELECT run_id,incarnation FROM embedded_bindings WHERE agent_path=?1",
            [branch],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match binding {
        Some((run, incarnation)) => ConversationIdentity::Embedded {
            run,
            incarnation,
            actor: AgentPath(branch.into()),
        },
        None => ConversationIdentity::Standalone {
            store: store_id.into(),
            actor: AgentPath(branch.into()),
        },
    })
}

fn validate_identity(
    c: &Connection,
    store_id: &str,
    identity: &ConversationIdentity,
) -> Result<()> {
    if identity_for_branch(c, store_id, &identity.actor().0)? != *identity {
        return Err(StoreError::OperationOriginMismatch);
    }
    Ok(())
}

pub(crate) fn history(
    c: &Connection,
    head: &RequestId,
    boundaries: bool,
) -> Result<Vec<Occurrence>> {
    ordered_occurrences(c, &retained_history(c, head, boundaries)?)
}

/// Original occurrence positions remain durable journal identities.
pub(crate) fn retained_history(
    c: &Connection,
    head: &RequestId,
    boundaries: bool,
) -> Result<Vec<Occurrence>> {
    // Carry the requested ID across each parent edge, including dangling
    // edges. An empty request contributes no item. A missing request leaves
    // a row with a null position so the decoder can report its exact ID.
    query_occurrences(c, "WITH RECURSIVE lineage(id,depth) AS (
        SELECT ?1,0
        UNION ALL SELECT r.parent_id,l.depth+1 FROM requests r JOIN lineage l ON r.id=l.id
        WHERE r.parent_id IS NOT NULL AND (?2=0 OR NOT EXISTS(
            SELECT 1 FROM session_state s WHERE s.session_id='harness:compaction:'||l.id))
    ) SELECT l.id,ri.position,ri.item_hash,i.json,COALESCE(ri.source_request,ri.request_id),COALESCE(ri.source_position,ri.position),ri.context_sources,ri.context_note,ri.context_overlays,ri.output_operation,ri.context_pin
    FROM lineage l LEFT JOIN requests r ON r.id=l.id
    LEFT JOIN request_items ri ON ri.request_id=r.id LEFT JOIN items i ON i.hash=ri.item_hash
    WHERE r.id IS NULL OR ri.position IS NOT NULL
    ORDER BY l.depth DESC,ri.position", params![head.0, boundaries])
}

/// Provider order is issued independently of arrival order. Interleaved terminal
/// publications follow their observed provider group; already-late outputs stay late.
fn ordered_occurrences(c: &Connection, retained: &[Occurrence]) -> Result<Vec<Occurrence>> {
    let requests = retained
        .iter()
        .map(|occurrence| occurrence.origin.request.clone())
        .collect();
    let indices = super::provider_response::output_order(c, &requests)?;
    let mut slots = HashMap::<RequestId, Vec<usize>>::new();
    for (position, occurrence) in retained.iter().enumerate() {
        if indices.contains_key(&occurrence.origin) {
            slots
                .entry(occurrence.origin.request.clone())
                .or_default()
                .push(position);
        }
    }
    let mut ordered = retained.to_vec();
    let mut ends = HashMap::new();
    for (request, positions) in slots {
        let mut members = positions
            .iter()
            .map(|position| retained[*position].clone())
            .collect::<Vec<_>>();
        members.sort_by_key(|occurrence| indices[&occurrence.origin]);
        ends.insert(request, *positions.last().expect("nonempty provider group"));
        for (position, occurrence) in positions.into_iter().zip(members) {
            ordered[position] = occurrence;
        }
    }
    let mut delayed = HashMap::<usize, Vec<Occurrence>>::new();
    let mut removed = HashSet::new();
    for (position, occurrence) in ordered.iter().enumerate() {
        if let Some(operation) = &occurrence.output_operation
            && let Some(end) = ends.get(&operation.request)
            && position < *end
        {
            delayed.entry(*end).or_default().push(occurrence.clone());
            removed.insert(position);
        }
    }
    let mut result = Vec::with_capacity(ordered.len());
    for (position, occurrence) in ordered.into_iter().enumerate() {
        if !removed.contains(&position) {
            result.push(occurrence);
        }
        if let Some(outputs) = delayed.remove(&position) {
            result.extend(outputs);
        }
    }
    Ok(result)
}

pub(crate) fn request_occurrences(c: &Connection, request: &RequestId) -> Result<Vec<Occurrence>> {
    query_occurrences(c, "SELECT ri.request_id,ri.position,ri.item_hash,i.json,COALESCE(ri.source_request,ri.request_id),COALESCE(ri.source_position,ri.position),ri.context_sources,ri.context_note,ri.context_overlays,ri.output_operation,ri.context_pin
        FROM request_items ri JOIN items i ON i.hash=ri.item_hash WHERE ri.request_id=?1 ORDER BY ri.position", [&request.0])
}

pub(crate) fn validate_canonical_history(c: &Connection, history: &[Occurrence]) -> Result<()> {
    super::output_publication::validate_history(c, history).map(drop)
}

pub(super) fn occurrences_for_requests(
    c: &Connection,
    requests: &HashSet<RequestId>,
) -> Result<Vec<Occurrence>> {
    let requests = requests
        .iter()
        .map(|request| request.0.as_str())
        .collect::<Vec<_>>();
    let mut occurrences = Vec::new();
    for batch in requests.chunks(250) {
        let placeholders = std::iter::repeat_n("?", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT ri.request_id,ri.position,ri.item_hash,i.json,COALESCE(ri.source_request,ri.request_id),COALESCE(ri.source_position,ri.position),ri.context_sources,ri.context_note,ri.context_overlays,ri.output_operation,ri.context_pin FROM request_items ri JOIN items i ON i.hash=ri.item_hash WHERE ri.request_id IN ({placeholders}) ORDER BY ri.request_id,ri.position"
        );
        occurrences.extend(query_occurrences(
            c,
            &sql,
            rusqlite::params_from_iter(batch.iter()),
        )?);
    }
    Ok(occurrences)
}

pub(super) fn query_occurrences(
    c: &Connection,
    sql: &str,
    bindings: impl rusqlite::Params,
) -> Result<Vec<Occurrence>> {
    let mut query = c.prepare(sql)?;
    query
        .query_and_then(bindings, |row| -> Result<Occurrence> {
            let request = row.get::<_, String>(0)?;
            let Some(position) = row.get::<_, Option<i64>>(1)? else {
                return Err(StoreError::MissingRequest(request));
            };
            let hash = ItemHash(row.get(2)?);
            let occurrence = Occurrence {
                request: RequestId(request),
                position,
                hash: hash.clone(),
                item: serde_json::from_str(&row.get::<_, String>(3)?)?,
                origin: Origin {
                    request: RequestId(row.get(4)?),
                    position: row.get(5)?,
                    hash,
                },
                sources: row
                    .get::<_, Option<String>>(6)?
                    .map(|s| serde_json::from_str(&s))
                    .transpose()?
                    .unwrap_or_default(),
                note: row.get(7)?,
                pin: row.get(10)?,
                overlays: row
                    .get::<_, Option<String>>(8)?
                    .map(|raw| serde_json::from_str(&raw))
                    .transpose()?
                    .unwrap_or_default(),
                output_operation: row
                    .get::<_, Option<String>>(9)?
                    .map(|raw| serde_json::from_str(&raw))
                    .transpose()?,
            };
            super::output_publication::validate_occurrence(&occurrence)?;
            if occurrence.pin.is_some() && !removable_note(&occurrence) {
                return Err(ContextError::UnsupportedState.into());
            }
            Ok(occurrence)
        })?
        .collect()
}

/// Attribution is a request projection; canonical retained bytes and origin
/// references remain unchanged in the Store.
pub(super) fn project_context_note(occurrence: &Occurrence) -> Result<Item> {
    let mut item = project_bodies(occurrence)?;
    if !occurrence.note {
        return Ok(item);
    }
    let Some((_, text)) = message(&item) else {
        return Ok(item);
    };
    let sources = occurrence
        .sources
        .iter()
        .flat_map(|r| serde_json::from_str::<Vec<Origin>>(r.as_str()).unwrap_or_default())
        .map(|o| format!("{}:{}", o.request.0, o.position))
        .collect::<Vec<_>>();
    let attribution = if sources.is_empty() {
        "[Agent-authored context note]".to_string()
    } else {
        format!(
            "[Agent-authored context note; sources: {}]",
            sources.join(", ")
        )
    };
    let projected = format!("{attribution}\n{text}");
    match &mut item.0["content"] {
        serde_json::Value::String(content) => *content = projected,
        serde_json::Value::Array(parts) => parts[0]["text"] = json!(projected),
        _ => {}
    }
    Ok(item)
}

fn text_body<'a>(item: &'a Item, selector: &ContextTextSelector) -> Option<&'a str> {
    match selector {
        ContextTextSelector::MessageText { part } => {
            if item.0["type"] != "message"
                || !matches!(item.0["role"].as_str(), Some("user" | "assistant"))
            {
                return None;
            }
            match &item.0["content"] {
                serde_json::Value::String(text) if *part == 0 => Some(text),
                serde_json::Value::Array(parts) => {
                    let part = parts.get(*part as usize)?;
                    matches!(part["type"].as_str(), Some("input_text" | "output_text"))
                        .then(|| part["text"].as_str())
                        .flatten()
                }
                _ => None,
            }
        }
        ContextTextSelector::ReasoningText { part } => (item.0["type"] == "reasoning")
            .then(|| item.0["content"].as_array()?.get(*part as usize))
            .flatten()
            .filter(|part| part["type"] == "reasoning_text")
            .and_then(|part| part["text"].as_str()),
        ContextTextSelector::ToolResultText => matches!(
            item.0["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        )
        .then(|| item.0["output"].as_str())
        .flatten(),
    }
}

fn set_text_body(item: &mut Item, selector: &ContextTextSelector, text: &str) -> Result<()> {
    text_body(item, selector).ok_or(ContextError::InvalidReference)?;
    match selector {
        ContextTextSelector::MessageText { part } => match &mut item.0["content"] {
            serde_json::Value::String(body) => *body = text.into(),
            serde_json::Value::Array(parts) => parts[*part as usize]["text"] = json!(text),
            _ => unreachable!("validated message text"),
        },
        ContextTextSelector::ToolResultText => item.0["output"] = json!(text),
        ContextTextSelector::ReasoningText { part } => {
            item.0["content"][*part as usize]["text"] = json!(text);
        }
    }
    Ok(())
}

fn project_bodies(occurrence: &Occurrence) -> Result<Item> {
    let mut item = occurrence.item.clone();
    let mut seen = HashSet::new();
    for overlay in &occurrence.overlays {
        if !seen.insert(&overlay.selector) {
            return Err(ContextError::InvalidReference.into());
        }
        set_text_body(&mut item, &overlay.selector, &overlay.text)?;
        if matches!(overlay.selector, ContextTextSelector::ToolResultText) {
            // Format provenance describes the immutable canonical settlement,
            // not a derived provider-facing text body.
            if let Some(fields) = item.0.as_object_mut() {
                fields.remove("output_format");
            }
        }
    }
    Ok(item)
}

fn set_overlay(
    occurrence: &mut Occurrence,
    selector: &ContextTextSelector,
    text: &str,
) -> Result<()> {
    if occurrence.item.0.get("gemini_step").is_some() {
        return Err(ContextError::NativeEdit.into());
    }
    let original = text_body(&occurrence.item, selector).ok_or(ContextError::InvalidReference)?;
    occurrence
        .overlays
        .retain(|overlay| &overlay.selector != selector);
    if original != text {
        occurrence.overlays.push(ContextTextOverlay {
            selector: selector.clone(),
            text: text.into(),
        });
    }
    // Store overlays in selector order so repeated edits have one canonical draft.
    occurrence
        .overlays
        .sort_by_key(|overlay| match overlay.selector {
            ContextTextSelector::MessageText { part } => (0, part),
            ContextTextSelector::ToolResultText => (1, 0),
            ContextTextSelector::ReasoningText { part } => (2, part),
        });
    Ok(())
}

/// A visible tool-result edit qualified against its durable callback annotation.
/// The original occurrence and operation remain the owners of native continuity.
pub(crate) struct CheckedModelItemProjection {
    item: Item,
    occurrence: Occurrence,
}

impl CheckedModelItemProjection {
    pub(crate) fn into_parts(self) -> (Item, Occurrence) {
        (self.item, self.occurrence)
    }
}

impl Store {
    pub(crate) fn qualify_model_visible_item(
        &self,
        occurrence: &Occurrence,
        candidate: &crate::provider::ModelVisibleItemCandidate,
    ) -> Result<CheckedModelItemProjection> {
        let connection = self.lock()?;
        qualify_model_visible_item(&connection, occurrence, candidate)
    }

    /// Only the Store policy can resolve the selected outputs as one cut. An
    /// operation-only lookup has no occurrence and must find a publication;
    /// here the ledger authenticates each supplied origin, including copies.
    pub(crate) fn project_retained_outputs(
        &self,
        occurrences: &[Occurrence],
    ) -> Result<Vec<Option<CheckedModelItemProjection>>> {
        if occurrences.is_empty() {
            return Ok(Vec::new());
        }
        self.lock()?.read_transaction(|tx| {
            let ledger = super::output_publication::RecoveryLedger::read(tx, occurrences)?;
            let events = super::result_inspection::RetainedEvents::read(
                tx,
                occurrences
                    .iter()
                    .filter(|row| !row.has_tool_text_edit())
                    .filter_map(|row| row.output_operation.as_ref()),
            )?;
            occurrences
                .iter()
                .map(|occurrence| {
                    let (operation, canonical) =
                        super::output_publication::validated_output(occurrence, &ledger)?
                            .ok_or(StoreError::OperationOriginMismatch)?;
                    if canonical != &occurrence.item || occurrence.hash != occurrence.origin.hash {
                        return Err(StoreError::OperationOriginMismatch);
                    }
                    // A claimant-local interruption can be published while the
                    // issuer is still running. It grants no retained presentation.
                    let Some(hash) = ledger.recorded_settlement(operation)? else {
                        return Ok(None);
                    };
                    if hash != &occurrence.hash {
                        if terminal::matches_interrupted_claim(tx, operation, canonical)? {
                            return Ok(None);
                        }
                        return Err(StoreError::OperationOriginMismatch);
                    }
                    if occurrence.has_tool_text_edit() {
                        return Ok(None);
                    }
                    for candidate in events.candidates(operation, canonical)? {
                        match apply_model_candidate(occurrence, &candidate) {
                            Ok(checked) => return Ok(Some(checked)),
                            Err(StoreError::Context(ContextError::Replay(
                                ContextReplayRejection::InvalidMembership,
                            ))) => continue,
                            Err(error) => return Err(error),
                        }
                    }
                    super::result_inspection::unprojected(operation, canonical)
                })
                .collect()
        })
    }
}

fn qualify_model_visible_item(
    connection: &Connection,
    occurrence: &Occurrence,
    candidate: &crate::provider::ModelVisibleItemCandidate,
) -> Result<CheckedModelItemProjection> {
    let refused = || ContextError::Replay(ContextReplayRejection::InvalidMembership);
    let operation = occurrence.output_operation.as_ref().ok_or_else(refused)?;
    super::result_inspection::output_kind(&occurrence.item).map_err(|_| refused())?;
    validate_canonical_history(connection, std::slice::from_ref(occurrence))?;
    let authorized = super::result_inspection::selected_candidate(
        connection,
        operation,
        &occurrence.item,
        candidate,
    )?
    .ok_or_else(refused)?;
    apply_model_candidate(occurrence, &authorized)
}

pub(super) fn apply_model_candidate(
    occurrence: &Occurrence,
    candidate: &super::result_inspection::RetainedCandidate,
) -> Result<CheckedModelItemProjection> {
    let refused = || ContextError::Replay(ContextReplayRejection::InvalidMembership);
    let candidate = candidate.checked_item()?;
    let mut occurrence = occurrence.clone();
    set_overlay(
        &mut occurrence,
        &ContextTextSelector::ToolResultText,
        candidate.0["output"].as_str().ok_or_else(refused)?,
    )?;
    let item = project_bodies(&occurrence)?;
    if &item != candidate {
        return Err(refused().into());
    }
    Ok(CheckedModelItemProjection { item, occurrence })
}

fn edited_native(stored: &StoredBlock, candidate: &ContextBlock) -> Result<Vec<Occurrence>> {
    let (
        ContextBlock::Native {
            texts: original, ..
        },
        ContextBlock::Native { texts, .. },
    ) = (&stored.block, candidate)
    else {
        return Err(ContextError::NativeEdit.into());
    };
    let mut structural = candidate.clone();
    if let (
        ContextBlock::Native { texts, preview, .. },
        ContextBlock::Native {
            preview: old_preview,
            ..
        },
    ) = (&mut structural, &stored.block)
    {
        *texts = original.clone();
        *preview = old_preview.clone();
    }
    if structural != stored.block {
        return Err(ContextError::NativeEdit.into());
    }
    let mut items = stored.items.clone();
    let mut retained = HashSet::new();
    let mut previous = None;
    for field in texts {
        let (index, old) = original
            .iter()
            .enumerate()
            .find(|(_, old)| field.reference == old.reference && field.selector == old.selector)
            .ok_or(ContextError::NativeEdit)?;
        if previous.is_some_and(|previous| index <= previous)
            || field.editable != old.editable
            || field.removable != old.removable
        {
            return Err(ContextError::NativeEdit.into());
        }
        previous = Some(index);
        retained.insert(index);
        if field.text != old.text {
            if !old.editable {
                return Err(ContextError::NativeEdit.into());
            }
            let occurrence = items
                .iter_mut()
                .find(|item| reference(std::slice::from_ref(item)) == field.reference)
                .ok_or(ContextError::InvalidReference)?;
            set_overlay(occurrence, &field.selector, &field.text)?;
        }
    }
    let mut removed = HashSet::new();
    for (index, old) in original.iter().enumerate() {
        if retained.contains(&index) {
            continue;
        }
        let occurrence = items
            .iter()
            .find(|item| reference(std::slice::from_ref(item)) == old.reference)
            .ok_or(ContextError::InvalidReference)?;
        if !old.removable || !removable_note(occurrence) {
            return Err(ContextError::NativeEdit.into());
        }
        removed.insert(old.reference.clone());
    }
    items.retain(|item| !removed.contains(&reference(std::slice::from_ref(item))));
    if let (
        ContextBlock::Native {
            preview: submitted, ..
        },
        ContextBlock::Native {
            preview: original, ..
        },
    ) = (candidate, &stored.block)
    {
        if submitted != original && submitted != &preview(&items)? {
            return Err(ContextError::NativeEdit.into());
        }
    }
    Ok(items)
}

fn removable_note(occurrence: &Occurrence) -> bool {
    occurrence.note && occurrence.output_operation.is_none() && message(&occurrence.item).is_some()
}

// Replay may omit independently authored notes while retaining exact native
// response membership. Use the same admission as ordinary context edits.
fn replay_native_selection(
    stored: &StoredBlock,
    evidence: &ContextCommitEvidence,
) -> Result<StoredBlock> {
    if evidence.version < 4 || !matches!(stored.block, ContextBlock::Native { .. }) {
        return Ok(stored.clone());
    }
    let origins = evidence
        .prefix_origins
        .as_ref()
        .ok_or(ContextError::UnsupportedState)?;
    let removed = stored
        .items
        .iter()
        .filter(|item| removable_note(item) && !origins.contains(&item.origin))
        .map(|item| reference(std::slice::from_ref(item)))
        .collect::<HashSet<_>>();
    let mut candidate = stored.block.clone();
    if let ContextBlock::Native { texts, .. } = &mut candidate {
        texts.retain(|field| !removed.contains(&field.reference));
    }
    Ok(StoredBlock {
        items: edited_native(stored, &candidate)?,
        block: candidate,
        ..stored.clone()
    })
}

fn visible_texts(
    c: &Connection,
    owners: &HashMap<Origin, &Occurrence>,
    items: &[Occurrence],
    reasoning_editable: &HashSet<Origin>,
) -> Result<Vec<ContextVisibleText>> {
    let mut fields = Vec::new();
    for occurrence in items {
        let selectors = match occurrence.item.0["type"].as_str() {
            Some("message") => match &occurrence.item.0["content"] {
                serde_json::Value::String(_) => vec![ContextTextSelector::MessageText { part: 0 }],
                serde_json::Value::Array(parts) => (0..parts.len())
                    .filter_map(|part| {
                        u32::try_from(part)
                            .ok()
                            .map(|part| ContextTextSelector::MessageText { part })
                    })
                    .collect(),
                _ => Vec::new(),
            },
            Some("function_call_output" | "custom_tool_call_output") => {
                vec![ContextTextSelector::ToolResultText]
            }
            Some("reasoning") => occurrence.item.0["content"]
                .as_array()
                .map(|parts| {
                    (0..parts.len())
                        .filter_map(|part| {
                            u32::try_from(part)
                                .ok()
                                .map(|part| ContextTextSelector::ReasoningText { part })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let projected = project_bodies(occurrence)?;
        for selector in selectors {
            let Some(text) = text_body(&projected, &selector) else {
                continue;
            };
            let editable = if occurrence.item.0.get("gemini_step").is_some() {
                false
            } else if selector == ContextTextSelector::ToolResultText {
                output_editable(c, owners.get(&occurrence.origin).copied(), occurrence)?
            } else if matches!(selector, ContextTextSelector::ReasoningText { .. }) {
                reasoning_editable.contains(&occurrence.origin)
            } else {
                true
            };
            fields.push(ContextVisibleText {
                reference: reference(std::slice::from_ref(occurrence)),
                selector,
                text: text.into(),
                editable,
                removable: removable_note(occurrence),
            });
        }
    }
    Ok(fields)
}

fn output_editable(c: &Connection, call: Option<&Occurrence>, output: &Occurrence) -> Result<bool> {
    let Some(call) = call else { return Ok(false) };
    let Some(id) = output.item.0["call_id"].as_str() else {
        return Ok(false);
    };
    let call_id = crate::model::CallId(id.into());
    match validate_portable_output(c, call, output, &call_id, None) {
        Ok(()) => Ok(true),
        Err(StoreError::Context(ContextError::OpaqueModel)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// An ordered group and its individual occurrences share the same identity issuer.
pub(super) fn reference(items: &[Occurrence]) -> ContextReference {
    ContextReference(
        serde_json::to_string(&items.iter().map(|i| &i.origin).collect::<Vec<_>>())
            .expect("origin serialization"),
    )
}

fn message(item: &Item) -> Option<(ContextRole, String)> {
    if item.0["type"] != "message" {
        return None;
    }
    let role = ContextRole::parse(item.0["role"].as_str()?)?;
    let text = match &item.0["content"] {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(parts)
            if parts.len() == 1
                && matches!(
                    parts[0]["type"].as_str(),
                    Some("input_text" | "output_text")
                ) =>
        {
            parts[0]["text"].as_str()?.into()
        }
        _ => return None,
    };
    Some((role, text))
}

fn encrypted_payload(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| key.starts_with("encrypted") || encrypted_payload(value)),
        serde_json::Value::Array(items) => items.iter().any(encrypted_payload),
        _ => false,
    }
}

fn opaque(item: &Item) -> bool {
    item.0.get("gemini_step").is_some()
        || encrypted_payload(&item.0)
        || !matches!(
            item.0["type"].as_str(),
            Some(
                "message"
                    | "function_call"
                    | "custom_tool_call"
                    | "function_call_output"
                    | "custom_tool_call_output"
                    | "configuration_update"
            )
        )
}

fn preview(items: &[Occurrence]) -> Result<String> {
    let mut visible = Vec::new();
    for occurrence in items {
        let item = project_bodies(occurrence)?;
        if let Some((_, text)) = message(&item) {
            visible.push(text);
        } else if let Some(parts) = item.0["content"].as_array() {
            visible.extend(
                parts
                    .iter()
                    .filter_map(|part| part["text"].as_str().map(str::to_owned)),
            );
        } else {
            for field in ["arguments", "input", "output"] {
                if let Some(text) = item.0[field].as_str() {
                    visible.push(text.into());
                    break;
                }
            }
        }
    }
    Ok(visible.join("\n"))
}

fn occurrence_positions(all: &[Occurrence]) -> HashMap<Origin, Vec<usize>> {
    let mut positions = HashMap::<Origin, Vec<usize>>::new();
    for (index, occurrence) in all.iter().enumerate() {
        positions
            .entry(occurrence.origin.clone())
            .or_default()
            .push(index);
    }
    positions
}

fn response_evidence(
    c: &Connection,
    all: &[Occurrence],
) -> Result<HashMap<Origin, std::sync::Arc<super::replay::ResponseEnvelope>>> {
    let requests = all
        .iter()
        .filter(|i| {
            opaque(&i.item)
                && !i.item.is_configuration_update()
                && !(i.item.0["type"] == "message"
                    && matches!(i.item.0["role"].as_str(), Some("system" | "developer")))
        })
        .map(|i| i.origin.request.clone())
        .collect::<HashSet<_>>();
    let mut evidence = HashMap::new();
    for request in requests {
        evidence.extend(super::replay::response_envelopes(c, &request)?);
    }
    Ok(evidence)
}

pub(crate) fn capture_response_prefix(
    c: &Connection,
    prefix: &[Occurrence],
    boundary: &Origin,
) -> Result<Option<Vec<Origin>>> {
    let owned: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM provider_requests WHERE request_id=?1)",
        [&boundary.request.0],
        |row| row.get(0),
    )?;
    if owned {
        return super::provider_response::captured_prefix(
            c,
            &boundary.request,
            boundary,
            &prefix
                .iter()
                .map(|occurrence| occurrence.origin.clone())
                .collect::<Vec<_>>(),
        );
    }
    let evidence = super::replay::response_envelopes(c, &boundary.request)?;
    let Some(envelope) = evidence.get(boundary) else {
        return Ok(None);
    };
    let Some(cut) = envelope
        .origins
        .iter()
        .position(|origin| origin == boundary)
    else {
        return Ok(None);
    };
    let membership = envelope.origins.iter().collect::<HashSet<_>>();
    let selected = prefix
        .iter()
        .filter(|occurrence| membership.contains(&occurrence.origin))
        .map(|occurrence| occurrence.origin.clone())
        .collect::<Vec<_>>();
    Ok((selected == envelope.origins[..cut]).then_some(selected))
}

/// Plaintext inspection is independent of edit admission. Only the exact
/// completed provider envelope and selected transport can admit an overlay.
fn reasoning_editable_origins(
    all: &[Occurrence],
    cut: usize,
    evidence: &HashMap<Origin, std::sync::Arc<super::replay::ResponseEnvelope>>,
    target: Option<&ContextProjectionTarget>,
) -> HashSet<Origin> {
    let Some(target) = target else {
        return HashSet::new();
    };
    if !target.route.supports_plaintext_reasoning_edits() || target.native_transport.is_none() {
        return HashSet::new();
    }
    let positions = occurrence_positions(all);
    all.iter()
        .take(cut)
        .filter(|occurrence| {
            if occurrence.item.0["type"] != "reasoning" {
                return false;
            }
            let Some(envelope) = evidence.get(&occurrence.origin) else {
                return false;
            };
            envelope.completeness == super::replay::ResponseCompleteness::Completed
                && envelope.kind == super::replay::ResponseEnvelopeKind::ModelTurn
                && envelope.model == target.model
                && envelope.route == Some(target.route)
                && envelope.protocol == Some(target.protocol)
                && envelope.native_transport.as_ref() == target.native_transport.as_ref()
                && envelope.origins.iter().all(|origin| {
                    let Some(indices) = positions.get(origin) else {
                        return false;
                    };
                    let [index] = indices.as_slice() else {
                        return false;
                    };
                    *index < cut
                        && !encrypted_payload(&all[*index].item.0)
                        && (all[*index].item.0["type"] != "reasoning"
                            || plaintext_reasoning(&all[*index].item))
                })
        })
        .map(|occurrence| occurrence.origin.clone())
        .collect()
}

fn plaintext_reasoning(item: &Item) -> bool {
    let Some(fields) = item.0.as_object() else {
        return false;
    };
    fields.keys().all(|key| {
        matches!(
            key.as_str(),
            "type" | "id" | "status" | "content" | "summary"
        )
    }) && fields
        .get("status")
        .is_none_or(|status| status == "completed")
        && fields.get("id").is_none_or(serde_json::Value::is_string)
        && fields
            .get("summary")
            .is_none_or(|summary| summary.as_array().is_some_and(Vec::is_empty))
        && item.0["content"].as_array().is_some_and(|parts| {
            !parts.is_empty()
                && parts.iter().all(|part| {
                    part.as_object().is_some_and(|fields| {
                        fields.len() == 2
                            && part["type"] == "reasoning_text"
                            && part["text"].is_string()
                    })
                })
        })
}

fn optional_projection_target(
    c: &Connection,
    identity: &ConversationIdentity,
) -> Result<Option<ContextProjectionTarget>> {
    let current = state(c, identity)?;
    Ok(match (current.model, current.route, current.protocol) {
        (Some(model), Some(route), Some(protocol)) => Some(ContextProjectionTarget {
            model,
            route,
            protocol,
            native_transport: current.native_transport,
        }),
        _ => None,
    })
}

fn blocks(
    c: &Connection,
    all: &[Occurrence],
    cut: usize,
    target: Option<&ContextProjectionTarget>,
) -> Result<Vec<StoredBlock>> {
    let publication_ledger = super::output_publication::validate_history(c, all)?;
    // Group by the issuing occurrence. Wire call IDs can repeat, and an older
    // operation's output can arrive after a newer invocation.
    let mut outputs = HashMap::<Origin, Vec<usize>>::new();
    let calls = all
        .iter()
        .filter(|occurrence| {
            matches!(
                occurrence.item.0["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            )
        })
        .map(|occurrence| (occurrence.origin.clone(), occurrence))
        .collect::<HashMap<_, _>>();
    let mut output_owners = HashMap::<Origin, &Occurrence>::new();
    for (index, occurrence) in all.iter().enumerate() {
        if matches!(
            occurrence.item.0["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            let operation = occurrence.output_operation.as_ref().ok_or_else(|| {
                StoreError::UnboundOutputPublication {
                    request: occurrence.request.clone(),
                    position: occurrence.position,
                }
            })?;
            let owner = publication_ledger
                .issuing_call(operation)
                .ok_or(ContextError::InvalidReference)?
                .clone();
            if let Some(call) = calls.get(&owner) {
                output_owners.insert(occurrence.origin.clone(), *call);
            }
            outputs.entry(owner).or_default().push(index);
        }
    }

    // The same strict evidence reader supplies request portability and editor
    // groups. Equal bytes do not enlarge a provider response's membership.
    let opaque_items = all
        .iter()
        .take(cut)
        .map(|occurrence| opaque(&occurrence.item))
        .collect::<Vec<_>>();
    let opaque_origins = all
        .iter()
        .take(cut)
        .enumerate()
        .filter(|(index, occurrence)| {
            opaque_items[*index]
                && !occurrence.item.is_configuration_update()
                && !(occurrence.item.0["type"] == "message"
                    && matches!(
                        occurrence.item.0["role"].as_str(),
                        Some("system" | "developer")
                    ))
        })
        .map(|(_, occurrence)| occurrence.origin.clone())
        .collect::<HashSet<_>>();
    let positions = occurrence_positions(all);
    let evidence = response_evidence(c, all)?;
    let reasoning_editable = reasoning_editable_origins(all, cut, &evidence, target);
    let mut opaque_bounds = HashMap::<Origin, (usize, usize, bool)>::new();
    let mut grouped_envelopes = HashSet::new();
    for origin in opaque_origins {
        if let Some(envelope) = evidence.get(&origin) {
            if !grouped_envelopes.insert(envelope.origins[0].clone()) {
                continue;
            }
            let members = envelope
                .origins
                .iter()
                .filter_map(|o| positions.get(o))
                .collect::<Vec<_>>();
            let complete =
                members.len() == envelope.origins.len() && members.iter().all(|v| v.len() == 1);
            let bounds = members.iter().flat_map(|v| v.iter()).fold(
                None::<(usize, usize)>,
                |bounds, index| {
                    Some(bounds.map_or((*index, *index), |(start, end)| {
                        (start.min(*index), end.max(*index))
                    }))
                },
            );
            if let Some((start, end)) = bounds {
                for member in &envelope.origins {
                    opaque_bounds.insert(member.clone(), (start, end, complete));
                }
            }
        }
    }

    let mut ranges = Vec::<(usize, usize, bool, bool)>::new();
    let mut prior_calls = HashSet::<Origin>::new();
    for (index, occurrence) in all.iter().enumerate().take(cut) {
        let item = &occurrence.item;
        if item.is_configuration_update()
            || (item.0["type"] == "message"
                && matches!(item.0["role"].as_str(), Some("system" | "developer")))
        {
            ranges.push((index, index + 1, false, true));
            continue;
        }
        let call = item
            .tool_call()
            .map_err(|_| ContextError::InvalidReference)?;
        if call.is_some() {
            let completion = super::replay::is_validated_completion(c, &occurrence.origin)?;
            let result = outputs.get(&occurrence.origin).and_then(|positions| {
                let next = positions.partition_point(|position| *position <= index);
                positions.get(next).copied()
            });
            let end = result.map_or(index + 1, |n| n + 1);
            ranges.push((
                index,
                end.min(cut),
                opaque_items[index],
                !completion && (result.is_none() || end > cut),
            ));
        } else if message(item).is_none() {
            let orphan = matches!(
                item.0["type"].as_str(),
                Some("function_call_output" | "custom_tool_call_output")
            ) && !occurrence
                .output_operation
                .as_ref()
                .map(|operation| original_call(c, operation))
                .transpose()?
                .is_some_and(|origin| prior_calls.contains(&origin));
            ranges.push((index, index + 1, opaque_items[index], orphan));
        }
        if call.is_some() {
            prior_calls.insert(occurrence.origin.clone());
        }
        if opaque_items[index] {
            if let Some((start, end, complete)) = opaque_bounds.get(&occurrence.origin) {
                ranges.push((*start, (*end + 1).min(cut), true, !complete || *end >= cut));
            } else {
                ranges.push((index, index + 1, true, true));
            }
        }
    }
    ranges.sort_by_key(|r| r.0);
    let mut merged = Vec::<(usize, usize, bool, bool)>::new();
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.0 < last.1
        {
            last.1 = last.1.max(range.1);
            last.2 |= range.2;
            last.3 |= range.3;
        } else {
            merged.push(range);
        }
    }
    let mut result = Vec::new();
    let mut index = 0;
    let mut ranges = merged.into_iter().peekable();
    while index < cut {
        if let Some(range) = ranges.peek()
            && range.0 == index
        {
            let (_, end, is_opaque, mandatory) = ranges.next().unwrap();
            let items = all[index..end].to_vec();
            let kind = if mandatory {
                ContextNativeKind::Pending
            } else if is_opaque {
                ContextNativeKind::Opaque
            } else {
                ContextNativeKind::CompletedExchange
            };
            let texts = visible_texts(c, &output_owners, &items, &reasoning_editable)?;
            result.push(StoredBlock {
                block: ContextBlock::Native {
                    reference: reference(&items),
                    kind,
                    preview: preview(&items)?,
                    protected: mandatory,
                    texts,
                },
                items,
                opaque: is_opaque,
                mandatory,
            });
            index = end;
        } else {
            let items = vec![all[index].clone()];
            let (role, text) =
                message(&project_bodies(&items[0])?).ok_or(ContextError::InvalidReference)?;
            result.push(StoredBlock {
                block: ContextBlock::Text {
                    reference: Some(reference(&items)),
                    role,
                    text,
                    sources: items[0].sources.clone(),
                },
                items,
                opaque: false,
                mandatory: false,
            });
            index += 1;
        }
    }
    Ok(result)
}

/// Construct the only provider-facing projection. Stored history, native
/// references, claims and receipts continue to refer to the original bytes.
/// Store owns the checked input. Callers may consume it but cannot construct it.
pub(super) struct CheckedContextProjection {
    store: String,
    consumer: RequestId,
    model: Option<String>,
    items: Vec<(RequestId, Option<ItemHash>, Item, Option<Occurrence>)>,
    output_items: HashMap<(RequestId, i64), usize>,
}

impl CheckedContextProjection {
    pub(super) fn items(&self) -> &[(RequestId, Option<ItemHash>, Item, Option<Occurrence>)] {
        &self.items
    }
    pub(super) fn into_items(self) -> Vec<(RequestId, Option<ItemHash>, Item, Option<Occurrence>)> {
        self.items
    }
    pub(super) fn is_bound_to(&self, store: &str, consumer: &RequestId, model: &str) -> bool {
        self.store == store && self.consumer == *consumer && self.model.as_deref() == Some(model)
    }
    pub(super) fn admits(&self, item: &Item, occurrence: &Occurrence) -> bool {
        self.output_items
            .get(&(occurrence.request.clone(), occurrence.position))
            .is_some_and(|index| {
                let (_, _, projected, selected) = &self.items[*index];
                projected == item && selected.as_ref() == Some(occurrence)
            })
    }
}

pub(super) fn checked_projection(
    c: &Connection,
    consumer: &RequestId,
    all: &[Occurrence],
    model: Option<&str>,
    completing: Option<&OperationId>,
    transport: Option<(
        crate::transport::ResponsesRoute,
        crate::transport::ResponsesProtocol,
    )>,
    native_transport: Option<&crate::transport::NativeTransportContract>,
) -> Result<CheckedContextProjection> {
    if let Some(native) = native_transport {
        native.validate().map_err(StoreError::ProviderAdmission)?;
        if transport != Some((native.route, native.protocol)) {
            return Err(StoreError::ProviderAdmission(
                crate::transport::TransportError::InvalidAdmission,
            ));
        }
    }
    let ordered = ordered_occurrences(c, all)?;
    let all = ordered.as_slice();
    let ledger = super::output_publication::validate_history(c, all)?;
    let mut outputs = HashMap::<&Origin, (&OperationId, Vec<usize>)>::new();
    for (index, occurrence) in all.iter().enumerate() {
        if let Some(operation) = &occurrence.output_operation {
            let origin = ledger
                .issuing_call(operation)
                .ok_or(ContextError::OpaqueModel)?;
            outputs
                .entry(origin)
                .or_insert_with(|| (operation, Vec::new()))
                .1
                .push(index);
        }
    }
    for occurrence in all {
        let Some(call) = occurrence
            .item
            .tool_call()
            .map_err(|_| ContextError::UnsupportedState)?
        else {
            continue;
        };
        if let Some((operation, _)) = outputs.get(&occurrence.origin)
            && operation.call == call.call_id
        {
            // The ledger already proved the unique call at this exact position.
            // An additional original claimant must still refuse replay.
            ledger.recorded_settlement(operation)?;
        } else if super::validation::operation_for_occurrence(c, occurrence)?.is_none()
            && !super::replay::is_validated_completion(c, &occurrence.origin)?
        {
            return Err(
                ContextError::Replay(ContextReplayRejection::UnownedInvocation {
                    request: occurrence.origin.request.clone(),
                    position: occurrence.origin.position,
                })
                .into(),
            );
        }
    }
    let evidence = response_evidence(c, all)?;
    let target = model
        .zip(transport)
        .map(|(model, (route, protocol))| ContextProjectionTarget {
            model: model.into(),
            route,
            protocol,
            native_transport: native_transport.cloned(),
        });
    let reasoning_editable = reasoning_editable_origins(all, all.len(), &evidence, target.as_ref());
    if all.iter().any(|occurrence| {
        occurrence
            .overlays
            .iter()
            .any(|overlay| matches!(overlay.selector, ContextTextSelector::ReasoningText { .. }))
            && !reasoning_editable.contains(&occurrence.origin)
    }) {
        return Err(ContextError::NativeEdit.into());
    }
    let positions = occurrence_positions(all);
    let mut seen = HashSet::new();
    let mut removed = HashSet::new();
    let mut notes = HashMap::new();
    for occurrence in all.iter().filter(|i| opaque(&i.item)) {
        if occurrence.item.is_configuration_update()
            || (occurrence.item.0["type"] == "message"
                && matches!(
                    occurrence.item.0["role"].as_str(),
                    Some("system" | "developer")
                ))
        {
            continue;
        }
        let envelope = evidence.get(&occurrence.origin).ok_or_else(|| {
            ContextError::Replay(ContextReplayRejection::MissingProvenance {
                request: occurrence.origin.request.clone(),
            })
        })?;
        let selected = model.ok_or(ContextError::InvalidModel)?;
        if !seen.insert(envelope.origins[0].clone()) {
            continue;
        }
        let complete = envelope
            .origins
            .iter()
            .all(|origin| positions.contains_key(origin));
        let prefix;
        let origins = if complete {
            envelope.origins.as_slice()
        } else {
            let cut = envelope
                .origins
                .iter()
                .position(|origin| !positions.contains_key(origin))
                .unwrap();
            if cut == 0
                || envelope.origins[cut..]
                    .iter()
                    .any(|origin| positions.contains_key(origin))
            {
                return Err(ContextError::Replay(ContextReplayRejection::InvalidMembership).into());
            }
            prefix = crate::checkpoint::before_call_response_prefix(
                c,
                consumer,
                &envelope.origins,
                &envelope.origins[..cut],
            )?
            .ok_or(ContextError::Replay(ContextReplayRejection::InvalidPrefix))?;
            &prefix
        };
        let mut members = Vec::with_capacity(origins.len());
        for origin in origins {
            let Some(indices) = positions.get(origin) else {
                return Err(ContextError::Replay(ContextReplayRejection::InvalidMembership).into());
            };
            let [index] = indices.as_slice() else {
                return Err(ContextError::Replay(ContextReplayRejection::InvalidMembership).into());
            };
            if members.last().is_some_and(|previous| previous >= index) {
                return Err(ContextError::Replay(ContextReplayRejection::InvalidMembership).into());
            }
            members.push(*index);
        }
        if envelope.model == selected {
            if envelope.route.zip(envelope.protocol) != transport || transport.is_none() {
                return Err(
                    ContextError::Replay(ContextReplayRejection::IncompatibleTransport).into(),
                );
            }
            continue;
        }
        // Editing visible native fields does not authorize losing their opaque continuity.
        if all.iter().any(|occurrence| !occurrence.overlays.is_empty())
            || envelope.kind == super::replay::ResponseEnvelopeKind::ServerCompaction
        {
            return Err(ContextError::OpaqueModel.into());
        }
        let mut paired_outputs = HashSet::new();
        let mut membership = members.iter().copied().collect::<HashSet<_>>();
        for index in members.clone() {
            let occurrence = &all[index];
            let Some(call) = occurrence
                .item
                .tool_call()
                .map_err(|_| ContextError::OpaqueModel)?
            else {
                continue;
            };
            if super::replay::is_validated_completion(c, &occurrence.origin)? {
                continue;
            }
            let expected_kind = match call.input.kind() {
                crate::item::ToolKind::Function => "function_call_output",
                crate::item::ToolKind::Custom => "custom_tool_call_output",
            };
            let (_, results) = outputs
                .get(&occurrence.origin)
                .ok_or(ContextError::OpaqueModel)?;
            let first = results.partition_point(|position| *position <= index);
            let [output_index] = &results[first..] else {
                return Err(ContextError::OpaqueModel.into());
            };
            let output = &all[*output_index];
            if output.item.0["type"] != expected_kind || !paired_outputs.insert(*output_index) {
                return Err(ContextError::OpaqueModel.into());
            }
            validate_portable_output(c, occurrence, output, &call.call_id, completing)?;
            if membership.insert(*output_index) {
                members.push(*output_index);
            }
        }
        members.sort_unstable();
        for index in &members {
            if matches!(
                all[*index].item.0["type"].as_str(),
                Some("function_call_output" | "custom_tool_call_output")
            ) && !paired_outputs.contains(index)
            {
                return Err(ContextError::OpaqueModel.into());
            }
            if !removed.insert(*index) {
                return Err(ContextError::OpaqueModel.into());
            }
        }
        let items = members
            .iter()
            .map(|index| all[*index].clone())
            .collect::<Vec<_>>();
        match portability_note::render(&items) {
            Ok(note) => {
                notes.insert(members[0], note);
            }
            Err(StoreError::Context(ContextError::Portability(
                crate::context::ContextPortabilityRejection::NoVisibleContent,
            ))) if !complete
                && items
                    .iter()
                    .all(|occurrence| occurrence.item.0["type"] == "reasoning") =>
            {
                // The authenticated cut excludes its pending invocation.
                // Validated reasoning metadata alone contributes no visible
                // input, while its canonical Store occurrences stay exact.
            }
            Err(error) => return Err(error),
        }
    }
    let mut projected = Vec::with_capacity(all.len());
    for (index, occurrence) in all.iter().enumerate() {
        if let Some(note) = notes.remove(&index) {
            projected.push((occurrence.request.clone(), None, note, None));
        } else if !removed.contains(&index) {
            projected.push((
                occurrence.request.clone(),
                (!occurrence.note && occurrence.overlays.is_empty())
                    .then(|| occurrence.hash.clone()),
                project_context_note(occurrence)?,
                Some(occurrence.clone()),
            ));
        }
    }
    let output_items = projected
        .iter()
        .enumerate()
        .filter_map(|(index, (_, _, _, selected))| {
            let occurrence = selected.as_ref()?;
            occurrence.output_operation.as_ref()?;
            Some(((occurrence.request.clone(), occurrence.position), index))
        })
        .collect();
    Ok(CheckedContextProjection {
        output_items,
        store: c.query_row(
            "SELECT state FROM session_state WHERE session_id='harness:store-id'",
            [],
            |row| row.get(0),
        )?,
        consumer: consumer.clone(),
        model: model.map(str::to_owned),
        items: projected,
    })
}

/// A retained output closes its original invocation only when Store owns that
/// exact result. The committing call's real successful output is settled in
/// this same transaction and is the sole prospective exception.
fn validate_portable_output(
    c: &Connection,
    occurrence: &Occurrence,
    output: &Occurrence,
    call: &crate::model::CallId,
    completing: Option<&OperationId>,
) -> Result<()> {
    let operation =
        output
            .output_operation
            .as_ref()
            .ok_or_else(|| StoreError::UnboundOutputPublication {
                request: output.request.clone(),
                position: output.position,
            })?;
    if operation.call != *call {
        return Err(ContextError::OpaqueModel.into());
    }
    if original_call(c, &operation)? != occurrence.origin {
        return Err(ContextError::OpaqueModel.into());
    }
    if Some(operation) != completing
        && terminal::exact_terminal(c, &operation)?.is_none_or(|(hash, _, _)| hash != output.hash)
    {
        return Err(ContextError::OpaqueModel.into());
    }
    Ok(())
}

pub(crate) fn insert_occurrence(
    tx: &Transaction<'_>,
    request: &RequestId,
    position: i64,
    occurrence: &Occurrence,
) -> Result<()> {
    super::output_publication::validate_occurrence(occurrence)?;
    if super::output_publication::is_tool_output(&occurrence.item)
        && occurrence.output_operation.is_none()
    {
        return Err(StoreError::UnboundOutputPublication {
            request: occurrence.request.clone(),
            position: occurrence.position,
        });
    }
    tx.execute("INSERT INTO request_items(request_id,position,item_hash,source_request,source_position,context_sources,context_note,context_overlays,output_operation,context_pin) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",params![request.0,position,occurrence.hash.0,occurrence.origin.request.0,occurrence.origin.position,serde_json::to_string(&occurrence.sources)?,occurrence.note,serde_json::to_string(&occurrence.overlays)?,occurrence.output_operation.as_ref().map(serde_json::to_string).transpose()?,occurrence.pin])?;
    Ok(())
}

pub(crate) fn original_call(c: &Connection, operation: &OperationId) -> Result<Origin> {
    super::validation::invocation_item(c, &operation.request, &operation.call)?
        .ok_or(ContextError::MissingCall)?;
    let(position,hash):(i64,String)=c.query_row("SELECT ri.position,ri.item_hash FROM request_items ri JOIN items i ON i.hash=ri.item_hash WHERE ri.request_id=?1 AND json_extract(i.json,'$.call_id')=?2 AND json_extract(i.json,'$.type') IN ('function_call','custom_tool_call')",params![operation.request.0,operation.call.0],|r|Ok((r.get(0)?,r.get(1)?)))?;
    Ok(Origin {
        request: operation.request.clone(),
        position,
        hash: ItemHash(hash),
    })
}

fn branch(c: &Connection, head: &RequestId) -> Result<String> {
    c.query_row("SELECT branch FROM requests WHERE id=?1", [&head.0], |r| {
        r.get(0)
    })
    .optional()?
    .ok_or_else(|| StoreError::MissingRequest(head.0.clone()))
}

fn context_request_state_tx(
    tx: &Transaction<'_>,
    head: &RequestId,
    identity: &ConversationIdentity,
    transport: Option<&crate::transport::PreparedTransportSelection>,
) -> Result<ContextRequestState> {
    let current = state(tx, identity)?;
    let canonical = {
        let _read =
            tracing::debug_span!(target: "harness::runtime_cost", "lineage_query_and_decode")
                .entered();
        retained_history(tx, head, true)?
    };
    // checked_projection owns provider ordering and validates this whole cut.
    let projected = {
        let _projection = tracing::debug_span!(target: "harness::runtime_cost", "portable_history_projection", input_items = canonical.len()).entered();
        checked_projection(
            tx,
            head,
            &canonical,
            current.model.as_deref(),
            None,
            transport
                .map(|selection| selection.response_contract())
                .or_else(|| current.route.zip(current.protocol)),
            transport
                .map(|selection| {
                    selection
                        .native_admission()
                        .map(|admission| admission.contract())
                })
                .unwrap_or(current.native_transport.as_ref()),
        )?
        .into_items()
    };
    drop(canonical);
    let mut history = Vec::with_capacity(projected.len());
    let mut occurrences = Vec::with_capacity(projected.len());
    for (request, hash, item, occurrence) in projected {
        let hash = match hash {
            Some(hash) => hash,
            None => Store::put_item_tx(tx, &item)?,
        };
        history.push((request, hash, item));
        occurrences.push(occurrence);
    }
    Ok(ContextRequestState {
        history,
        occurrences,
        model: current.model,
        generation: current.generation,
    })
}

pub(crate) fn preflight_target(
    c: &Connection,
    head: &RequestId,
    target: &ContextProjectionTarget,
) -> Result<()> {
    if target.model.trim().is_empty() {
        return Err(ContextError::InvalidModel.into());
    }
    checked_projection(
        c,
        head,
        &history(c, head, true)?,
        Some(&target.model),
        None,
        Some((target.route, target.protocol)),
        target.native_transport.as_ref(),
    )
    .map(drop)
}

pub(super) fn current_projection_target(
    c: &Connection,
    identity: &ConversationIdentity,
) -> Result<ContextProjectionTarget> {
    let current = state(c, identity)?;
    Ok(ContextProjectionTarget {
        model: current.model.ok_or(ContextError::InvalidModel)?,
        route: current.route.ok_or(ContextError::Replay(
            ContextReplayRejection::IncompatibleTransport,
        ))?,
        protocol: current.protocol.ok_or(ContextError::Replay(
            ContextReplayRejection::IncompatibleTransport,
        ))?,
        native_transport: current.native_transport,
    })
}

pub(super) fn preflight_current(
    c: &Connection,
    head: &RequestId,
    identity: &ConversationIdentity,
) -> Result<()> {
    let current = state(c, identity)?;
    checked_projection(
        c,
        head,
        &history(c, head, true)?,
        current.model.as_deref(),
        None,
        current.route.zip(current.protocol),
        current.native_transport.as_ref(),
    )
    .map(drop)
}

pub(crate) fn save_target(
    tx: &Transaction<'_>,
    identity: &ConversationIdentity,
    target: &ContextProjectionTarget,
) -> Result<()> {
    if target.model.trim().is_empty() {
        return Err(ContextError::InvalidModel.into());
    }
    let mut current = state(tx, identity)?;
    if current.model.is_none() {
        current.model = Some(target.model.clone());
    }
    current.route = Some(target.route);
    current.protocol = Some(target.protocol);
    if let Some(native) = &target.native_transport {
        native.validate().map_err(StoreError::ProviderAdmission)?;
        if (native.route, native.protocol) != (target.route, target.protocol) {
            return Err(StoreError::ProviderAdmission(
                crate::transport::TransportError::InvalidAdmission,
            ));
        }
    }
    current.native_transport = target.native_transport.clone();
    save_state(tx, identity, &current)
}

/// Publish an explicit recovery cut through the existing occurrence owner.
/// Retained calls and outputs keep their exact issuing operations; this does no dispatch.
pub(super) fn publish_recovery_projection(
    tx: &Transaction<'_>,
    identity: &crate::embedding::HostIdentity,
    head: &RequestId,
    mode: crate::embedding::RecoveryMode,
    store_id: &str,
) -> Result<(RequestId, RecoveryProjectionReceipt)> {
    let conversation = ConversationIdentity::Embedded {
        run: identity.run.clone(),
        actor: identity.actor.clone(),
        incarnation: identity.incarnation.clone(),
    };
    validate_identity(tx, store_id, &conversation)?;
    let target = current_projection_target(tx, &conversation)?;
    if mode == crate::embedding::RecoveryMode::Exact {
        preflight_target(tx, head, &target)?;
        return Ok((head.clone(), RecoveryProjectionReceipt::default()));
    }
    let canonical = history(tx, head, true)?;
    let replacement = RequestId(uuid::Uuid::new_v4().to_string());
    let mut retained = Vec::with_capacity(canonical.len());
    let mut receipt = RecoveryProjectionReceipt::default();
    let mut unknown = HashSet::new();
    for occurrence in canonical {
        let unbound_output = super::output_publication::is_tool_output(&occurrence.item)
            && occurrence.output_operation.is_none();
        let call = occurrence
            .item
            .tool_call()
            .map_err(|_| ContextError::UnsupportedState)?;
        let operation_owned = occurrence.output_operation.is_some()
            || (call.is_some()
                && (super::validation::operation_for_occurrence(tx, &occurrence)?.is_some()
                    || super::replay::is_validated_completion(tx, &occurrence.origin)?));
        let unbound_call = call.is_some() && !operation_owned;
        if operation_owned
            || (!opaque(&occurrence.item) && !unbound_output && !unbound_call)
            || occurrence.item.is_configuration_update()
            || (occurrence.item.0["type"] == "message"
                && matches!(
                    occurrence.item.0["role"].as_str(),
                    Some("system" | "developer")
                ))
        {
            retained.push(occurrence);
            continue;
        }
        let note = match portability_note::render(std::slice::from_ref(&occurrence)) {
            Ok(note) => Some(note),
            Err(StoreError::Context(ContextError::Portability(
                crate::context::ContextPortabilityRejection::NoVisibleContent,
            ))) if occurrence.item.0["type"] == "reasoning" => None,
            Err(error) => return Err(error),
        };
        receipt
            .omitted
            .push(reference(std::slice::from_ref(&occurrence)));
        if super::replay::recorded_response_identity(tx, &occurrence.origin.request)?.is_none()
            && unknown.insert(occurrence.origin.request.clone())
        {
            receipt
                .unknown_response_completeness
                .push(occurrence.origin.request.clone());
        }
        if let Some(mut item) = note {
            let attribution = if unbound_call {
                "[Visible-history recovery: invocation ownership and execution outcome are unproven.]"
            } else if unbound_output {
                "[Visible-history recovery: output has no bound operation or established terminal outcome.]"
            } else {
                "[Visible-history recovery: opaque provider continuity was omitted.]"
            };
            let text = item.0["content"]
                .as_str()
                .ok_or(ContextError::UnsupportedState)?;
            item.0["content"] = json!(format!("{attribution}\n{text}"));
            let hash = Store::put_item_tx(tx, &item)?;
            let position = retained.len() as i64;
            retained.push(Occurrence {
                request: replacement.clone(),
                position,
                hash: hash.clone(),
                item,
                output_operation: None,
                origin: Origin {
                    request: replacement.clone(),
                    position,
                    hash,
                },
                sources: vec![reference(std::slice::from_ref(&occurrence))],
                note: false,
                pin: None,
                overlays: Vec::new(),
            });
        }
    }
    checked_projection(
        tx,
        head,
        &retained,
        Some(&target.model),
        None,
        Some((target.route, target.protocol)),
        target.native_transport.as_ref(),
    )?;
    insert_snapshot_request(tx, &replacement, Some(head), &identity.actor.0)?;
    tx.execute("UPDATE requests SET embedded_run=?2,embedded_incarnation=?3,round_phase='pending' WHERE id=?1",
        params![replacement.0, identity.run, identity.incarnation])?;
    for (position, occurrence) in retained.iter().enumerate() {
        insert_occurrence(tx, &replacement, position as i64, occurrence)?;
    }
    carry_native_claims(
        tx,
        &retained,
        head,
        &replacement,
        store_id,
        NativeClaimTransfer::Current,
    )?;
    compaction_generation(tx, store_id, head, &replacement, &identity.actor.0)?;
    Ok((replacement, receipt))
}

/// A context commit stores many turns under a single synthetic head. Keep
/// the original delivery turn of each local item, even across a binding
/// transfer. Inherited items must not import another actor's response events.
fn reflected_request(
    c: &Connection,
    host: &crate::embedding::HostIdentity,
    occurrence: &Occurrence,
) -> Result<RequestId> {
    let source = &occurrence.origin;
    if source.request != occurrence.request {
        let local: bool = c.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM requests r JOIN request_items i ON i.request_id=r.id
             WHERE r.id=?1 AND r.branch=?2 AND r.embedded_run=?3 AND r.embedded_incarnation IS NOT NULL
             AND i.position=?4 AND i.item_hash=?5)",
        )?.query_row(
            params![source.request.0, host.actor.0, host.run, source.position, source.hash.0],
            |row| row.get(0),
        )?;
        if local {
            return Ok(source.request.clone());
        }
    }
    Ok(occurrence.request.clone())
}

impl Store {
    /// Bind the next provider projection to the actual transport selection.
    pub fn initialize_context_target(
        &self,
        identity: &ConversationIdentity,
        target: &ContextProjectionTarget,
    ) -> Result<()> {
        if target.model.trim().is_empty() {
            return Err(ContextError::InvalidModel.into());
        }
        let mut c = self.lock()?;
        c.write_transaction(|tx| {
            validate_identity(tx, &self.store_id, identity)?;
            save_target(tx, identity, target)
        })
    }

    /// Preflight an exact retained context for its resolved destination.
    pub fn preflight_context_target(
        &self,
        head: &RequestId,
        identity: &ConversationIdentity,
        target: &ContextProjectionTarget,
    ) -> Result<()> {
        let mut c = self.lock()?;
        c.read_transaction(|tx| {
            validate_identity(tx, &self.store_id, identity)?;
            if branch(tx, head)? != identity.actor().0 {
                return Err(StoreError::OperationOriginMismatch);
            }
            preflight_target(tx, head, target).map(drop)
        })
    }
    pub(crate) fn context_call_cut_tx(
        tx: &Transaction<'_>,
        operation: &OperationId,
        head: &RequestId,
    ) -> Result<usize> {
        let origin = original_call(tx, operation)?;
        let matches = history(tx, head, true)?
            .iter()
            .enumerate()
            .filter(|(_, i)| i.origin == origin)
            .map(|(n, _)| n)
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [cut] => Ok(*cut),
            _ => Err(ContextError::MissingCall.into()),
        }
    }

    pub(crate) fn context_committed_head_tx(
        tx: &Transaction<'_>,
        operation: &OperationId,
    ) -> Result<Option<RequestId>> {
        Ok(receipt(tx, operation)?
            .filter(transactions::is_committed)
            .map(|r| r.deferred_head))
    }

    pub fn initialize_context_model(
        &self,
        identity: &ConversationIdentity,
        model: &str,
    ) -> Result<()> {
        if model.trim().is_empty() {
            return Err(ContextError::InvalidModel.into());
        }
        let mut c = self.lock()?;
        c.write_transaction(|tx| {
            validate_identity(&tx, &self.store_id, identity)?;
            let mut current = state(&tx, identity)?;
            if current.model.is_none() {
                current.model = Some(model.into());
                save_state(&tx, identity, &current)?;
            }

            Ok(())
        })
    }

    /// Observe the actual current head and effective selection in one snapshot.
    pub fn effective_inference_selection(
        &self,
        identity: &ConversationIdentity,
        default_model: &str,
        default_effort: crate::model::Effort,
    ) -> Result<crate::context::EffectiveInferenceSelection> {
        let mut c = self.lock()?;
        c.read_transaction(|tx| {
            validate_identity(tx, &self.store_id, identity)?;
            let head = match identity {
                ConversationIdentity::Embedded {
                    run,
                    actor,
                    incarnation,
                } => {
                    let frontier = embedded_round::frontier(
                        tx,
                        &crate::embedding::HostIdentity {
                            run: run.clone(),
                            actor: actor.clone(),
                            incarnation: incarnation.clone(),
                        },
                    )?;
                    frontier.pending_head.or(frontier.settled_head)
                }
                ConversationIdentity::Standalone { actor, .. } => {
                    let head: Option<Option<String>> = tx
                        .query_row(
                            "SELECT head_request FROM agents WHERE path=?1",
                            [&actor.0],
                            |row| row.get(0),
                        )
                        .optional()?;
                    head.ok_or(ContextError::UnsupportedState)?.map(RequestId)
                }
            };
            let current = state(tx, identity)?;
            let items = match &head {
                Some(head) => checked_projection(
                    tx,
                    head,
                    &history(tx, head, true)?,
                    current.model.as_deref(),
                    None,
                    current.route.zip(current.protocol),
                    current.native_transport.as_ref(),
                )?
                .into_items()
                .into_iter()
                .map(|(_, _, item, _)| item)
                .collect::<Vec<_>>(),
                None => Vec::new(),
            };
            Ok(crate::context::EffectiveInferenceSelection {
                model: current.model.unwrap_or_else(|| default_model.into()),
                effort: Item::effective_effort(&items, default_effort),
                head,
            })
        })
    }

    pub fn context_model(&self, identity: &ConversationIdentity) -> Result<Option<String>> {
        let c = self.lock()?;
        validate_identity(&c, &self.store_id, identity)?;
        Ok(state(&c, identity)?.model)
    }

    pub fn context_request_state(
        &self,
        head: &RequestId,
        identity: &ConversationIdentity,
    ) -> Result<ContextRequestState> {
        self.context_request_state_with_transport(head, identity, None)
    }

    /// Use the current staged model and the actual per-request transport contract.
    pub fn context_request_state_for_transport(
        &self,
        head: &RequestId,
        identity: &ConversationIdentity,
        transport: &crate::transport::PreparedTransportSelection,
    ) -> Result<ContextRequestState> {
        self.context_request_state_with_transport(head, identity, Some(transport))
    }

    fn context_request_state_with_transport(
        &self,
        head: &RequestId,
        identity: &ConversationIdentity,
        transport: Option<&crate::transport::PreparedTransportSelection>,
    ) -> Result<ContextRequestState> {
        let _projection =
            tracing::debug_span!(target: "harness::runtime_cost", "context_request_state",
            request_id = %head.0, actor = %identity.actor().0)
            .entered();
        let mut c = {
            let _wait = tracing::debug_span!(target: "harness::runtime_cost", "sqlite_mutex_wait")
                .entered();
            self.lock()?
        };
        let transaction_span = tracing::debug_span!(target: "harness::runtime_cost", "projected_history_transaction", output_items = tracing::field::Empty, completed = false);
        let _transaction = transaction_span.enter();
        let result: Result<_> = c.write_transaction(|tx| {
            validate_identity(&tx, &self.store_id, identity)?;
            if branch(&tx, head)? != identity.actor().0 {
                return Err(StoreError::OperationOriginMismatch);
            }
            let result = context_request_state_tx(&tx, head, identity, transport)?;

            Ok(result)
        });
        let result = result?;
        transaction_span.record("output_items", result.history.len());
        transaction_span.record("completed", true);
        Ok(result)
    }

    /// Include the current pending request without widening the actor's exact binding.
    /// Frontier, retained context and model-response observations share one transaction.
    pub fn embedded_conversation_history(
        &self,
        host: &crate::embedding::HostIdentity,
    ) -> Result<EmbeddedConversationHistory> {
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
        let frontier = embedded_round::frontier(&tx, host)?;
        let head = frontier
            .pending_head
            .as_ref()
            .or(frontier.settled_head.as_ref())
            .cloned();
        let history = match &head {
            Some(head) => {
                let retained = history(tx, head, true)?;
                retained.iter().map(|occurrence| {
                    let reflected = occurrence.output_operation.as_ref().filter(|_| !occurrence.has_tool_text_edit()).map(|operation| {
                        super::result_inspection::reflected_output(tx, operation, &occurrence.item)
                    }).transpose()?.flatten();
                    let item = match reflected {
                        Some(item) => item,
                        None => project_context_note(occurrence)?,
                    };
                    let hash = if item != occurrence.item {
                        Store::put_item_tx(tx, &item)?
                    } else {
                        occurrence.hash.clone()
                    };
                    Ok((reflected_request(tx, host, occurrence)?, hash, item))
                }).collect::<Result<Vec<_>>>()?
            },
            None => Vec::new(),
        };
        let requests: HashSet<_> = history
            .iter()
            .map(|(request, _, _)| request.clone())
            .chain(head.iter().cloned())
            .collect();
        let mut responses = HashMap::new();
        for request in requests {
            let response = match super::replay::recorded_response_identity(&tx, &request)? {
                Some(response) => EmbeddedModelResponseState::Completed {
                    response_id: response.response_id,
                },
                None => {
                    let interrupted: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM events WHERE request_id=?1 AND kind='model_interrupted')",
                        [&request.0], |row| row.get(0),
                    )?;
                    let synthetic: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM session_state WHERE session_id='harness:compaction:' || ?1)",
                        [&request.0], |row| row.get(0),
                    )?;
                    if interrupted {
                        EmbeddedModelResponseState::Interrupted
                    } else if frontier.pending_head.as_ref() == Some(&request) && !synthetic {
                        EmbeddedModelResponseState::InProgress
                    } else {
                        EmbeddedModelResponseState::Unknown
                    }
                }
            };
            responses.insert(request, response);
        }

        Ok(EmbeddedConversationHistory {
            head,
            history,
            responses,
        })
        })
    }

    pub(crate) fn history_occurrences(&self, head: &RequestId) -> Result<Vec<Occurrence>> {
        history(&*self.lock()?, head, true)
    }

    pub fn context_history(&self, head: &RequestId) -> Result<Vec<(RequestId, ItemHash, Item)>> {
        let c = self.lock()?;
        Ok(history(&c, head, true)?
            .into_iter()
            .map(|i| (i.request, i.hash, i.item))
            .collect())
    }

    pub fn read_context(&self, head: &RequestId) -> Result<ContextDocument> {
        let mut c = self.lock()?;
        c.read_transaction(|tx| {
            let all = history(tx, head, true)?;
            let document = ContextDocument {
                blocks: blocks(tx, &all, all.len(), None)?
                    .into_iter()
                    .map(|b| b.block)
                    .collect(),
            };
            Ok(document)
        })
    }

    pub fn begin_context(
        &self,
        operation: &OperationId,
        head: &RequestId,
    ) -> Result<ContextSnapshot> {
        let mut c = self.lock()?;
        c.read_transaction(|tx| {
            validate_identity(tx, &self.store_id, &operation.origin)?;
            if branch(tx, head)? != operation.origin.actor().0 {
                return Err(StoreError::OperationOriginMismatch);
            }
            let claim:Option<String>=tx.query_row("SELECT state FROM claims WHERE origin=?1 AND origin_request_id=?2 AND call_id=?3 AND request_id=?2",params![serde_json::to_string(&operation.origin)?,operation.request.0,operation.call.0],|r|r.get(0)).optional()?;
            if claim.as_deref() != Some("pending") {
                return Err(StoreError::CheckpointBoundaryNotPending(operation.clone()));
            }
            let origin = original_call(tx, operation)?;
            let all = history(tx, head, true)?;
            let matches = all
                .iter()
                .enumerate()
                .filter(|(_, i)| i.origin == origin)
                .map(|(n, _)| n)
                .collect::<Vec<_>>();
            let [cut] = matches.as_slice() else {
                return Err(ContextError::MissingCall.into());
            };
            let target = optional_projection_target(tx, &operation.origin)?;
            let stored = blocks(tx, &all, *cut, target.as_ref())?;
            let document = ContextDocument {
                blocks: stored.iter().map(|b| b.block.clone()).collect(),
            };
            let generation = state(tx, &operation.origin)?.generation;
            let snapshot = ContextSnapshot {
                document,
                generation,
                head: head.clone(),
                operation: operation.clone(),
                prefix: all[..*cut].to_vec(),
                blocks: stored,
                store_id: self.store_id.clone(),
                seal: SnapshotSeal {
                    operation: operation.clone(),
                    head: head.clone(),
                    generation,
                },
            };
            Ok(snapshot)
        })
    }

    pub fn context_receipt(&self, operation: &OperationId) -> Result<Option<ContextCommitReceipt>> {
        receipt(&*self.lock()?, operation)
            .map(|r| r.filter(transactions::is_committed).map(|r| r.receipt))
    }

    pub fn commit_context(&self, commit: ContextCommit<'_>) -> Result<ContextCommitReceipt> {
        self.commit_context_inner(
            commit,
            None,
            crate::provider::OutputFormat::LegacyOpaque,
            &|| false,
        )
    }

    pub fn commit_context_guarded(
        &self,
        commit: ContextCommit<'_>,
        cancelled: impl Fn() -> bool,
    ) -> Result<ContextCommitReceipt> {
        self.commit_context_inner(
            commit,
            None,
            crate::provider::OutputFormat::LegacyOpaque,
            &cancelled,
        )
    }

    pub(crate) fn commit_context_guarded_formatted(
        &self,
        commit: ContextCommit<'_>,
        format: crate::provider::OutputFormat,
        cancelled: impl Fn() -> bool,
    ) -> Result<ContextCommitReceipt> {
        self.commit_context_inner(commit, None, format, &cancelled)
    }

    pub fn restore_context_commit_guarded(
        &self,
        snapshot: &ContextSnapshot,
        evidence: &ContextCommitEvidence,
        output: &JobOutput,
        pending: &[OperationId],
        cancelled: impl Fn() -> bool,
    ) -> Result<ContextCommitReceipt> {
        let draft = ContextDraft {
            document: snapshot.document.clone(),
            next_model: evidence.model.clone(),
            next_effort: evidence.next_effort,
        };
        self.commit_context_inner(
            ContextCommit {
                snapshot,
                draft: &draft,
                output,
                pending,
            },
            Some(evidence),
            evidence.replay_output_format(&snapshot.operation)?,
            &cancelled,
        )
    }

    pub fn restore_context_commit(
        &self,
        snapshot: &ContextSnapshot,
        evidence: &ContextCommitEvidence,
        output: &JobOutput,
        pending: &[OperationId],
    ) -> Result<ContextCommitReceipt> {
        let draft = ContextDraft {
            document: snapshot.document.clone(),
            next_model: evidence.model.clone(),
            next_effort: evidence.next_effort,
        };
        self.commit_context_inner(
            ContextCommit {
                snapshot,
                draft: &draft,
                output,
                pending,
            },
            Some(evidence),
            evidence.replay_output_format(&snapshot.operation)?,
            &|| false,
        )
    }

    pub fn context_commit_evidence(
        &self,
        operation: &OperationId,
    ) -> Result<Option<ContextCommitEvidence>> {
        let c = self.lock()?;
        let Some(record) = receipt(&c, operation)?.filter(transactions::is_committed) else {
            return Ok(None);
        };
        if !matches!(record.version, 2 | 3 | 4 | 5)
            || terminal::exact_terminal(&c, operation)?.map(|(hash, outcome, _)| (hash, outcome))
                != Some((record.output.clone(), TerminalOutcome::Success))
        {
            return Err(ContextError::UnsupportedState.into());
        }
        let load = |hash: &ItemHash| -> Result<Item> {
            let raw: String =
                c.query_row("SELECT json FROM items WHERE hash=?1", [&hash.0], |r| {
                    r.get(0)
                })?;
            let item = Item(serde_json::from_str(&raw)?);
            if ItemHash(
                blake3::hash(&serde_json::to_vec(&item)?)
                    .to_hex()
                    .to_string(),
            ) != *hash
            {
                return Err(ContextError::UnsupportedState.into());
            }
            Ok(item)
        };
        let output = load(&record.output)?;
        if output.0["call_id"].as_str() != Some(operation.call.0.as_str()) {
            return Err(ContextError::UnsupportedState.into());
        }
        if record.version >= 4 {
            let frozen = history(&c, &record.deferred_head, true)?;
            if frozen.len() < record.prefix.len()
                || !frozen
                    .iter()
                    .zip(&record.prefix)
                    .all(|(occurrence, entry)| {
                        entry.origin.as_ref() == Some(&occurrence.origin)
                            && entry.hash == occurrence.hash
                            && entry.sources == occurrence.sources
                            && entry.note == occurrence.note
                            && entry.pin == occurrence.pin
                            && entry.overlays == occurrence.overlays
                    })
            {
                return Err(ContextError::UnsupportedState.into());
            }
        }
        let prefix = record
            .prefix
            .iter()
            .map(|p| {
                Ok((
                    load(&p.hash)?,
                    p.sources.clone(),
                    p.note,
                    p.overlays.clone(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(ContextCommitEvidence {
            version: record.version,
            original_operation: record.original_operation.unwrap_or(record.operation),
            prefix,
            pins: record
                .prefix
                .iter()
                .enumerate()
                .filter_map(|(i, entry)| entry.pin.clone().map(|key| (i, key)))
                .collect(),
            prefix_origins: (record.version >= 4)
                .then(|| {
                    record
                        .prefix
                        .iter()
                        .map(|entry| entry.origin.clone().ok_or(ContextError::UnsupportedState))
                        .collect::<std::result::Result<Vec<_>, _>>()
                })
                .transpose()?,
            retained_exchanges: if record.transaction.is_some() {
                let transaction: crate::context::ContextTransactionDraft =
                    serde_json::from_str(&record.candidate)?;
                transaction
                    .patch
                    .changes
                    .into_iter()
                    .filter_map(|change| match change {
                        crate::context::ContextChange::AppendRetainedExchange { source } => {
                            Some(source)
                        }
                        _ => None,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            output,
            invocation: load(&original_call(&c, operation)?.hash)?,
            model: record.receipt.model,
            next_effort: record.next_effort,
        }))
    }

    fn commit_context_inner(
        &self,
        commit: ContextCommit<'_>,
        replay: Option<&ContextCommitEvidence>,
        format: crate::provider::OutputFormat,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<ContextCommitReceipt> {
        let mut c = self.lock()?;
        c.write_transaction(|tx| {
            self.commit_context_tx(tx, commit, replay, format, cancelled, None)
        })
    }

    fn commit_context_tx(
        &self,
        tx: &Transaction<'_>,
        commit: ContextCommit<'_>,
        replay: Option<&ContextCommitEvidence>,
        format: crate::provider::OutputFormat,
        cancelled: &dyn Fn() -> bool,
        transaction: Option<&crate::context::ContextTransactionDraft>,
    ) -> Result<ContextCommitReceipt> {
        let ContextCommit {
            snapshot,
            draft,
            output,
            pending,
        } = commit;
        if snapshot.store_id != self.store_id
            || snapshot.operation != snapshot.seal.operation
            || snapshot.head != snapshot.seal.head
            || snapshot.generation != snapshot.seal.generation
        {
            return Err(ContextError::InvalidReference.into());
        }
        let JobOutput::Completed(Ok(_)) = output else {
            return Err(ContextError::Ineligible.into());
        };

        validate_identity(&tx, &self.store_id, &snapshot.operation.origin)?;
        let call = super::validation::invocation_item(
            &tx,
            &snapshot.operation.request,
            &snapshot.operation.call,
        )?
        .ok_or(ContextError::MissingCall)?;
        let output_item = Item::tool_output_with_format(
            &snapshot.operation.call,
            call.input.kind(),
            output,
            format,
        );
        let output_hash = Self::put_item_tx(&tx, &output_item)?;
        if let Some(evidence) = replay {
            if evidence.version >= 4
                && evidence
                    .prefix_origins
                    .as_ref()
                    .is_none_or(|origins| origins.len() != evidence.prefix.len())
            {
                return Err(ContextError::UnsupportedState.into());
            }
            let original = original_call(&tx, &snapshot.operation)?;
            let raw: String = tx.query_row(
                "SELECT json FROM items WHERE hash=?1",
                [&original.hash.0],
                |r| r.get(0),
            )?;
            let local_invocation: Item = serde_json::from_str(&raw)?;
            let mut expected_invocation = evidence.invocation.clone();
            expected_invocation.0["call_id"] = json!(snapshot.operation.call.0);
            if expected_invocation != local_invocation {
                return Err(ContextError::Ineligible.into());
            }
            let mut expected = evidence.output.clone();
            expected.0["call_id"] = json!(snapshot.operation.call.0);
            if snapshot.operation != evidence.original_operation {
                expected
                    .0
                    .as_object_mut()
                    .ok_or(ContextError::UnsupportedState)?
                    .remove("output_format");
            }
            if expected != output_item {
                return Err(ContextError::Ineligible.into());
            }
        }
        let candidate = if let Some(evidence) = replay {
            let prefix = evidence
                .prefix
                .iter()
                .map(|(item, sources, note, overlays)| (item, sources, note, overlays))
                .collect::<Vec<_>>();
            if !evidence.pins.is_empty() {
                serde_json::to_string(&(
                    prefix,
                    &evidence.model,
                    evidence.next_effort,
                    &evidence.prefix_origins,
                    &evidence.pins,
                ))?
            } else if evidence.version >= 4 {
                serde_json::to_string(&(
                    prefix,
                    &evidence.model,
                    evidence.next_effort,
                    &evidence.prefix_origins,
                ))?
            } else {
                serde_json::to_string(&(prefix, &evidence.model, evidence.next_effort))?
            }
        } else if let Some(transaction) = transaction {
            serde_json::to_string(transaction)?
        } else {
            serde_json::to_string(draft)?
        };
        if let Some(record) = receipt(&tx, &snapshot.operation)? {
            let equivalent = record.candidate == candidate
                || (record.version == 2
                    && legacy_candidate_matches(&record.candidate, replay, draft, snapshot)?);
            if record.output != output_hash || !equivalent {
                return Err(StoreError::ConflictingReplayOutcome {
                    operation: snapshot.operation.clone(),
                });
            }

            return Ok(record.receipt);
        }
        if cancelled() {
            return Err(ContextError::Cancelled.into());
        }
        let mut current = state(&tx, &snapshot.operation.origin)?;
        if current.generation != snapshot.generation {
            return Err(ContextError::Conflict.into());
        }
        if let ConversationIdentity::Embedded {
            run,
            actor,
            incarnation,
        } = &snapshot.operation.origin
        {
            let identity = crate::embedding::HostIdentity {
                run: run.clone(),
                actor: actor.clone(),
                incarnation: incarnation.clone(),
            };
            let frontier = embedded_round::frontier(&tx, &identity)?;
            if frontier
                .pending_head
                .as_ref()
                .or(frontier.settled_head.as_ref())
                != Some(&snapshot.head)
            {
                return Err(ContextError::Conflict.into());
            }
        }
        let all = history(&tx, &snapshot.head, true)?;
        if all.len() < snapshot.prefix.len() || all[..snapshot.prefix.len()] != snapshot.prefix {
            return Err(ContextError::Conflict.into());
        }
        let origin = original_call(&tx, &snapshot.operation)?;
        if all
            .get(snapshot.prefix.len())
            .is_none_or(|i| i.origin != origin)
        {
            return Err(ContextError::Conflict.into());
        }
        // Saved documents can retain content dropped by an earlier rewrite.
        // Resolve those references only from immutable ancestry before the
        // original issuing call; post-call envelopes never become editable.
        let current_refs = snapshot
            .blocks
            .iter()
            .filter_map(|b| match &b.block {
                ContextBlock::Text {
                    reference: Some(r), ..
                }
                | ContextBlock::Native { reference: r, .. } => Some(r),
                _ => None,
            })
            .collect::<HashSet<_>>();
        let current_sources = snapshot
            .prefix
            .iter()
            .flat_map(|i| i.sources.iter())
            .collect::<HashSet<_>>();
        let historical_needed = if let Some(evidence) = replay {
            // Equal current bytes cannot prove a native segment's owner.
            // Include bounded ancestry before checking whole-group uniqueness.
            evidence
                .prefix
                .iter()
                .any(|(item, _, _, _)| message(item).is_none())
        } else {
            draft.document.blocks.iter().any(|b| match b {
                ContextBlock::Native { reference, .. }
                | ContextBlock::Text {
                    reference: Some(reference),
                    ..
                } => !current_refs.contains(reference),
                ContextBlock::Text {
                    reference: None,
                    sources,
                    ..
                } => sources
                    .iter()
                    .any(|r| !current_refs.contains(r) && !current_sources.contains(r)),
            })
        };
        let mut historic_blocks = Vec::new();
        if historical_needed {
            let mut q = tx.prepare("WITH RECURSIVE lineage(id,parent_id,depth) AS (SELECT id,parent_id,0 FROM requests WHERE id=?1 UNION ALL SELECT r.id,r.parent_id,lineage.depth+1 FROM requests r JOIN lineage ON r.id=lineage.parent_id) SELECT id FROM lineage ORDER BY depth DESC")?;
            let ancestors = q
                .query_map([&snapshot.operation.request.0], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(q);
            for ancestor in ancestors {
                let historic = history(&tx, &RequestId(ancestor), true)?;
                let cut = historic
                    .iter()
                    .position(|i| i.origin == origin)
                    .unwrap_or(historic.len());
                historic_blocks.extend(blocks(
                    &tx,
                    &historic,
                    cut,
                    optional_projection_target(tx, &snapshot.operation.origin)?.as_ref(),
                )?);
            }
        }
        let mut available = snapshot.blocks.clone();
        for block in historic_blocks {
            let identity = match &block.block {
                ContextBlock::Text {
                    reference: Some(r), ..
                }
                | ContextBlock::Native { reference: r, .. } => r,
                _ => continue,
            };
            if !available.iter().any(|b| match &b.block {
                ContextBlock::Text {
                    reference: Some(r), ..
                }
                | ContextBlock::Native { reference: r, .. } => r == identity,
                _ => false,
            }) {
                available.push(block)
            }
        }
        let mut rewritten = Vec::<Occurrence>::new();
        let mut seen = HashSet::new();
        let mut last_native = None;
        let mut last_historical_native = None;
        if let Some(evidence) = replay {
            for source in &evidence.retained_exchanges {
                let items = retained_exchange::qualified_items(tx, snapshot, source)?;
                let identity = reference(&items);
                if !available.iter().any(|block| matches!(&block.block, ContextBlock::Native {reference, ..} if reference == &identity)) {
                    let output_owners = HashMap::from([(items[1].origin.clone(), &items[0])]);
                    let texts = visible_texts(tx, &output_owners, &items, &HashSet::new())?;
                    available.push(StoredBlock {
                        block: ContextBlock::Native { reference: identity, kind: ContextNativeKind::CompletedExchange, preview: preview(&items)?, protected: false, texts },
                        items, opaque: false, mandatory: false,
                    });
                }
            }
            let mut native = HashMap::<ItemHash, Vec<&StoredBlock>>::new();
            let mut text = HashMap::<ItemHash, Vec<&Occurrence>>::new();
            let replay_available = available
                .iter()
                .map(|stored| replay_native_selection(stored, evidence))
                .collect::<Result<Vec<_>>>()?;
            for stored in &replay_available {
                match &stored.block {
                    ContextBlock::Native { .. } => {
                        native
                            .entry(stored.items[0].hash.clone())
                            .or_default()
                            .push(stored);
                    }
                    ContextBlock::Text { .. } => {
                        text.entry(stored.items[0].hash.clone())
                            .or_default()
                            .push(&stored.items[0]);
                    }
                }
            }
            let mut used_origins = HashSet::new();
            let mut cursor = 0;
            while cursor < evidence.prefix.len() {
                let (item, sources, note, overlays) = &evidence.prefix[cursor];
                let hash = Self::put_item_tx(&tx, item)?;
                let mut matching = native
                        .get(&hash)
                        .into_iter()
                        .flatten()
                        .filter(|stored| {
                            let end = cursor + stored.items.len();
                            let current = matches!(&stored.block, ContextBlock::Native {reference,..} if current_refs.contains(reference));
                            (!stored.mandatory || current)
                                && end <= evidence.prefix.len()
                                && evidence.prefix_origins.as_ref().is_none_or(|origins| {
                                    stored.items.iter().enumerate().all(|(offset, occurrence)|
                                        origins.get(cursor + offset) == Some(&occurrence.origin))
                                })
                                && stored.items.iter().zip(&evidence.prefix[cursor..end]).all(
                                    |(local, (item, _, _, _))| {
                                        local.item == *item && !used_origins.contains(&local.origin)
                                    },
                                )
                        })
                        .copied()
                        .collect::<Vec<_>>();
                // Historical views can differ only by independently removed
                // notes. Equal retained origin sequences name the same native
                // owner, not competing authority to reconstruct an envelope.
                let mut owners = HashSet::new();
                matching.retain(|stored| {
                    owners.insert(
                        stored
                            .items
                            .iter()
                            .map(|item| item.origin.clone())
                            .collect::<Vec<_>>(),
                    )
                });
                match matching.as_slice() {
                    [stored] => {
                        // A native segment has one local owner. Resolve every
                        // occurrence together so equal result bytes cannot splice
                        // another invocation's companion into the restored group.
                        for occurrence in &stored.items {
                            used_origins.insert(occurrence.origin.clone());
                        }
                        let mut candidate = stored.block.clone();
                        let mut restored = stored.items.clone();
                        for (local, (_, _, _, overlays)) in
                            restored.iter_mut().zip(&evidence.prefix[cursor..])
                        {
                            local.overlays = overlays.clone();
                            project_bodies(local)?;
                        }
                        if let ContextBlock::Native { texts, .. } = &mut candidate {
                            for field in texts {
                                let local = restored
                                    .iter()
                                    .find(|item| {
                                        reference(std::slice::from_ref(item)) == field.reference
                                    })
                                    .ok_or(ContextError::InvalidReference)?;
                                field.text = text_body(&project_bodies(local)?, &field.selector)
                                    .ok_or(ContextError::InvalidReference)?
                                    .into();
                            }
                        }
                        rewritten.extend(edited_native(stored, &candidate)?);
                        cursor += stored.items.len();
                        continue;
                    }
                    [] => {}
                    _ => return Err(ContextError::ProtectedGroup.into()),
                }
                if message(item).is_none() {
                    return Err(ContextError::ProtectedGroup.into());
                }
                if let Some(existing) = text.get(&hash).into_iter().flatten().find(|i| {
                    !used_origins.contains(&i.origin)
                        && i.item == *item
                        && evidence
                            .prefix_origins
                            .as_ref()
                            .is_none_or(|origins| origins.get(cursor) == Some(&i.origin))
                }) {
                    used_origins.insert(existing.origin.clone());
                    let mut occurrence = (*existing).clone();
                    occurrence.sources = sources.clone();
                    occurrence.note = *note;
                    occurrence.overlays = overlays.clone();
                    project_bodies(&occurrence)?;
                    rewritten.push(occurrence);
                } else {
                    rewritten.push(Occurrence {
                        request: RequestId(String::new()),
                        position: 0,
                        hash: hash.clone(),
                        item: item.clone(),
                        output_operation: None,
                        sources: sources.clone(),
                        note: *note,
                        pin: None,
                        overlays: overlays.clone(),
                        origin: Origin {
                            request: RequestId(String::new()),
                            position: 0,
                            hash,
                        },
                    });
                }
                cursor += 1;
            }
            // Replay must preserve every protected local envelope as an intact
            // group; foreign evidence cannot replace local pending operations.
            for stored in &snapshot.blocks {
                let stored = replay_native_selection(stored, evidence)?;
                if (stored.mandatory || (stored.opaque && evidence.version >= 3))
                    && !rewritten.windows(stored.items.len()).any(|w| {
                        w.iter()
                            .map(|i| (&i.item, &i.origin))
                            .eq(stored.items.iter().map(|i| (&i.item, &i.origin)))
                    })
                {
                    return Err(ContextError::ProtectedGroup.into());
                }
            }
        } else {
            for block in &draft.document.blocks {
                match block {
                    ContextBlock::Native { reference, .. } => {
                        let (index,stored)=available.iter().enumerate().find(|(_,b)|matches!(&b.block,ContextBlock::Native{reference:r,..} if r==reference)).ok_or(ContextError::InvalidReference)?;
                        let edited = edited_native(stored, block)?;
                        if index >= snapshot.blocks.len() && stored.mandatory {
                            // A past pending call cannot be resurrected without
                            // its now-completed protocol companion, nor can a
                            // historical owner instruction replace today's spine.
                            return Err(ContextError::ProtectedGroup.into());
                        }
                        if !seen.insert(reference.clone()) {
                            return Err(ContextError::InvalidReference.into());
                        }
                        let ordering = if index < snapshot.blocks.len() {
                            &mut last_native
                        } else {
                            &mut last_historical_native
                        };
                        if ordering.is_some_and(|previous| index < previous) {
                            return Err(ContextError::NativeOrder.into());
                        }
                        *ordering = Some(index);
                        rewritten.extend(edited);
                    }
                    ContextBlock::Text {
                        reference: Some(reference),
                        role,
                        text,
                        sources,
                    } => {
                        let stored=available.iter().find(|b|matches!(&b.block,ContextBlock::Text{reference:Some(r),..} if r==reference)).ok_or(ContextError::InvalidReference)?;
                        if !seen.insert(reference.clone()) {
                            return Err(ContextError::InvalidReference.into());
                        }
                        let ContextBlock::Text {
                            role: old_role,
                            sources: old_sources,
                            ..
                        } = &stored.block
                        else {
                            unreachable!()
                        };
                        if role != old_role || sources != old_sources {
                            return Err(ContextError::InvalidReference.into());
                        }
                        let mut occurrence = stored.items[0].clone();
                        if message(&project_bodies(&occurrence)?)
                            .is_none_or(|(_, old)| old != *text)
                        {
                            set_overlay(
                                &mut occurrence,
                                &ContextTextSelector::MessageText { part: 0 },
                                text,
                            )?;
                        }
                        rewritten.push(occurrence);
                    }
                    ContextBlock::Text {
                        reference: None,
                        role,
                        text,
                        sources,
                    } => {
                        for source in sources {
                            if !available.iter().any(|b| match &b.block {
                                ContextBlock::Text {
                                    reference: Some(r), ..
                                }
                                | ContextBlock::Native { reference: r, .. } => r == source,
                                _ => false,
                            }) && !available
                                .iter()
                                .any(|b| b.items.iter().any(|i| i.sources.contains(source)))
                            {
                                return Err(ContextError::InvalidReference.into());
                            }
                        }
                        let item =
                            Item(json!({"type":"message","role":role.text(),"content":text}));
                        let hash = Self::put_item_tx(&tx, &item)?;
                        rewritten.push(Occurrence {
                            request: RequestId(String::new()),
                            position: 0,
                            origin: Origin {
                                request: RequestId(String::new()),
                                position: 0,
                                hash: hash.clone(),
                            },
                            hash,
                            item,
                            output_operation: None,
                            sources: sources.clone(),
                            note: true,
                            pin: None,
                            overlays: Vec::new(),
                        });
                    }
                }
            }
            for stored in &snapshot.blocks {
                if (stored.mandatory || stored.opaque)
                    && !matches!(&stored.block, ContextBlock::Native {reference, ..} if seen.contains(reference))
                {
                    return Err(ContextError::ProtectedGroup.into());
                }
            }
        }
        if let Some(evidence) = replay {
            retention::restore(&mut rewritten, &evidence.pins)?;
        }
        if let Some(transaction) = transaction {
            retention::apply(&mut rewritten, &transaction.patch)?;
            retained_exchange::append_changes(tx, snapshot, &transaction.patch, &mut rewritten)?;
        }
        if let Some(model) = &draft.next_model {
            if model.trim().is_empty() {
                return Err(ContextError::InvalidModel.into());
            }
        }
        let selected_model = draft.next_model.as_deref().or(current.model.as_deref());
        let mut prospective = rewritten.clone();
        prospective.extend_from_slice(&all[snapshot.prefix.len()..]);
        retention::validate(&prospective)?;
        // Publish through the output owner before checking the prospective
        // view. A refusal rolls this terminal and its exact occurrence back
        // with the rest of the context transaction.
        settle_success(&tx, &snapshot.operation, &output_hash)?;
        super::output_publication::append_tx(
            &tx,
            &snapshot.operation,
            &snapshot.operation.request,
            &snapshot.head,
        )?;
        let published = history(&tx, &snapshot.head, true)?
            .into_iter()
            .filter(|occurrence| occurrence.output_operation.as_ref() == Some(&snapshot.operation))
            .collect::<Vec<_>>();
        let [published] = published.as_slice() else {
            return Err(ContextError::UnsupportedState.into());
        };
        prospective.push(published.clone());
        checked_projection(
            &tx,
            &snapshot.head,
            &prospective,
            selected_model,
            Some(&snapshot.operation),
            current.route.zip(current.protocol),
            current.native_transport.as_ref(),
        )?;
        if cancelled() {
            return Err(ContextError::Cancelled.into());
        }
        let text_changed = rewritten
            .iter()
            .map(|i| (&i.hash, &i.sources, i.note, &i.overlays, &i.pin))
            .collect::<Vec<_>>()
            != snapshot
                .prefix
                .iter()
                .map(|i| (&i.hash, &i.sources, i.note, &i.overlays, &i.pin))
                .collect::<Vec<_>>();
        let model_changed = draft
            .next_model
            .as_ref()
            .is_some_and(|model| current.model.as_ref() != Some(model));
        let changed = text_changed || model_changed || draft.next_effort.is_some();
        let head = if text_changed {
            RequestId(uuid::Uuid::new_v4().to_string())
        } else {
            snapshot.head.clone()
        };
        let appended = rewritten
            .iter()
            .enumerate()
            .filter(|(_, occurrence)| occurrence.origin.request.0.is_empty())
            .map(|(position, occurrence)| {
                let mut occurrence = occurrence.clone();
                occurrence.origin.request = head.clone();
                occurrence.origin.position = position as i64;
                reference(std::slice::from_ref(&occurrence))
            })
            .collect::<Vec<_>>();
        let prefix_evidence = rewritten
            .iter()
            .enumerate()
            .map(|(position, i)| PrefixEvidence {
                hash: i.hash.clone(),
                sources: i.sources.clone(),
                note: i.note,
                pin: i.pin.clone(),
                overlays: i.overlays.clone(),
                origin: Some(if i.origin.request.0.is_empty() {
                    Origin {
                        request: head.clone(),
                        position: position as i64,
                        hash: i.hash.clone(),
                    }
                } else {
                    i.origin.clone()
                }),
            })
            .collect();
        if text_changed {
            tx.execute("INSERT INTO requests(id,parent_id,branch,created_at,embedded_run,embedded_incarnation,round_phase) SELECT ?1,id,branch,?2,embedded_run,embedded_incarnation,round_phase FROM requests WHERE id=?3",params![head.0,utc_millis(),snapshot.head.0])?;
            rewritten.extend_from_slice(&all[snapshot.prefix.len()..]);
            rewritten.push(published.clone());
            for (position, occurrence) in rewritten.iter_mut().enumerate() {
                if occurrence.origin.request.0.is_empty() {
                    occurrence.origin.request = head.clone();
                    occurrence.origin.position = position as i64;
                }
                insert_occurrence(&tx, &head, position as i64, occurrence)?;
            }
            tx.execute(
                "INSERT INTO session_state(session_id,state,updated_at) VALUES(?1,'true',?2)",
                params![format!("harness:compaction:{}", head.0), utc_millis()],
            )?;
            // Saved native groups can come from ancestry hidden by a prior cut.
            // Carry authority from every retained invocation's immutable origin.
            let carried = carry_native_claims(
                &tx,
                &rewritten,
                &snapshot.head,
                &head,
                &self.store_id,
                NativeClaimTransfer::RestoreReferences,
            )?;
            for operation in pending.iter().chain(std::iter::once(&snapshot.operation)) {
                if !carried.contains(operation) {
                    return Err(ContextError::ProtectedGroup.into());
                }
            }
        }
        if changed {
            current.generation = current
                .generation
                .checked_add(1)
                .ok_or(ContextError::UnsupportedState)?;
        }
        if let Some(model) = &draft.next_model {
            current.model = Some(model.clone());
        }
        save_state(&tx, &snapshot.operation.origin, &current)?;
        super::output_publication::append_tx(
            &tx,
            &snapshot.operation,
            &snapshot.operation.request,
            &head,
        )?;
        if let Some(effort) = draft.next_effort {
            // The successful output separates this update from every earlier
            // setting, preserving the already-issued request's input prefix.
            Self::set_effort_tx(&tx, &head, effort)?;
            // Publication supersedes every choice still pending at commit
            // admission; later choices keep the ordinary pending boundary.
            tx.execute(
                "DELETE FROM session_state WHERE session_id=?1",
                [Self::pending_effort_key(snapshot.operation.origin.actor())],
            )?;
        }
        let receipt = ContextCommitReceipt {
            head,
            generation: current.generation,
            changed,
            model: current.model,
        };
        let deferred_head = freeze_committed_context(&tx, &receipt.head, &self.store_id)?;
        let record = ReceiptRecord {
            deferred_head,
            version: if transaction.is_some() { 5 } else { 4 },
            transaction: transaction.map(|draft| transactions::TransactionRecord {
                patch_digest: transactions::patch_digest(&draft.patch),
                status: crate::context::ContextTransactionStatus::Committed(
                    crate::context::ContextTransactionReceipt {
                        head: receipt.head.clone(),
                        generation: receipt.generation,
                        changed: receipt.changed,
                        appended,
                    },
                ),
            }),
            next_effort: draft.next_effort,
            prefix: prefix_evidence,
            candidate,
            original_operation: replay.map(|e| e.original_operation.clone()),
            operation: snapshot.operation.clone(),
            output: output_hash,
            receipt: receipt.clone(),
        };
        tx.execute("INSERT INTO events(request_id,kind,payload,created_at) VALUES(?1,'context_commit',?2,?3)",params![receipt.head.0,serde_json::to_string(&record)?,utc_millis()])?;
        if cancelled() {
            return Err(ContextError::Cancelled.into());
        }

        Ok(receipt)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptRecord {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transaction: Option<transactions::TransactionRecord>,
    next_effort: Option<crate::model::Effort>,
    deferred_head: RequestId,
    prefix: Vec<PrefixEvidence>,
    candidate: String,
    original_operation: Option<OperationId>,
    operation: OperationId,
    output: ItemHash,
    receipt: ContextCommitReceipt,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrefixEvidence {
    hash: ItemHash,
    sources: Vec<ContextReference>,
    note: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<String>,
    #[serde(default)]
    overlays: Vec<ContextTextOverlay>,
    #[serde(default)]
    origin: Option<Origin>,
}

fn legacy_candidate_matches(
    candidate: &str,
    replay: Option<&ContextCommitEvidence>,
    draft: &ContextDraft,
    snapshot: &ContextSnapshot,
) -> Result<bool> {
    if let Some(evidence) = replay {
        if !evidence.pins.is_empty()
            || evidence
                .prefix
                .iter()
                .any(|(_, _, _, overlays)| !overlays.is_empty())
        {
            return Ok(false);
        }
        return Ok(candidate
            == serde_json::to_string(&(
                evidence
                    .prefix
                    .iter()
                    .map(|(item, sources, note, _)| (item, sources, note))
                    .collect::<Vec<_>>(),
                &evidence.model,
                evidence.next_effort,
            ))?);
    }
    let Ok(mut old) = serde_json::from_str::<ContextDraft>(candidate) else {
        return Ok(false);
    };
    let mut current = draft.clone();
    for block in &mut old.document.blocks {
        if let ContextBlock::Native { texts, .. } = block {
            texts.clear();
        }
    }
    for block in &mut current.document.blocks {
        if let ContextBlock::Native {
            reference, texts, ..
        } = block
        {
            if !texts.is_empty()
                && !snapshot.blocks.iter().any(|original| {
                    matches!(&original.block,
                ContextBlock::Native {reference: original_reference, texts: original_texts, ..}
                    if original_reference == reference && original_texts == texts)
                })
            {
                return Ok(false);
            }
            texts.clear();
        }
    }
    Ok(old == current)
}

fn receipt(c: &Connection, operation: &OperationId) -> Result<Option<ReceiptRecord>> {
    let mut q=c.prepare("SELECT payload FROM events WHERE kind='context_commit' AND json_extract(payload,'$.operation.request')=?1 AND json_extract(payload,'$.operation.call')=?2 ORDER BY id DESC LIMIT 2")?;
    let rows = q
        .query_map(params![operation.request.0, operation.call.0], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    match rows.as_slice() {
        [] => Ok(None),
        [raw] => {
            let record: ReceiptRecord = serde_json::from_str(raw)?;
            if !matches!(record.version, 2 | 3 | 4 | 5)
                || (record.version == 5) != record.transaction.is_some()
                || record.transaction.as_ref().is_some_and(|record| {
                    matches!(
                        record.status,
                        crate::context::ContextTransactionStatus::Staged
                            | crate::context::ContextTransactionStatus::Unknown(_)
                    )
                })
                || record.operation != *operation
                || (record.version >= 4
                    && record.prefix.iter().any(|entry| {
                        entry
                            .origin
                            .as_ref()
                            .is_none_or(|origin| origin.hash != entry.hash)
                    }))
                || (record.version == 2
                    && record.prefix.iter().any(|entry| !entry.overlays.is_empty()))
            {
                return Err(ContextError::UnsupportedState.into());
            }
            transactions::validate_record(c, &record)?;
            Ok(Some(record))
        }
        _ => Err(ContextError::UnsupportedState.into()),
    }
}

/// Frozen snapshots retain selected source ancestry without reading later
/// arrivals or inheriting claims beyond the copied cut.
pub(crate) fn insert_snapshot_request(
    tx: &Transaction<'_>,
    snapshot: &RequestId,
    source: Option<&RequestId>,
    branch: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO requests(id,parent_id,branch,created_at) VALUES(?1,?2,?3,?4)",
        params![
            snapshot.0,
            source.map(|head| head.0.as_str()),
            branch,
            utc_millis()
        ],
    )?;
    // The selected source supplies proof ancestry; history and pending claims
    // stop at the copied snapshot, independently of future source arrivals.
    tx.execute(
        "INSERT INTO session_state(session_id,state,updated_at) VALUES(?1,'true',?2)",
        params![format!("harness:compaction:{}", snapshot.0), utc_millis()],
    )?;
    Ok(())
}

/// Deferred children inherit a bounded immutable cut of committed context.
fn freeze_committed_context(
    tx: &Transaction<'_>,
    head: &RequestId,
    store_id: &str,
) -> Result<RequestId> {
    let snapshot = RequestId(uuid::Uuid::new_v4().to_string());
    insert_snapshot_request(
        tx,
        &snapshot,
        Some(head),
        &format!("harness:context-release:{}", snapshot.0),
    )?;
    let all = history(tx, head, true)?;
    validate_canonical_history(tx, &all)?;
    for (position, occurrence) in all.iter().enumerate() {
        insert_occurrence(tx, &snapshot, position as i64, occurrence)?;
    }
    carry_native_claims(
        tx,
        &all,
        head,
        &snapshot,
        store_id,
        NativeClaimTransfer::Current,
    )?;
    Ok(snapshot)
}

fn settle_success(tx: &Transaction<'_>, operation: &OperationId, hash: &ItemHash) -> Result<()> {
    let raw: String = tx.query_row("SELECT json FROM items WHERE hash=?1", [&hash.0], |row| {
        row.get(0)
    })?;
    let item: Item = serde_json::from_str(&raw)?;
    let format = item.output_format()?;
    if let Some((old, terminal, old_format)) = terminal::exact_terminal(tx, operation)?
        && (old != *hash || terminal != TerminalOutcome::Success || format != old_format)
    {
        return Err(StoreError::ConflictingReplayOutcome {
            operation: operation.clone(),
        });
    }
    let n=tx.execute("UPDATE claims SET state='settled',output_hash=?4,terminal_json=?5 WHERE origin=?1 AND origin_request_id=?2 AND call_id=?3 AND state='pending'",params![serde_json::to_string(&operation.origin)?,operation.request.0,operation.call.0,hash.0,terminal::encode_terminal(&TerminalOutcome::Success, format)?])?;
    if n == 0 {
        return Err(ContextError::Conflict.into());
    }
    Ok(())
}

/// Issuance and current claim state are distinct. Copies resolve the exact
/// operation on the consuming lineage before using a retained historical source.
#[derive(Clone, Copy, Debug)]
pub(super) enum NativeClaimTransfer {
    Current,
    RestoreReferences,
}

pub(super) fn carry_native_claims(
    tx: &Transaction<'_>,
    occurrences: &[Occurrence],
    consumer: &RequestId,
    head: &RequestId,
    store_id: &str,
    transfer: NativeClaimTransfer,
) -> Result<HashSet<OperationId>> {
    let mut carried = HashSet::new();
    for occurrence in occurrences {
        let Some(call) = occurrence
            .item
            .tool_call()
            .map_err(|_| ContextError::UnsupportedState)?
        else {
            continue;
        };
        let mut query = tx.prepare(
            "SELECT origin FROM claims WHERE request_id=?1 AND origin_request_id=?1 AND call_id=?2",
        )?;
        let origins = query
            .query_map(
                params![occurrence.origin.request.0, call.call_id.0],
                |row| row.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if origins.is_empty() && super::replay::is_validated_completion(tx, &occurrence.origin)? {
            continue;
        }
        let [origin] = origins.as_slice() else {
            return Err(ContextError::ProtectedGroup.into());
        };
        let operation = OperationId {
            origin: serde_json::from_str(origin)?,
            request: occurrence.origin.request.clone(),
            call: call.call_id,
        };
        if original_call(tx, &operation)? != occurrence.origin {
            return Err(ContextError::InvalidReference.into());
        }
        let (branch, run, incarnation): (String, Option<String>, Option<String>) = tx.query_row(
            "SELECT branch,embedded_run,embedded_incarnation FROM requests WHERE id=?1",
            [&operation.request.0],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let principal_matches = match &operation.origin {
            ConversationIdentity::Standalone { store, actor } => {
                store == store_id && actor.0 == branch && run.is_none() && incarnation.is_none()
            }
            ConversationIdentity::Embedded {
                run: owner_run,
                incarnation: owner_incarnation,
                actor,
            } => {
                actor.0 == branch
                    && !owner_run.is_empty()
                    && !owner_incarnation.is_empty()
                    && run.as_ref().is_none_or(|run| run == owner_run)
                    && incarnation
                        .as_ref()
                        .is_none_or(|incarnation| incarnation == owner_incarnation)
            }
        };
        if !principal_matches {
            return Err(StoreError::OperationOriginMismatch);
        }
        if carried.insert(operation.clone()) {
            let publications = occurrences
                .iter()
                .filter(|output| output.output_operation.as_ref() == Some(&operation))
                .collect::<Vec<_>>();
            let source = match publications.as_slice() {
                [publication] => ClaimSource::Restored {
                    consumer,
                    historical: &publication.origin.request,
                },
                [] => match transfer {
                    NativeClaimTransfer::Current => ClaimSource::Consumer(consumer),
                    NativeClaimTransfer::RestoreReferences => ClaimSource::Restored {
                        consumer,
                        historical: &occurrence.request,
                    },
                },
                _ => return Err(ContextError::ProtectedGroup.into()),
            };
            carry_claim(tx, &operation, source, head, occurrences)?;
        }
    }
    Ok(carried)
}

enum ClaimSource<'a> {
    Consumer(&'a RequestId),
    Restored {
        consumer: &'a RequestId,
        historical: &'a RequestId,
    },
}

fn carry_operation_claim(
    tx: &Transaction<'_>,
    operation: &OperationId,
    source: ClaimSource<'_>,
    target: &RequestId,
) -> Result<()> {
    let (consumer, historical) = match source {
        ClaimSource::Consumer(consumer) => (consumer, None),
        ClaimSource::Restored {
            consumer,
            historical,
        } => (consumer, Some(historical)),
    };
    // Claim state belongs to the consuming lineage. A retained invocation's
    // storage request identifies issuance, not the current claimant.
    if copy_nearest_claim(tx, operation, consumer, target)? {
        return Ok(());
    }
    if let Some(historical) = historical {
        // Saved native references can restore groups outside today's lineage.
        // This fallback is available only after exact source validation.
        if copy_nearest_claim(tx, operation, historical, target)? {
            return Ok(());
        }
        let n = tx.execute("INSERT INTO claims(origin,origin_request_id,call_id,request_id,state,output_hash,terminal_json) SELECT origin,origin_request_id,call_id,?4,state,output_hash,terminal_json FROM claims WHERE origin=?1 AND origin_request_id=?2 AND call_id=?3 AND request_id=origin_request_id", params![serde_json::to_string(&operation.origin)?,operation.request.0,operation.call.0,target.0])?;
        if n == 1 {
            return Ok(());
        }
    }
    Err(ContextError::ProtectedGroup.into())
}

fn copy_nearest_claim(
    tx: &Transaction<'_>,
    operation: &OperationId,
    consumer: &RequestId,
    target: &RequestId,
) -> Result<bool> {
    let n = tx.execute("WITH RECURSIVE lineage(id,parent_id,branch,depth) AS (SELECT id,parent_id,branch,0 FROM requests WHERE id=?4 UNION ALL SELECT p.id,p.parent_id,p.branch,l.depth+1 FROM requests p JOIN lineage l ON p.id=l.parent_id WHERE p.branch=l.branch AND NOT EXISTS(SELECT 1 FROM session_state s WHERE s.session_id='harness:compaction:' || l.id)) INSERT INTO claims(origin,origin_request_id,call_id,request_id,state,output_hash,terminal_json) SELECT c.origin,c.origin_request_id, c.call_id,?5,c.state,c.output_hash,c.terminal_json FROM claims c JOIN lineage l ON c.request_id=l.id WHERE c.origin=?1 AND c.origin_request_id=?2 AND c.call_id=?3 ORDER BY l.depth LIMIT 1", params![serde_json::to_string(&operation.origin)?,operation.request.0,operation.call.0,consumer.0,target.0])?;
    Ok(n == 1)
}

fn carry_claim(
    tx: &Transaction<'_>,
    operation: &OperationId,
    source: ClaimSource<'_>,
    head: &RequestId,
    occurrences: &[Occurrence],
) -> Result<()> {
    let issuing_call = original_call(tx, operation)?;
    if occurrences
        .iter()
        .filter(|occurrence| occurrence.origin == issuing_call)
        .count()
        != 1
    {
        return Err(ContextError::ProtectedGroup.into());
    }
    carry_operation_claim(tx, operation, source, head)
}

pub(super) fn compaction_generation(
    tx: &Transaction<'_>,
    store_id: &str,
    source: &RequestId,
    target: &RequestId,
    branch: &str,
) -> Result<()> {
    let before = history(tx, source, true)?
        .into_iter()
        .map(|i| i.hash)
        .collect::<Vec<_>>();
    let after = history(tx, target, false)?
        .into_iter()
        .filter(|i| i.request == *target)
        .map(|i| i.hash)
        .collect::<Vec<_>>();
    if before != after {
        let identity = identity_for_branch(tx, store_id, branch)?;
        let mut current = state(tx, &identity)?;
        current.generation = current
            .generation
            .checked_add(1)
            .ok_or(ContextError::UnsupportedState)?;
        save_state(tx, &identity, &current)?;
    }
    Ok(())
}

#[cfg(test)]
mod opaque_model_tests;
#[cfg(test)]
mod overlay_tests;
#[cfg(test)]
mod portability_tests;
#[cfg(test)]
mod projection_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "context/conversation_history_model_tests.rs"]
mod conversation_history_model_tests;

#[cfg(test)]
mod model_tool_projection_tests;

#[cfg(test)]
mod reasoning_tests;
