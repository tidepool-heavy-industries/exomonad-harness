//! Operation ownership is issued with the durable output occurrence.
use super::{Result, Store, StoreError, terminal};
use crate::{
    context::Occurrence,
    item::{Item, ItemHash},
    model::{OperationId, RequestId},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::{HashMap, HashSet};

pub(crate) struct PublishedOperationOutput {
    pub operation: OperationId,
    pub item: Item,
}

pub(crate) struct RecoveryItem {
    pub request: RequestId,
    pub source_request: RequestId,
    pub item: Item,
    pub output: Option<PublishedOperationOutput>,
    pub kind: RecoveryItemKind,
}

pub(crate) enum RecoveryItemKind {
    Retained,
    ValidatedCompletion,
}

pub(crate) struct AppendedOperationOutput {
    pub item: Item,
    pub hash: ItemHash,
    pub appended: bool,
}

enum ItemOwnership<'a> {
    Ordinary,
    OperationOutput(&'a OperationId),
    HistoricalUnboundOutput,
}

fn invalid(operation: &OperationId, claimant: &RequestId) -> StoreError {
    StoreError::InvalidOutputPublication {
        operation: operation.clone(),
        claimant: claimant.clone(),
    }
}

fn inconsistent(request: &RequestId, position: i64) -> StoreError {
    StoreError::InconsistentOutputPublication {
        request: request.clone(),
        position,
    }
}

pub(crate) fn is_tool_output(item: &Item) -> bool {
    matches!(
        item.0["type"].as_str(),
        Some("function_call_output" | "custom_tool_call_output")
    )
}

pub(super) fn require_ordinary(item: &Item, request: &RequestId, position: i64) -> Result<()> {
    if is_tool_output(item) {
        return Err(StoreError::UnboundOutputPublication {
            request: request.clone(),
            position,
        });
    }
    Ok(())
}

fn ownership<'a>(
    item: &Item,
    operation: Option<&'a OperationId>,
    request: &RequestId,
    position: i64,
) -> Result<ItemOwnership<'a>> {
    match (is_tool_output(item), operation) {
        (false, None) => Ok(ItemOwnership::Ordinary),
        (false, Some(_)) => Err(inconsistent(request, position)),
        (true, None) => Ok(ItemOwnership::HistoricalUnboundOutput),
        (true, Some(operation)) if item.0["call_id"] == operation.call.0 => {
            Ok(ItemOwnership::OperationOutput(operation))
        }
        (true, Some(_)) => Err(inconsistent(request, position)),
    }
}

pub(super) fn validate_occurrence(occurrence: &Occurrence) -> Result<()> {
    ownership(
        &occurrence.item,
        occurrence.output_operation.as_ref(),
        &occurrence.request,
        occurrence.position,
    )
    .map(drop)
}

#[cfg(test)]
thread_local! {
    pub(super) static LEDGER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) struct RecoveryLedger {
    invocations: HashMap<OperationId, super::validation::IssuedInvocation>,
    sources: HashMap<(RequestId, i64), Occurrence>,
}

impl RecoveryLedger {
    pub(super) fn read(c: &Connection, history: &[Occurrence]) -> Result<Self> {
        #[cfg(test)]
        LEDGER_READS.with(|reads| reads.set(reads.get() + 1));
        let _ledger = tracing::debug_span!(target: "harness::runtime_cost", "recovery_ledger", input_items = history.len()).entered();
        let operations = history
            .iter()
            .filter_map(|occurrence| occurrence.output_operation.as_ref())
            .cloned()
            .collect::<HashSet<_>>();
        let invocations = {
            let _read = tracing::debug_span!(target: "harness::runtime_cost", "recovery_invocations", unique_operations = operations.len()).entered();
            super::validation::invocations_for_operations(c, &operations)?
        };
        let requests = history
            .iter()
            .filter(|occurrence| occurrence.output_operation.is_some())
            .map(|occurrence| occurrence.origin.request.clone())
            .collect::<HashSet<_>>();
        let sources = {
            let _read = tracing::debug_span!(target: "harness::runtime_cost", "recovery_sources", source_requests = requests.len()).entered();
            super::context::occurrences_for_requests(c, &requests)?
                .into_iter()
                .map(|occurrence| {
                    (
                        (occurrence.request.clone(), occurrence.position),
                        occurrence,
                    )
                })
                .collect()
        };
        Ok(Self {
            invocations,
            sources,
        })
    }
}

