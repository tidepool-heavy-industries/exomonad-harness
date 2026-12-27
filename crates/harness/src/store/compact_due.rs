//! Automatic compaction follows the exact prior inference on this branch.
use super::{ProviderRequestPurpose, Result, Store, StoreError, replay};
use crate::{model::RequestId, transport::Usage};
use rusqlite::{OptionalExtension, params};

impl Store {
    /// A summary, a stopped attempt, or a fork's parent cannot make this
    /// request due. Aggregate usage also loses absent and large counters.
    pub(crate) fn prior_inference_usage(
        &self,
        head: &RequestId,
        branch: &str,
    ) -> Result<Option<Usage>> {
        let mut connection = self.lock()?;
        connection.read_transaction(|tx| {
            let completed: Option<Option<i64>> = tx
                .query_row(
                    "SELECT p.completion_event FROM provider_requests p
                 JOIN requests r ON r.id=p.request_id
                 WHERE p.request_id=?1 AND r.branch=?2 AND p.state='completed'
                   AND (r.round_phase IS NULL OR r.round_phase IN ('pending','completed'))",
                    params![head.0, branch],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(completed) = completed else {
                return Ok(None);
            };
            let record = replay::recorded_response_identity(tx, head)?
                .filter(|record| Some(record.event) == completed)
                .ok_or_else(|| StoreError::InvalidProviderEvidence(head.clone()))?;
            Ok((record.purpose == Some(ProviderRequestPurpose::Inference)).then_some(record.usage))
        })
    }

    /// Retry backoff belongs to the current history. The successor's compaction
    /// event is atomic with the handoff. Its parent (the discarded source) and
    /// older failures cannot suppress compaction of the new window.
    pub(crate) fn text_compaction_retry_bytes(&self, head: &RequestId) -> Result<Option<usize>> {
        let connection = self.lock()?;
        connection
            .query_row(
                "WITH RECURSIVE lineage(id,parent_id,branch) AS (
                 SELECT id,parent_id,branch FROM requests WHERE id=?1
                 UNION
                 SELECT p.id,p.parent_id,p.branch FROM requests p
                 JOIN lineage l ON p.id=l.parent_id AND p.branch=l.branch
                 WHERE NOT EXISTS (SELECT 1 FROM events
                                   WHERE request_id=l.id AND kind='compaction')
             )
             SELECT json_extract(payload,'$.source_bytes') FROM events
             WHERE kind='compaction_attempt' AND request_id IN (SELECT id FROM lineage)
               AND json_extract(payload,'$.outcome') IN ('failed','no_progress')
             ORDER BY id DESC LIMIT 1",
                [&head.0],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }
}