pub(super) fn validated_output<'a>(
    occurrence: &'a Occurrence,
    ledger: &'a RecoveryLedger,
) -> Result<Option<(&'a OperationId, &'a Item)>> {
    match ownership(
        &occurrence.item,
        occurrence.output_operation.as_ref(),
        &occurrence.request,
        occurrence.position,
    )? {
        ItemOwnership::Ordinary => Ok(None),
        ItemOwnership::HistoricalUnboundOutput => Err(StoreError::UnboundOutputPublication {
            request: occurrence.request.clone(),
            position: occurrence.position,
        }),
        ItemOwnership::OperationOutput(operation) => {
            let invocation = ledger
                .invocations
                .get(operation)
                .ok_or_else(|| inconsistent(&occurrence.request, occurrence.position))?;
            let kind = invocation.call.input.kind();
            super::validate_replay_output(&operation.call, kind, &occurrence.item)?;
            let source = ledger
                .sources
                .get(&(
                    occurrence.origin.request.clone(),
                    occurrence.origin.position,
                ))
                .ok_or_else(|| inconsistent(&occurrence.request, occurrence.position))?;
            if source.hash != occurrence.origin.hash {
                return Err(inconsistent(&occurrence.request, occurrence.position));
            }
            match ownership(
                &source.item,
                source.output_operation.as_ref(),
                &source.request,
                source.position,
            )? {
                ItemOwnership::OperationOutput(owner) if owner == operation => {}
                _ => return Err(inconsistent(&occurrence.request, occurrence.position)),
            }
            super::validate_replay_output(&operation.call, kind, &source.item)?;
            Ok(Some((operation, &source.item)))
        }
    }
}

fn decode(c: &Connection, occurrence: Occurrence, ledger: &RecoveryLedger) -> Result<RecoveryItem> {
    let output =
        validated_output(&occurrence, ledger)?.map(|(operation, item)| PublishedOperationOutput {
            operation: operation.clone(),
            item: item.clone(),
        });
    let kind = if occurrence.item.0["type"].as_str() == Some("function_call")
        && super::replay::is_validated_completion(c, &occurrence.origin)?
    {
        RecoveryItemKind::ValidatedCompletion
    } else {
        RecoveryItemKind::Retained
    };
    Ok(RecoveryItem {
        request: occurrence.request,
        source_request: occurrence.origin.request,
        item: occurrence.item,
        output,
        kind,
    })
}

impl RecoveryLedger {
    pub(super) fn recorded_settlement(&self, operation: &OperationId) -> Result<Option<&ItemHash>> {
        self.invocations
            .get(operation)
            .ok_or(StoreError::OperationOriginMismatch)?
            .recorded_settlement()
    }

    pub(super) fn issuing_call(&self, operation: &OperationId) -> Option<&crate::context::Origin> {
        self.invocations
            .get(operation)
            .map(|invocation| &invocation.occurrence)
    }
}

pub(super) fn append_tx(
    tx: &Transaction<'_>,
    operation: &OperationId,
    claimant: &RequestId,
    request: &RequestId,
) -> Result<AppendedOperationOutput> {
    // Claimant authority is checked here, in the same transaction as publication.
    // The persistent fact is the issuing operation, shared by inherited claimants.
    let retained = terminal::replay_claim(tx, operation, claimant)?
        .ok_or_else(|| invalid(operation, claimant))?;
    let hash = Store::put_item_tx(tx, &retained.item)?;
    let owner = serde_json::to_string(operation)?;
    let previous = {
        let mut query = tx.prepare("SELECT item_hash FROM request_items WHERE request_id=?1 AND output_operation=?2 ORDER BY position LIMIT 2")?;
        query
            .query_map(params![request.0, owner], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    match previous.as_slice() {
        [] => {}
        [previous] if previous == &hash.0 => {
            return Ok(AppendedOperationOutput {
                item: retained.item,
                hash,
                appended: false,
            });
        }
        _ => return Err(invalid(operation, claimant)),
    }
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM requests WHERE id=?1)",
        [&request.0],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(StoreError::MissingRequest(request.0.clone()));
    }
    let position: i64 = tx.query_row(
        "SELECT COALESCE(MAX(position)+1,0) FROM request_items WHERE request_id=?1",
        [&request.0],
        |row| row.get(0),
    )?;
    tx.execute("INSERT INTO request_items(request_id,position,item_hash,output_operation) VALUES (?1,?2,?3,?4)", params![request.0, position, hash.0, owner])?;
    super::chat::publish(tx, request, position, &hash, &retained.item)?;
    Ok(AppendedOperationOutput {
        item: retained.item,
        hash,
        appended: true,
    })
}

pub(super) fn validate_history(c: &Connection, history: &[Occurrence]) -> Result<RecoveryLedger> {
    let _validation = tracing::debug_span!(target: "harness::runtime_cost", "canonical_output_validation", input_items = history.len()).entered();
    let ledger = RecoveryLedger::read(c, history)?;
    for occurrence in history {
        validated_output(occurrence, &ledger)?;
    }
    Ok(ledger)
}

impl Store {
    /// Canonical retained output and its exact operation are one occurrence.
    /// An exact retry returns that occurrence instead of duplicating it.
    pub(crate) fn append_operation_output(
        &self,
        operation: &OperationId,
        claimant: &RequestId,
        request: &RequestId,
    ) -> Result<AppendedOperationOutput> {
        let _publication =
            tracing::debug_span!(target: "harness::runtime_cost", "append_operation_output",
            request_id = %request.0, origin_request_id = %operation.request.0,
            call_id = %operation.call.0, claimant_request_id = %claimant.0)
            .entered();
        let mut c = {
            let _wait = tracing::debug_span!(target: "harness::runtime_cost", "sqlite_mutex_wait")
                .entered();
            self.lock()?
        };
        let transaction_span = tracing::debug_span!(target: "harness::runtime_cost", "operation_output_transaction",
            committed = false, appended = tracing::field::Empty);
        let _transaction = transaction_span.enter();
        let output = c.write_transaction(|tx| append_tx(tx, operation, claimant, request))?;
        transaction_span.record("committed", true);
        transaction_span.record("appended", output.appended);
        Ok(output)
    }

    /// Publish a retained wait and its issuer-sealed continuation atomically.
    pub(crate) fn append_wait_output(
        &self,
        operation: &OperationId,
        claimant: &RequestId,
        request: &RequestId,
        continuation: Option<super::RecordedWaitContinuation>,
    ) -> Result<(Item, Vec<(Item, ItemHash)>)> {
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
            let output = append_tx(tx, operation, claimant, request)?;
            let items = match continuation {
                Some(continuation) => continuation.into_items(operation, &output.item)?,
                None => vec![],
            };
            let mut published = Vec::new();
            if output.appended { published.push((output.item.clone(), output.hash.clone())); }
            let owner = serde_json::to_string(operation)?;
            let position: i64 = tx.query_row(
                "SELECT position FROM request_items WHERE request_id=?1 AND output_operation=?2",
                params![request.0, owner], |row| row.get(0),
            )?;
            for (offset, item) in items.into_iter().enumerate() {
                let position = position + 1 + offset as i64;
                require_ordinary(&item, request, position)?;
                let hash = Store::put_item_tx(tx, &item)?;
                let existing: Option<String> = tx.query_row(
                    "SELECT item_hash FROM request_items WHERE request_id=?1 AND position=?2",
                    params![request.0, position], |row| row.get(0),
                ).optional()?;
                match existing {
                    Some(existing) if existing == hash.0 => {}
                    Some(_) => return Err(invalid(operation, claimant)),
                    None => {
                        tx.execute("INSERT INTO request_items(request_id,position,item_hash) VALUES (?1,?2,?3)", params![request.0, position, hash.0])?;
                        super::chat::publish(tx, request, position, &hash, &item)?;
                        published.push((item, hash));
                    }
                }
            }
            Ok((output.item, published))
        })
    }

    pub(crate) fn recovery_history(&self, head: &RequestId) -> Result<Vec<RecoveryItem>> {
        let _recovery = tracing::debug_span!(target: "harness::runtime_cost", "recovery_history", request_id = %head.0).entered();
        let c = {
            let _wait = tracing::debug_span!(target: "harness::runtime_cost", "sqlite_mutex_wait")
                .entered();
            self.lock()?
        };
        let history = {
            let _read =
                tracing::debug_span!(target: "harness::runtime_cost", "lineage_query_and_decode")
                    .entered();
            super::context::history(&c, head, true)?
        };
        let ledger = RecoveryLedger::read(&c, &history)?;
        let _decode = tracing::debug_span!(target: "harness::runtime_cost", "recovery_occurrence_decode", input_items = history.len()).entered();
        history
            .into_iter()
            .map(|occurrence| decode(&c, occurrence, &ledger))
            .collect()
    }
}

#[cfg(test)]
mod tests;
