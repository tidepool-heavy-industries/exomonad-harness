use super::*;
use crate::embedding::{
    BindingInitialAuthority, BindingSuccessorAuthority, BindingSuccessorCommit, EmbeddedError,
    HostIdentity, InitialContextNote,
};

enum InputAdmission {
    New(i64),
    Retained(i64),
}
impl InputAdmission {
    fn envelope(&self) -> i64 {
        match self {
            Self::New(id) | Self::Retained(id) => *id,
        }
    }
}

pub(crate) enum CommandInputAdmission {
    New(crate::server::CommandReceipt),
    Retained(crate::server::CommandReceipt),
}

pub(crate) enum EmbeddedInputState {
    Missing,
    Admitted,
    Included(crate::model::RequestId),
}

pub(super) fn matches_binding(c: &Connection, identity: &HostIdentity) -> rusqlite::Result<bool> {
    Ok(c.query_row(
        "SELECT run_id,incarnation FROM embedded_bindings WHERE agent_path=?1",
        [&identity.actor.0],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )
    .optional()?
    .is_some_and(|(run, incarnation)| run == identity.run && incarnation == identity.incarnation))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InitialContextSeedManifest {
    #[serde(rename = "type")]
    _kind: InitialContextSeedKind,
    version: u32,
    caller_seed: Option<String>,
    authored_seed: Option<String>,
    #[serde(default)]
    authored_notes: Vec<InitialContextNote>,
}

#[derive(serde::Deserialize)]
enum InitialContextSeedKind {
    #[serde(rename = "initial_context_seed")]
    InitialContextSeed,
}

fn initial_context_receipt(
    issuer: &HostIdentity,
    operation_id: &str,
    request: RequestId,
    caller_seed: Option<String>,
    authored_seed: Option<String>,
    authored_notes: Vec<InitialContextNote>,
    occurrences: Vec<crate::context::Occurrence>,
) -> std::result::Result<crate::embedding::InitialContextPublication, EmbeddedError> {
    let invalid = || {
        EmbeddedError::Binding(
            "initial context issuance disagrees with retained occurrences".into(),
        )
    };
    let caller_count = usize::from(caller_seed.is_some());
    let authored_count = if authored_notes.is_empty() {
        usize::from(authored_seed.as_ref().is_some_and(|s| !s.is_empty()))
    } else {
        authored_notes.len()
    };
    if occurrences.len() != caller_count + authored_count {
        return Err(invalid());
    }
    let (caller, authored) = occurrences.split_at(caller_count);
    if let Some(text) = &caller_seed {
        if caller[0].note || caller[0].item.0["content"] != *text || caller[0].pin.is_some() {
            return Err(invalid());
        }
    }
    for (index, item) in authored.iter().enumerate() {
        let (text, pin) = match authored_notes.get(index) {
            Some(note) => (note.text.as_str(), note.pin.as_deref()),
            None => (authored_seed.as_deref().ok_or_else(invalid)?, None),
        };
        if !item.note || item.item.0["content"] != text || item.pin.as_deref() != pin {
            return Err(invalid());
        }
    }
    let caller_reference = (!caller.is_empty()).then(|| super::context::reference(caller));
    let authored_reference = (!authored.is_empty()).then(|| super::context::reference(authored));
    let authored_seed = if authored_notes.is_empty() {
        authored_seed
    } else {
        Some(
            authored_notes
                .iter()
                .map(|n| n.text.as_str())
                .collect::<Vec<_>>()
                .join(
                    "

",
                ),
        )
    };
    Ok(crate::embedding::InitialContextPublication {
        issuer: issuer.clone(),
        operation_id: operation_id.into(),
        request,
        caller_seed,
        authored_seed,
        authored_notes,
        caller_reference,
        authored_reference,
    })
}

impl Store {
    pub(crate) fn seed_embedded_context(
        &self,
        identity: &HostIdentity,
        operation_id: &str,
        item: &Item,
    ) -> std::result::Result<RequestId, EmbeddedError> {
        self.seed_embedded_context_items(
            identity,
            operation_id,
            item,
            &[(item.clone(), false, None)],
        )
        .map(|(request, _)| request)
    }

    fn seed_embedded_context_items(
        &self,
        identity: &HostIdentity,
        operation_id: &str,
        manifest: &Item,
        items: &[(Item, bool, Option<&str>)],
    ) -> std::result::Result<(RequestId, Vec<crate::context::Occurrence>), EmbeddedError> {
        if operation_id.is_empty() {
            return Err(EmbeddedError::Binding(
                "empty context seed operation ID".into(),
            ));
        }
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
            if !matches_binding(tx, identity)? {
                return Err(EmbeddedError::Binding(
                    "context seed target is not bound to this host".into(),
                ));
            }
            let hash = Self::put_item_tx(tx, manifest)?;
            let existing: Option<(String, String)> = tx
                .query_row(
                    "SELECT request_id,item_hash FROM embedded_context_seeds \
                 WHERE run_id=?1 AND agent_path=?2 AND incarnation=?3 AND operation_id=?4",
                    params![
                        identity.run,
                        identity.actor.0,
                        identity.incarnation,
                        operation_id
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((request, previous_hash)) = existing {
                if hash.0 != previous_hash {
                    return Err(EmbeddedError::ConflictingSeed);
                }
                let request = RequestId(request);
                let references = super::context::request_occurrences(tx, &request)?;
                return Ok((request, references));
            }
            let started: bool = tx.query_row(
                "SELECT head_request IS NOT NULL \
                    OR EXISTS(SELECT 1 FROM requests WHERE branch=?1) \
                    OR EXISTS(SELECT 1 FROM envelopes WHERE recipient=?1) \
                 FROM agents WHERE path=?1",
                [&identity.actor.0],
                |row| row.get(0),
            )?;
            if started {
                return Err(EmbeddedError::SeedRequiresFreshConversation);
            }
            let request = RequestId(uuid::Uuid::new_v4().to_string());
            for (position, (item, _, _)) in items.iter().enumerate() {
                output_publication::require_ordinary(item, &request, position as i64)?;
            }
            // Synthetic settled history is not an admitted model round.
            tx.execute(
                "INSERT INTO requests(id,parent_id,branch,created_at) VALUES (?1,NULL,?2,?3)",
                params![request.0, identity.actor.0, utc_millis()],
            )?;
            for (position, (item, authored, pin)) in items.iter().enumerate() {
                let item_hash = Self::put_item_tx(tx, item)?;
                tx.execute(
                    "INSERT INTO request_items(request_id,position,item_hash,context_note,context_pin) VALUES (?1,?2,?3,?4,?5)",
                    params![request.0, position as i64, item_hash.0, authored, pin],
                )?;
            }
            tx.execute(
                "UPDATE agents SET head_request=?2 WHERE path=?1 AND head_request IS NULL",
                params![identity.actor.0, request.0],
            )?;
            tx.execute(
                "INSERT INTO embedded_context_seeds(run_id,agent_path,incarnation,operation_id,request_id,item_hash) \
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![identity.run, identity.actor.0, identity.incarnation, operation_id, request.0, hash.0],
            )?;
            let references = super::context::request_occurrences(tx, &request)?;
            Ok((request, references))
        })
    }

    pub(crate) fn seed_initial_context(
        &self,
        identity: &HostIdentity,
        operation_id: &str,
        caller_seed: Option<&str>,
        authored_seed: Option<&str>,
    ) -> std::result::Result<crate::embedding::InitialContextPublication, EmbeddedError> {
        self.publish_initial_context(identity, operation_id, caller_seed, authored_seed, &[])
    }

    pub(crate) fn seed_initial_notes(
        &self,
        identity: &HostIdentity,
        operation_id: &str,
        caller_seed: Option<&str>,
        notes: &[InitialContextNote],
    ) -> std::result::Result<crate::embedding::InitialContextPublication, EmbeddedError> {
        if notes.is_empty() || notes.iter().any(|note| note.text.is_empty()) {
            return Err(EmbeddedError::Binding(
                "sectioned startup requires nonempty notes".into(),
            ));
        }
        self.publish_initial_context(identity, operation_id, caller_seed, None, notes)
    }

    fn publish_initial_context(
        &self,
        identity: &HostIdentity,
        operation_id: &str,
        caller_seed: Option<&str>,
        authored_seed: Option<&str>,
        notes: &[InitialContextNote],
    ) -> std::result::Result<crate::embedding::InitialContextPublication, EmbeddedError> {
        let manifest = if notes.is_empty() {
            Item(serde_json::json!({
                "type": "initial_context_seed", "version": 1, "caller_seed": caller_seed, "authored_seed": authored_seed,
            }))
        } else {
            Item(serde_json::json!({
                "type": "initial_context_seed", "version": 2, "caller_seed": caller_seed, "authored_notes": notes,
            }))
        };
        let message =
            |text: &str| Item(serde_json::json!({"type":"message","role":"user","content":text}));
        let mut items = Vec::new();
        if let Some(text) = caller_seed {
            items.push((message(text), false, None));
        }
        if let Some(text) = authored_seed.filter(|text| !text.is_empty()) {
            items.push((message(text), true, None));
        }
        let mut budget = super::context::retention::Budget::default();
        for note in notes {
            if let Some(key) = &note.pin {
                budget.add(key, note.text.len())?;
            }
            items.push((message(&note.text), true, note.pin.as_deref()));
        }
        let (request, occurrences) =
            self.seed_embedded_context_items(identity, operation_id, &manifest, &items)?;
        initial_context_receipt(
            identity,
            operation_id,
            request,
            caller_seed.map(str::to_owned),
            authored_seed.map(str::to_owned),
            notes.to_vec(),
            occurrences,
        )
    }

    pub(crate) fn initial_context_publication(
        &self,
        receiver: &HostIdentity,
        issuer: &HostIdentity,
        operation_id: &str,
    ) -> std::result::Result<Option<crate::embedding::InitialContextPublication>, EmbeddedError>
    {
        let mut connection = self.lock()?;
        connection.read_transaction(|tx| {
            if receiver.run != issuer.run || receiver.actor != issuer.actor || !matches_binding(tx, receiver)? {
                return Err(EmbeddedError::Binding("initial context receipt belongs to another conversation".into()));
            }
            let retained: Option<(String, String)> = tx.query_row(
                "SELECT s.request_id,i.json FROM embedded_context_seeds s JOIN items i ON i.hash=s.item_hash WHERE s.run_id=?1 AND s.agent_path=?2 AND s.incarnation=?3 AND s.operation_id=?4",
                params![issuer.run, issuer.actor.0, issuer.incarnation, operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?;
            let Some((request, manifest)) = retained else { return Ok(None); };
            let manifest: InitialContextSeedManifest = serde_json::from_str(&manifest).map_err(StoreError::from)?;
            if !matches!((manifest.version, manifest.authored_notes.is_empty()), (1, true) | (2, false))
                || manifest.version == 2 && manifest.authored_seed.is_some() {
                return Err(EmbeddedError::Binding("unsupported initial context publication format".into()));
            }
            let request = RequestId(request);
            let references = super::context::request_occurrences(tx, &request)?;
            initial_context_receipt(issuer, operation_id, request, manifest.caller_seed, manifest.authored_seed, manifest.authored_notes, references).map(Some)
        })
    }

    pub(crate) fn embedded_input_state(
        &self,
        identity: &HostIdentity,
        operation_id: &str,
    ) -> std::result::Result<EmbeddedInputState, EmbeddedError> {
        let connection = self.lock()?;
        let observation: Option<(i64, Option<i64>, Option<String>)> = connection
            .query_row(
                "SELECT ei.envelope_id,e.id,e.delivered_request FROM embedded_inputs ei \
             LEFT JOIN envelopes e ON e.id=ei.envelope_id AND e.recipient=ei.agent_path \
             WHERE ei.run_id=?1 AND ei.agent_path=?2 AND ei.incarnation=?3 AND ei.operation_id=?4",
                params![
                    identity.run,
                    identity.actor.0,
                    identity.incarnation,
                    operation_id
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (operation_envelope, envelope, delivered_request) = match observation {
            Some((operation, envelope, request)) => (Some(operation), envelope, request),
            None if matches_binding(&connection, identity)? => {
                return Ok(EmbeddedInputState::Missing);
            }
            None => {
                return Err(EmbeddedError::Binding(
                    "input target has no retained operation or current binding".into(),
                ));
            }
        };
        match (operation_envelope, envelope) {
            (None, None) => Ok(EmbeddedInputState::Missing),
            (Some(_), None) => Err(EmbeddedError::Binding(
                "input operation is not owned by this host".into(),
            )),
            (Some(_), Some(_)) => Ok(match delivered_request {
                None => EmbeddedInputState::Admitted,
                Some(request) => EmbeddedInputState::Included(crate::model::RequestId(request)),
            }),
            (None, Some(_)) => Err(EmbeddedError::Binding(
                "input envelope has no matching host operation".into(),
            )),
        }
    }

    /// Transfer the existing exact binding and its inferred model/generation.
    /// Historical inputs, command receipts and context seals keep their original
    /// identities; this does not enqueue work.
    /// FULL commit precedes success. Exact retries validate authority again and
    /// preserve history. RecoveryRequired fences the embedding's run store until
    /// authenticated reopen; readback alone never authorizes attachment.
    pub fn transfer_embedded_binding(
        &self,
        predecessor: &HostIdentity,
        successor: &HostIdentity,
        authority: &dyn BindingSuccessorAuthority,
    ) -> std::result::Result<BindingSuccessorCommit, EmbeddedError> {
        if predecessor.run.is_empty()
            || predecessor.incarnation.is_empty()
            || successor.incarnation.is_empty()
            || predecessor.run != successor.run
            || predecessor.actor != successor.actor
            || predecessor.incarnation == successor.incarnation
        {
            return Err(EmbeddedError::Binding(
                "invalid exact successor binding transition".into(),
            ));
        }
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
            if !authority
                .validate_successor(predecessor, successor)
                .map_err(EmbeddedError::Host)?
            {
                return Err(EmbeddedError::Binding(
                    "successor binding lacks retained run and journal authority".into(),
                ));
            }
            let outcome = if matches_binding(tx, successor)? {
                BindingSuccessorCommit::AlreadyInstalled
            } else if matches_binding(tx, predecessor)? {
                super::context::transfer_embedded_state(tx, predecessor, successor)?;
                let changed = tx.execute("UPDATE embedded_bindings SET incarnation=?1 WHERE agent_path=?2 AND run_id=?3 AND incarnation=?4",
                params![successor.incarnation, predecessor.actor.0, predecessor.run, predecessor.incarnation])?;
                if changed != 1 {
                    return Err(EmbeddedError::Binding(
                        "successor binding compare-and-swap lost its exact predecessor".into(),
                    ));
                }
                BindingSuccessorCommit::Installed
            } else {
                return Err(EmbeddedError::Binding(
                    "successor binding conflicts with its exact predecessor".into(),
                ));
            };
            Ok(outcome)
        })
    }

    /// Readback is evidence, not admission or authority to create a host.
    pub fn embedded_binding_matches(
        &self,
        identity: &HostIdentity,
    ) -> std::result::Result<bool, EmbeddedError> {
        matches_binding(&*self.lock()?, identity).map_err(Into::into)
    }

    /// Observe the logical agent head only under its exact current host binding.
    /// One statement reads the binding and head from the same SQLite snapshot,
    /// including when another Store connection commits a successor concurrently.
    pub fn embedded_agent_head(&self, identity: &HostIdentity) -> Result<Option<RequestId>> {
        let head = self
            .lock()?
            .query_row(
                "SELECT a.head_request FROM embedded_bindings b \
             JOIN agents a ON a.path=b.agent_path \
             WHERE b.agent_path=?1 AND b.run_id=?2 AND b.incarnation=?3",
                params![identity.actor.0, identity.run, identity.incarnation],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .ok_or(StoreError::InvalidEmbeddedBinding)?;
        Ok(head.map(RequestId))
    }

    pub(crate) fn bind_embedded_actor(
        &self,
        identity: &HostIdentity,
        parent: Option<&AgentPath>,
    ) -> std::result::Result<(), EmbeddedError> {
        self.bind_embedded_actor_authorized(identity, parent, None)
    }

    /// Bind retained startup intent without attaching a Conversation or admitting
    /// live actor work. Exact retries validate authority again and preserve history.
    /// Binding writes use the Store's fixed FULL durability. A visible binding
    /// after a failed COMMIT is insufficient attachment evidence. RecoveryRequired
    /// requires the embedding to fence its run store and reopen before admission.
    pub fn bind_initial_embedded_binding(
        &self,
        identity: &HostIdentity,
        parent: Option<&AgentPath>,
        authority: &dyn BindingInitialAuthority,
    ) -> std::result::Result<(), EmbeddedError> {
        self.bind_embedded_actor_authorized(identity, parent, Some(authority))
    }

    fn bind_embedded_actor_authorized(
        &self,
        identity: &HostIdentity,
        parent: Option<&AgentPath>,
        authority: Option<&dyn BindingInitialAuthority>,
    ) -> std::result::Result<(), EmbeddedError> {
        if identity.run.is_empty() || identity.incarnation.is_empty() {
            return Err(EmbeddedError::Binding("empty run or incarnation".into()));
        }
        Self::validate_agent_path(&identity.actor.0, parent.map(|p| p.0.as_str()))?;
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
            if let Some(authority) = authority {
                if !authority
                    .validate_initial_binding(identity)
                    .map_err(EmbeddedError::Host)?
                {
                    return Err(EmbeddedError::Binding(
                        "initial binding lacks retained run and startup authority".into(),
                    ));
                }
            }
            let bound: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM embedded_bindings WHERE agent_path=?1)",
                [&identity.actor.0],
                |r| r.get(0),
            )?;
            if bound {
                if !matches_binding(tx, identity)? {
                    return Err(EmbeddedError::Binding(
                        "actor path belongs to another run/incarnation".into(),
                    ));
                }
            } else {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT fork_source FROM agents WHERE path=?1",
                        [&identity.actor.0],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(source) = existing {
                    let source: serde_json::Value = serde_json::from_str(&source)?;
                    if source["kind"] != "checkpoint" {
                        return Err(EmbeddedError::Binding(
                            "existing standalone actor cannot become an embedded actor".into(),
                        ));
                    }
                } else {
                    tx.execute("INSERT INTO agents(path,parent_path,head_request,contract,fork_source,state,created_at) VALUES (?1,?2,NULL,'{}',?3,'active',?4)", params![identity.actor.0,parent.map(|p|p.0.as_str()),serde_json::to_string(&serde_json::json!({"kind":"embedded"}))?,utc_millis()])?;
                }
                tx.execute(
                "INSERT INTO embedded_bindings(agent_path,run_id,incarnation) VALUES (?1,?2,?3)",
                params![identity.actor.0, identity.run, identity.incarnation],
            )?;
            }
            Ok(())
        })
    }

    pub(crate) fn admit_embedded_input(
        &self,
        identity: &HostIdentity,
        operation_id: &str,
        sender: &str,
        item: &Item,
    ) -> std::result::Result<i64, EmbeddedError> {
        if operation_id.is_empty() {
            return Err(EmbeddedError::Binding("empty input operation ID".into()));
        }
        let mut connection = self.lock()?;
        connection.write_transaction(|tx| {
            let admission =
                Self::admit_embedded_input_tx(tx, identity, operation_id, sender, item)?;
            let envelope = admission.envelope();
            if matches!(admission, InputAdmission::New(_)) {
                super::inference::admit_input_continuation_tx(
                    tx,
                    identity,
                    envelope,
                    crate::embedding::ClientOperationId(uuid::Uuid::new_v4()),
                    &self.store_id,
                )?;
            }
            Ok(envelope)
        })
    }
    fn admit_embedded_input_tx(
        tx: &Transaction<'_>,
        identity: &HostIdentity,
        operation_id: &str,
        sender: &str,
        item: &Item,
    ) -> std::result::Result<InputAdmission, EmbeddedError> {
        if !matches_binding(tx, identity)? {
            return Err(EmbeddedError::Binding(
                "input target is not bound to this host".into(),
            ));
        }
        let hash = Self::put_item_tx(tx, item)?;
        let existing: Option<(i64,String,String)> = tx.query_row("SELECT ei.envelope_id,ei.item_hash,e.sender FROM embedded_inputs ei JOIN envelopes e ON e.id=ei.envelope_id WHERE ei.run_id=?1 AND ei.agent_path=?2 AND ei.incarnation=?3 AND ei.operation_id=?4", params![identity.run,identity.actor.0,identity.incarnation,operation_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if let Some((id, previous_hash, previous_sender)) = existing {
            if hash.0 != previous_hash || sender != previous_sender {
                return Err(EmbeddedError::ConflictingInput);
            }
            return Ok(InputAdmission::Retained(id));
        }
        tx.execute("INSERT INTO envelopes(sender,recipient,class,item_hash,delivered_request,created_at) VALUES (?1,?2,'user',?3,NULL,?4)", params![sender,identity.actor.0,hash.0,utc_millis()])?;
        let envelope = tx.last_insert_rowid();
        tx.execute("INSERT INTO embedded_inputs(run_id,agent_path,incarnation,operation_id,envelope_id,item_hash) VALUES (?1,?2,?3,?4,?5,?6)", params![identity.run,identity.actor.0,identity.incarnation,operation_id,envelope,hash.0])?;
        Ok(InputAdmission::New(envelope))
    }

    pub(crate) fn admit_embedded_command_input(
        &self,
        identity: &HostIdentity,
        operation: crate::embedding::ClientOperationId,
        text: &str,
    ) -> std::result::Result<CommandInputAdmission, EmbeddedError> {
        use crate::server::{CommandReceipt, CommandReceiptOutcome, HostCommand};
        let mut c = self.lock()?;
        c.write_transaction(|tx| {
            let expected = HostCommand::Input {
                target: identity.clone(),
                text: text.into(),
            };
            let row: Option<(String,String,Option<String>)> = tx.query_row(
            "SELECT command,state,outcome FROM embedded_commands WHERE run_id=?1 AND operation_id=?2",
            params![identity.run,operation.to_string()], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            let Some((command, state, outcome)) = row else {
                return Err(StoreError::InvalidCommandState.into());
            };
            if serde_json::from_str::<HostCommand>(&command)? != expected {
                return Err(StoreError::ConflictingCommand.into());
            }
            if state == "input_admitted" {
                return Ok(CommandInputAdmission::Retained(serde_json::from_str(
                    &outcome.ok_or(StoreError::InvalidCommandState)?,
                )?));
            }
            if state != "dispatching" {
                return Err(StoreError::InvalidCommandState.into());
            }
            let item = Item::user_text(text);
            let admission = Self::admit_embedded_input_tx(
                tx,
                identity,
                &operation.to_string(),
                "operator",
                &item,
            )?;
            let envelope = admission.envelope();
            let continuation = match admission {
                InputAdmission::New(_) => Some(super::inference::admit_input_continuation_tx(tx, identity, envelope, operation, &self.store_id)?),
                InputAdmission::Retained(_) => super::inference::read_input_continuation(tx, envelope)?,
            };
            let receipt = CommandReceipt {
                command_id: operation.to_string(),
                outcome: CommandReceiptOutcome::Admitted {
                    continuation,
                    target: Some(identity.clone()),
                    envelope_id: envelope.into(),
                    wake_error: None,
                },
            };
            tx.execute("UPDATE embedded_commands SET state='input_admitted',envelope_id=?3,outcome=?4 WHERE run_id=?1 AND operation_id=?2 AND state='dispatching'",
            params![identity.run,operation.to_string(),envelope,serde_json::to_string(&receipt)?])?;
            Ok(CommandInputAdmission::New(receipt))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct InitialAuthority(HostIdentity);
    impl BindingInitialAuthority for InitialAuthority {
        fn validate_initial_binding(
            &self,
            identity: &HostIdentity,
        ) -> std::result::Result<bool, String> {
            Ok(identity == &self.0)
        }
    }

    fn root_identity() -> HostIdentity {
        HostIdentity {
            run: "run".into(),
            actor: AgentPath("/root".into()),
            incarnation: "1".into(),
        }
    }

    #[test]
    fn schema_twelve_migration_retains_history_and_adds_empty_seed_receipts() {
        let mut connection = Connection::open_in_memory().unwrap();
        super::super::schema::initialize(&mut connection).unwrap();
        connection.execute_batch("DROP TABLE embedded_context_seeds; UPDATE schema_version SET version=12; INSERT INTO requests(id,branch) VALUES('kept','/root');").unwrap();
        super::super::schema::initialize(&mut connection).unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM embedded_context_seeds", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        let branch: String = connection
            .query_row("SELECT branch FROM requests WHERE id='kept'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(branch, "/root");
    }

    #[test]
    fn initial_binding_requires_exact_authority_and_retries_without_live_work() {
        let root =
            std::env::temp_dir().join(format!("harness-binding-initial-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let store = Store::open(&path).unwrap();
        let identity = root_identity();
        let foreign = HostIdentity {
            run: "foreign".into(),
            ..identity.clone()
        };
        assert!(
            store
                .bind_initial_embedded_binding(&identity, None, &InitialAuthority(foreign.clone()))
                .is_err()
        );
        assert!(!store.embedded_binding_matches(&identity).unwrap());
        store
            .bind_initial_embedded_binding(&identity, None, &InitialAuthority(identity.clone()))
            .unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        store
            .bind_initial_embedded_binding(&identity, None, &InitialAuthority(identity.clone()))
            .unwrap();
        for other in [
            foreign,
            HostIdentity {
                incarnation: "2".into(),
                ..identity.clone()
            },
        ] {
            assert!(
                store
                    .bind_initial_embedded_binding(&other, None, &InitialAuthority(other.clone()))
                    .is_err()
            );
        }
        assert!(
            store
                .bind_initial_embedded_binding(
                    &identity,
                    None,
                    &InitialAuthority(HostIdentity {
                        incarnation: "revoked".into(),
                        ..identity.clone()
                    })
                )
                .is_err()
        );
        assert!(store.embedded_binding_matches(&identity).unwrap());
        let c = store.lock().unwrap();
        for table in ["requests", "envelopes", "embedded_commands"] {
            let count: i64 = c
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "binding created live work in {table}");
        }
        drop(c);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
        let standalone = Store::memory().unwrap();
        standalone.lock().unwrap().execute("INSERT INTO agents(path,parent_path,contract,fork_source,state,created_at) VALUES('/root',NULL,'{}','{}','active',0)",[]).unwrap();
        assert!(
            standalone
                .bind_initial_embedded_binding(&identity, None, &InitialAuthority(identity.clone()))
                .is_err()
        );
        assert!(!standalone.embedded_binding_matches(&identity).unwrap());
    }

    #[test]
    fn exact_head_read_refuses_stale_binding_and_preserves_retained_history() {
        let store = Store::memory().unwrap();
        let identity = root_identity();
        store.bind_embedded_actor(&identity, None).unwrap();
        assert_eq!(store.embedded_agent_head(&identity).unwrap(), None);
        let head = RequestId("old-head".into());
        store
            .create_request(&head, None, &identity.actor.0)
            .unwrap();
        store
            .append_items(
                &head,
                &[Item(
                    serde_json::json!({"type":"message","role":"assistant","content":"old worker"}),
                )],
            )
            .unwrap();
        assert!(
            store
                .advance_agent_head(&identity.actor, None, Some(&head))
                .unwrap()
        );
        assert_eq!(
            store.embedded_agent_head(&identity).unwrap(),
            Some(head.clone())
        );
        let successor = HostIdentity {
            incarnation: "2".into(),
            ..identity.clone()
        };
        store
            .transfer_embedded_binding(&identity, &successor, &TransferAuthority(true))
            .unwrap();
        let new_head = RequestId("new-head".into());
        store
            .create_request(&new_head, Some(&head), &identity.actor.0)
            .unwrap();
        assert!(
            store
                .advance_agent_head(&identity.actor, Some(&head), Some(&new_head))
                .unwrap()
        );
        assert!(matches!(
            store.embedded_agent_head(&identity),
            Err(StoreError::InvalidEmbeddedBinding)
        ));
        assert_eq!(
            store.embedded_agent_head(&successor).unwrap(),
            Some(new_head)
        );
        assert_eq!(store.history_page(&head, 0, 100).unwrap().items.len(), 1);
        let foreign = HostIdentity {
            run: "foreign".into(),
            ..successor
        };
        assert!(matches!(
            store.embedded_agent_head(&foreign),
            Err(StoreError::InvalidEmbeddedBinding)
        ));
    }

    #[test]
    fn exact_head_read_is_atomic_across_separately_opened_store_connections() {
        let root = std::env::temp_dir().join(format!(
            "harness-head-cross-connection-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let reader = Store::open(&path).unwrap();
        let identity = root_identity();
        reader.bind_embedded_actor(&identity, None).unwrap();
        assert_eq!(reader.embedded_agent_head(&identity).unwrap(), None);
        let predecessor_head = RequestId("predecessor-head".into());
        let successor_head = RequestId("successor-head".into());
        for head in [&predecessor_head, &successor_head] {
            reader
                .create_request(head, None, &identity.actor.0)
                .unwrap();
        }
        assert!(
            reader
                .advance_agent_head(&identity.actor, None, Some(&predecessor_head))
                .unwrap()
        );
        let writer = Store::open(&path).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let writer_barrier = barrier.clone();
        let writing = std::thread::spawn(move || {
            writer_barrier.wait();
            for index in 0..4000 {
                // Each commit exposes one internally consistent binding/head snapshot.
                let (incarnation, head) = if index % 2 == 0 {
                    ("1", "predecessor-head")
                } else {
                    ("2", "successor-head")
                };
                let mut connection = writer.lock().unwrap();
                let transaction = connection.transaction().unwrap();
                transaction
                    .execute(
                        "UPDATE embedded_bindings SET incarnation=?1 WHERE agent_path='/root'",
                        [incarnation],
                    )
                    .unwrap();
                transaction
                    .execute(
                        "UPDATE agents SET head_request=?1 WHERE path='/root'",
                        [head],
                    )
                    .unwrap();
                transaction.commit().unwrap();
                std::thread::yield_now();
            }
        });
        barrier.wait();
        let mut incoherent = None;
        for _ in 0..4000 {
            match reader.embedded_agent_head(&identity) {
                Ok(Some(head)) if head == predecessor_head => {}
                Err(StoreError::InvalidEmbeddedBinding) => {}
                other => incoherent = Some(format!("{other:?}")),
            }
            std::thread::yield_now();
        }
        writing.join().unwrap();
        assert!(matches!(
            reader.embedded_agent_head(&identity),
            Err(StoreError::InvalidEmbeddedBinding)
        ));
        drop(reader);
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            incoherent.is_none(),
            "exact predecessor read observed another snapshot: {incoherent:?}"
        );
    }

    fn connection_modes(connection: &Connection) -> (String, i64, bool) {
        (
            connection
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap(),
            connection
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap(),
            connection
                .pragma_query_value(None, "foreign_keys", |row| row.get(0))
                .unwrap(),
        )
    }

    #[test]
    fn binding_full_mode_and_transaction_closure_control_admission() {
        for failure in 0..4 {
            let store = Store::memory().unwrap();
            let mut connection = store.lock().unwrap();
            connection.execute_batch("CREATE TABLE durability_parent(id INTEGER PRIMARY KEY); CREATE TABLE durability_child(parent INTEGER REFERENCES durability_parent(id) DEFERRABLE INITIALLY DEFERRED);").unwrap();
            let result = connection.write_transaction(|tx| {
                assert_eq!(connection_modes(tx), ("memory".into(), 2, true));
                tx.execute("INSERT INTO durability_parent VALUES(1)", [])?;
                match failure {
                    0 => Ok(()),
                    1 => Err(EmbeddedError::Binding("authority refused".into())),
                    2 => {
                        tx.execute("INSERT INTO missing_binding_table VALUES(1)", [])?;
                        Ok(())
                    }
                    _ => {
                        tx.execute("INSERT INTO durability_child VALUES(2)", [])?;
                        Ok(())
                    }
                }
            });
            assert_eq!(result.is_ok(), failure == 0);
            if failure == 3 {
                assert!(
                    matches!(result, Err(EmbeddedError::RecoveryRequired(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation))
                );
                assert!(matches!(
                    store.ensure_ready(),
                    Err(StoreError::AdmissionFenced)
                ));
                drop(connection);
                assert!(matches!(store.lock(), Err(StoreError::AdmissionFenced)));
                continue;
            }
            assert_eq!(connection_modes(&connection), ("memory".into(), 2, true));
            let parents: i64 = connection
                .query_row("SELECT COUNT(*) FROM durability_parent", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(parents, i64::from(failure == 0));
            connection
                .execute("DELETE FROM durability_parent", [])
                .unwrap();
        }
    }

    #[test]
    fn busy_checkpoint_does_not_revoke_committed_binding_or_authorize_retry() {
        let root =
            std::env::temp_dir().join(format!("harness-binding-busy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let store = Store::open(&path).unwrap();
        store
            .lock()
            .unwrap()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let old = root_identity();
        let new = HostIdentity {
            incarnation: "2".into(),
            ..old.clone()
        };
        store
            .bind_initial_embedded_binding(&old, None, &InitialAuthority(old.clone()))
            .unwrap();
        let old_origin = super::super::context::identity_for_branch(
            &store.lock().unwrap(),
            &store.store_id,
            &old.actor.0,
        )
        .unwrap();
        store
            .initialize_context_model(&old_origin, "model-b")
            .unwrap();
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM embedded_bindings;")
            .unwrap();
        assert_eq!(
            store
                .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
                .unwrap(),
            BindingSuccessorCommit::Installed
        );
        let checkpoint: (i64, i64, i64) = store
            .lock()
            .unwrap()
            .query_row("PRAGMA wal_checkpoint(FULL)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(checkpoint.0, 1);
        assert!(checkpoint.1 > checkpoint.2);
        assert!(store.embedded_binding_matches(&new).unwrap());
        let new_origin = super::super::context::identity_for_branch(
            &store.lock().unwrap(),
            &store.store_id,
            &new.actor.0,
        )
        .unwrap();
        assert_eq!(
            store.context_model(&new_origin).unwrap().as_deref(),
            Some("model-b")
        );
        assert!(
            store
                .transfer_embedded_binding(&old, &new, &TransferAuthority(false))
                .is_err()
        );
        assert_eq!(
            store
                .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
                .unwrap(),
            BindingSuccessorCommit::AlreadyInstalled
        );
        assert_eq!(
            connection_modes(&store.lock().unwrap()),
            ("wal".into(), 2, true)
        );
        drop(reader);
        drop(store);
        let store = Store::open(&path).unwrap();
        assert!(store.embedded_binding_matches(&new).unwrap());
        assert_eq!(
            store.context_model(&new_origin).unwrap().as_deref(),
            Some("model-b")
        );
        assert!(store.context_model(&old_origin).is_err());
        assert_eq!(
            connection_modes(&store.lock().unwrap()),
            ("wal".into(), 2, true)
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_normal_wal_requires_admission_barrier_before_exact_retry() {
        let root =
            std::env::temp_dir().join(format!("harness-legacy-admission-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let store = Store::open(&path).unwrap();
        let old = root_identity();
        let new = HostIdentity {
            incarnation: "2".into(),
            ..old.clone()
        };
        store
            .bind_initial_embedded_binding(&old, None, &InitialAuthority(old.clone()))
            .unwrap();
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM embedded_bindings;")
            .unwrap();
        let legacy = Connection::open(&path).unwrap();
        legacy.execute_batch("PRAGMA synchronous=NORMAL; UPDATE schema_version SET version=15; UPDATE embedded_bindings SET incarnation='2' WHERE agent_path='/root';").unwrap();
        let connection = Connection::open(&path).unwrap();
        connection.busy_timeout(std::time::Duration::ZERO).unwrap();
        let refused_at = std::time::Instant::now();
        assert!(
            matches!(Store::from_connection(connection), Err(StoreError::DurabilityAdmissionBusy { wal_frames, checkpointed_frames }) if wal_frames > checkpointed_frames)
        );
        let refusal_micros = refused_at.elapsed().as_micros();
        assert!(
            store.embedded_binding_matches(&new).unwrap(),
            "visibility must not bypass failed admission"
        );
        drop(reader);
        let upgrade_at = std::time::Instant::now();
        let admitted = Store::open(&path).unwrap();
        let upgrade_micros = upgrade_at.elapsed().as_micros();
        assert_eq!(
            connection_modes(&admitted.lock().unwrap()),
            ("wal".into(), 2, true)
        );
        assert!(
            admitted
                .transfer_embedded_binding(&old, &new, &TransferAuthority(false))
                .is_err()
        );
        assert_eq!(
            admitted
                .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
                .unwrap(),
            BindingSuccessorCommit::AlreadyInstalled
        );
        drop(admitted);
        let reopen_at = std::time::Instant::now();
        let reopened = Store::open(&path).unwrap();
        let reopen_micros = reopen_at.elapsed().as_micros();
        assert!(reopened.embedded_binding_matches(&new).unwrap());
        println!(
            "legacy-admission refused_us={refusal_micros} upgrade_us={upgrade_micros} full_reopen_us={reopen_micros}"
        );
        drop(reopened);
        drop(legacy);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn binding_histories_preserve_once_only_seed_input_and_exact_successors() {
        let root =
            std::env::temp_dir().join(format!("harness-binding-history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let mut store = Store::open(&path).unwrap();
        let mut current = root_identity();
        store
            .bind_initial_embedded_binding(&current, None, &InitialAuthority(current.clone()))
            .unwrap();
        let seed = Item(serde_json::json!({"type":"message","role":"user","content":"seed"}));
        let head = store
            .seed_embedded_context(&current, "seed", &seed)
            .unwrap();
        assert_eq!(
            store
                .seed_embedded_context(&current, "seed", &seed)
                .unwrap(),
            head
        );
        let item = Item(serde_json::json!({"type":"message","role":"user","content":"input"}));
        let mut envelopes = Vec::new();
        for step in 0..24 {
            let operation = format!("input-{step}");
            let envelope = store
                .admit_embedded_input(&current, &operation, "operator", &item)
                .unwrap();
            assert_eq!(
                store
                    .admit_embedded_input(&current, &operation, "operator", &item)
                    .unwrap(),
                envelope
            );
            envelopes.push((current.clone(), operation, envelope));
            let successor = HostIdentity {
                incarnation: (step + 2).to_string(),
                ..current.clone()
            };
            assert!(
                store
                    .transfer_embedded_binding(&current, &successor, &TransferAuthority(false))
                    .is_err()
            );
            store.lock().unwrap().execute_batch("CREATE TEMP TRIGGER reject_binding BEFORE UPDATE ON embedded_bindings BEGIN SELECT RAISE(ABORT,'refuse'); END;").unwrap();
            assert!(
                store
                    .transfer_embedded_binding(&current, &successor, &TransferAuthority(true))
                    .is_err()
            );
            assert!(store.embedded_binding_matches(&current).unwrap());
            store
                .lock()
                .unwrap()
                .execute_batch("DROP TRIGGER reject_binding")
                .unwrap();
            assert_eq!(
                store
                    .transfer_embedded_binding(&current, &successor, &TransferAuthority(true))
                    .unwrap(),
                BindingSuccessorCommit::Installed
            );
            assert_eq!(
                store
                    .transfer_embedded_binding(&current, &successor, &TransferAuthority(true))
                    .unwrap(),
                BindingSuccessorCommit::AlreadyInstalled
            );
            assert!(
                store
                    .transfer_embedded_binding(
                        &current,
                        &HostIdentity {
                            incarnation: "foreign".into(),
                            ..successor.clone()
                        },
                        &TransferAuthority(true)
                    )
                    .is_err()
            );
            drop(store);
            store = Store::open(&path).unwrap();
            current = successor;
            assert_eq!(
                store.embedded_agent_head(&current).unwrap(),
                Some(head.clone())
            );
            assert_eq!(store.history_page(&head, 0, 100).unwrap().items.len(), 1);
            for (origin, operation, _) in &envelopes {
                assert!(matches!(
                    store.embedded_input_state(origin, operation).unwrap(),
                    EmbeddedInputState::Admitted
                ));
            }
            let connection = store.lock().unwrap();
            assert_eq!(connection_modes(&connection), ("wal".into(), 2, true));
            let count: i64 = connection
                .query_row("SELECT COUNT(*) FROM envelopes", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, (step + 1) as i64);
            let seeds: i64 = connection
                .query_row("SELECT COUNT(*) FROM embedded_context_seeds", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(seeds, 1);
        }
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn committed_binding_does_not_depend_on_outcome_readback() {
        let store = Store::memory().unwrap();
        let identity = root_identity();
        store
            .bind_initial_embedded_binding(&identity, None, &InitialAuthority(identity.clone()))
            .unwrap();
        // Force a subsequent observation failure without changing the returned
        // commit disposition or allowing a foreign authorized transition.
        store
            .lock()
            .unwrap()
            .execute_batch("ALTER TABLE embedded_bindings RENAME TO inaccessible_bindings")
            .unwrap();
        assert!(store.embedded_binding_matches(&identity).is_err());
        store
            .lock()
            .unwrap()
            .execute_batch("ALTER TABLE inaccessible_bindings RENAME TO embedded_bindings")
            .unwrap();
        assert!(store.embedded_binding_matches(&identity).unwrap());
        assert!(
            store
                .bind_initial_embedded_binding(
                    &identity,
                    None,
                    &InitialAuthority(HostIdentity {
                        run: "foreign".into(),
                        ..identity.clone()
                    })
                )
                .is_err()
        );
        store
            .bind_initial_embedded_binding(&identity, None, &InitialAuthority(identity.clone()))
            .unwrap();
    }

    #[tokio::test]
    async fn admission_commit_failure_requires_reopen_before_authorized_retry() {
        let root =
            std::env::temp_dir().join(format!("harness-admission-fault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let store = Arc::new(Store::open(&path).unwrap());
        let sibling = store.clone();
        let mut waiting = Box::pin(store.wait_recovery_required());
        assert!(
            std::future::poll_fn(|context| {
                std::task::Poll::Ready(
                    std::future::Future::poll(waiting.as_mut(), context).is_pending(),
                )
            })
            .await
        );
        store.lock().unwrap().execute_batch("CREATE TABLE commit_fault_parent(id INTEGER PRIMARY KEY); CREATE TABLE commit_fault_child(id INTEGER REFERENCES commit_fault_parent(id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER binding_commit_fault AFTER INSERT ON embedded_bindings BEGIN INSERT INTO commit_fault_child VALUES(1); END;").unwrap();
        let identity = root_identity();
        assert!(matches!(
            store.bind_initial_embedded_binding(&identity, None, &InitialAuthority(identity.clone())),
            Err(EmbeddedError::RecoveryRequired(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
        ));
        assert!(matches!(waiting.await, StoreError::AdmissionFenced));
        assert!(matches!(
            store.wait_recovery_required().await,
            StoreError::AdmissionFenced
        ));
        assert!(matches!(
            sibling.ensure_ready(),
            Err(StoreError::AdmissionFenced)
        ));
        assert!(matches!(
            sibling.embedded_agent_head(&identity),
            Err(StoreError::AdmissionFenced)
        ));
        assert!(matches!(
            sibling.bind_initial_embedded_binding(
                &identity,
                None,
                &InitialAuthority(identity.clone())
            ),
            Err(EmbeddedError::Store(StoreError::AdmissionFenced))
        ));
        assert!(matches!(
            sibling.create_request(&RequestId("forbidden".into()), None, "/root"),
            Err(StoreError::AdmissionFenced)
        ));
        drop(store);
        let recovered = Store::open(&path).unwrap();
        assert!(!recovered.embedded_binding_matches(&identity).unwrap());
        recovered
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER binding_commit_fault")
            .unwrap();
        recovered
            .bind_initial_embedded_binding(&identity, None, &InitialAuthority(identity.clone()))
            .unwrap();
        recovered
            .bind_initial_embedded_binding(&identity, None, &InitialAuthority(identity.clone()))
            .unwrap();
        assert!(recovered.embedded_binding_matches(&identity).unwrap());
        let agents: i64 = recovered
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM agents", [], |row| row.get(0))
            .unwrap();
        assert_eq!(agents, 1);
        drop(sibling);
        drop(recovered);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn event_and_claim_writers_fence_actual_commit_failures() {
        for claim in [false, true] {
            let root = std::env::temp_dir().join(format!(
                "harness-small-writer-fault-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir(&root).unwrap();
            let path = root.join("store.sqlite");
            let store = Arc::new(Store::open(&path).unwrap());
            let sibling = store.clone();
            let request = RequestId("issuer".into());
            let call = crate::model::CallId("call".into());
            store.write_request(&request, None, "/root", &[Item(serde_json::json!({"type":"function_call", "call_id":"call", "name":"read", "arguments":"{}"}))], Usage::default()).unwrap();
            let original_events = store.events(Some(&request)).unwrap();
            let table = if claim { "claims" } else { "events" };
            store.lock().unwrap().execute_batch(&format!("CREATE TABLE commit_fault_parent(id INTEGER PRIMARY KEY); CREATE TABLE commit_fault_child(id INTEGER REFERENCES commit_fault_parent(id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER small_writer_commit_fault AFTER INSERT ON {table} BEGIN INSERT INTO commit_fault_child VALUES(1); END;")).unwrap();
            let result = if claim {
                store.claim(&call, &request).map(|_| ())
            } else {
                store
                    .record_event(Some(&request), "diagnostic", &serde_json::json!({}))
                    .map(|_| ())
            };
            assert!(
                matches!(result, Err(StoreError::RecoveryRequired(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation))
            );
            assert!(matches!(
                sibling.events(Some(&request)),
                Err(StoreError::AdmissionFenced)
            ));
            let recovered = Store::open(&path).unwrap();
            assert!(recovered.claims(&call).unwrap().is_empty());
            assert_eq!(recovered.events(Some(&request)).unwrap(), original_events);
            recovered
                .lock()
                .unwrap()
                .execute_batch("DROP TRIGGER small_writer_commit_fault")
                .unwrap();
            if claim {
                recovered.claim(&call, &request).unwrap();
                assert!(matches!(
                    recovered.claim(&call, &request),
                    Err(StoreError::DuplicateClaim)
                ));
                recovered.ensure_ready().unwrap();
                assert_eq!(recovered.claims(&call).unwrap().len(), 1);
            } else {
                recovered
                    .record_event(Some(&request), "diagnostic", &serde_json::json!({}))
                    .unwrap();
                let events = recovered.events(Some(&request)).unwrap();
                assert_eq!(&events[..original_events.len()], original_events);
                assert_eq!(events.len(), original_events.len() + 1);
                assert_eq!(events.last().unwrap().kind, "diagnostic");
            }
            drop(recovered);
            drop(sibling);
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn ordinary_commit_failure_and_unresolved_guard_release_fence_store() {
        let store = Arc::new(Store::memory().unwrap());
        let sibling = store.clone();
        store.lock().unwrap().execute_batch("CREATE TABLE commit_fault_parent(id INTEGER PRIMARY KEY); CREATE TABLE commit_fault_child(id INTEGER REFERENCES commit_fault_parent(id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER item_commit_fault AFTER INSERT ON items BEGIN INSERT INTO commit_fault_child VALUES(1); END;").unwrap();
        assert!(matches!(
            store.put_item(&Item(serde_json::json!({"type":"message", "role":"user", "content":"fault"}))),
            Err(StoreError::RecoveryRequired(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
        ));
        assert!(matches!(
            sibling.create_request(&RequestId("closed".into()), None, "/root"),
            Err(StoreError::AdmissionFenced)
        ));

        let store = Arc::new(Store::memory().unwrap());
        let sibling = store.clone();
        {
            let connection = store.lock().unwrap();
            connection
                .execute_batch(
                    "BEGIN IMMEDIATE; INSERT INTO session_state VALUES('unresolved','true',0);",
                )
                .unwrap();
            assert!(!connection.is_autocommit());
            // Releasing an unresolved legacy transaction cannot make it available.
        }
        assert!(matches!(
            sibling.session_state("unresolved"),
            Err(StoreError::AdmissionFenced)
        ));
    }

    #[test]
    fn failed_rollback_requires_recovery_instead_of_ordinary_refusal() {
        unsafe extern "C" fn deny_rollback(
            _: *mut std::ffi::c_void,
            action: std::ffi::c_int,
            operation: *const std::ffi::c_char,
            _: *const std::ffi::c_char,
            _: *const std::ffi::c_char,
            _: *const std::ffi::c_char,
        ) -> std::ffi::c_int {
            if action == rusqlite::ffi::SQLITE_TRANSACTION && !operation.is_null() {
                // SQLite owns this NUL-terminated authorizer argument for the call.
                if unsafe { std::ffi::CStr::from_ptr(operation) }.to_bytes() == b"ROLLBACK" {
                    return rusqlite::ffi::SQLITE_DENY;
                }
            }
            rusqlite::ffi::SQLITE_OK
        }
        let root =
            std::env::temp_dir().join(format!("harness-admission-fault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let store = Store::open(&path).unwrap();
        {
            let mut connection = store.lock().unwrap();
            connection
                .execute_batch("CREATE TABLE rollback_fault(id INTEGER PRIMARY KEY)")
                .unwrap();
            // No callback state or borrowed data; the locked connection outlives
            // the registration and SQLite invokes the static callback synchronously.
            assert_eq!(
                unsafe {
                    rusqlite::ffi::sqlite3_set_authorizer(
                        connection.handle(),
                        Some(deny_rollback),
                        std::ptr::null_mut(),
                    )
                },
                rusqlite::ffi::SQLITE_OK
            );
            let result: std::result::Result<(), EmbeddedError> =
                connection.write_transaction(|tx| {
                    tx.execute("INSERT INTO rollback_fault VALUES(1)", [])?;
                    Err(EmbeddedError::Binding("authority refused".into()))
                });
            assert!(
                matches!(result, Err(EmbeddedError::RecoveryRequired(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::AuthorizationForStatementDenied))
            );
            assert!(matches!(
                store.ensure_ready(),
                Err(StoreError::AdmissionFenced)
            ));
        }
        drop(store);
        let recovered = Store::open(&path).unwrap();
        let rows: i64 = recovered
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM rollback_fault", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);
        drop(recovered);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn buck_linked_sqlite_matches_fixed_wal_bundle() {
        assert_eq!(rusqlite::version(), "3.53.2");
        assert_eq!(rusqlite::version_number(), 3_053_002);
        let connection = Connection::open_in_memory().unwrap();
        let (version, source): (String, String) = connection
            .query_row("SELECT sqlite_version(),sqlite_source_id()", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(version, "3.53.2");
        assert_eq!(
            source,
            "2026-06-03 19:12:13 d6e03d8c777cfa2d35e3b60d8ec3e0187f3e9f99d8e2ee9cac695fd6fcdf1a24"
        );
        println!("linked-sqlite version={version} source_id={source}");
    }

    #[test]
    fn full_contract_reopen_is_not_blocked_by_old_readers_or_concurrent_opens() {
        let root =
            std::env::temp_dir().join(format!("harness-full-reopen-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let store = Store::open(&path).unwrap();
        let old = root_identity();
        let new = HostIdentity {
            incarnation: "2".into(),
            ..old.clone()
        };
        store
            .bind_initial_embedded_binding(&old, None, &InitialAuthority(old.clone()))
            .unwrap();
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM embedded_bindings;")
            .unwrap();
        store
            .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
            .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let path = path.clone();
            let barrier = barrier.clone();
            let new = new.clone();
            threads.push(std::thread::spawn(move || {
                let connection = Connection::open(path).unwrap();
                connection.busy_timeout(std::time::Duration::ZERO).unwrap();
                barrier.wait();
                let admitted = Store::from_connection(connection).unwrap();
                assert!(admitted.embedded_binding_matches(&new).unwrap());
                assert_eq!(
                    connection_modes(&admitted.lock().unwrap()),
                    ("wal".into(), 2, true)
                );
            }));
        }
        barrier.wait();
        for thread in threads {
            thread.join().unwrap();
        }
        drop(reader);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn future_schema_refusal_precedes_journal_mode_changes() {
        let root =
            std::env::temp_dir().join(format!("harness-future-schema-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TABLE schema_version(version INTEGER); INSERT INTO schema_version VALUES(999); CREATE TABLE retained_fact(value TEXT); INSERT INTO retained_fact VALUES('unchanged');").unwrap();
        assert!(Store::open(&path).is_err());
        let mode: String = connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        let value: String = connection
            .query_row("SELECT value FROM retained_fact", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "unchanged");
        drop(connection);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ordinary_write_full_cost_same_fixture_as_legacy_normal() {
        let root =
            std::env::temp_dir().join(format!("harness-write-cost-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let item =
            Item(serde_json::json!({"type":"message","role":"user","content":"x".repeat(2048)}));
        for pair in 0..6 {
            for mode in if pair % 2 == 0 { [1, 2] } else { [2, 1] } {
                let path = root.join(format!("{pair}-{mode}.sqlite"));
                let admission = std::time::Instant::now();
                let store = Store::open(path).unwrap();
                let admission_micros = admission.elapsed().as_micros();
                // NORMAL is the previous production writer configuration. The
                // fixture, transaction owner, payload and counts are identical.
                store
                    .lock()
                    .unwrap()
                    .pragma_update(None, "synchronous", mode)
                    .unwrap();
                let started = std::time::Instant::now();
                for index in 0..400 {
                    store
                        .write_request(
                            &RequestId(index.to_string()),
                            None,
                            "/root",
                            std::slice::from_ref(&item),
                            Usage::default(),
                        )
                        .unwrap();
                }
                let wall_micros = started.elapsed().as_micros();
                let connection = store.lock().unwrap();
                let requests: i64 = connection
                    .query_row("SELECT COUNT(*) FROM requests", [], |row| row.get(0))
                    .unwrap();
                let items: i64 = connection
                    .query_row("SELECT COUNT(*) FROM request_items", [], |row| row.get(0))
                    .unwrap();
                assert_eq!((requests, items), (400, 400));
                println!(
                    "ordinary-write pair={pair} synchronous={mode} requests={requests} items={items} payload_bytes=2048 admission_us={admission_micros} write_us={wall_micros}"
                );
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    struct TransferAuthority(bool);
    impl BindingSuccessorAuthority for TransferAuthority {
        fn validate_successor(
            &self,
            _: &HostIdentity,
            _: &HostIdentity,
        ) -> std::result::Result<bool, String> {
            Ok(self.0)
        }
    }

    #[test]
    fn initial_context_receipt_survives_authorized_successor_without_republication() {
        let store = Store::memory().unwrap();
        let old = HostIdentity {
            run: "run".into(),
            actor: AgentPath("/root".into()),
            incarnation: "old".into(),
        };
        store.bind_embedded_actor(&old, None).unwrap();
        let original = store
            .seed_initial_context(&old, "startup", Some("caller"), Some("memory"))
            .unwrap();
        let new = HostIdentity {
            incarnation: "new".into(),
            ..old.clone()
        };
        store
            .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
            .unwrap();
        assert_eq!(
            store
                .initial_context_publication(&new, &old, "startup")
                .unwrap(),
            Some(original.clone())
        );
        assert_eq!(
            store.embedded_agent_head(&new).unwrap(),
            Some(original.request.clone())
        );
        assert!(matches!(
            store.seed_initial_context(&new, "startup", Some("caller"), Some("memory")),
            Err(EmbeddedError::SeedRequiresFreshConversation)
        ));
        assert!(matches!(
            store.initial_context_publication(&old, &old, "startup"),
            Err(EmbeddedError::Binding(_))
        ));
        assert_eq!(
            store
                .initial_context_publication(&new, &old, "startup")
                .unwrap(),
            Some(original)
        );
    }

    #[test]
    fn successor_context_transfer_rolls_back_with_binding_failure() {
        let store = Store::memory().unwrap();
        let old = root_identity();
        let new = HostIdentity {
            incarnation: "2".into(),
            ..old.clone()
        };
        let old_origin = crate::model::ConversationIdentity::Embedded {
            run: old.run.clone(),
            actor: old.actor.clone(),
            incarnation: old.incarnation.clone(),
        };
        let new_origin = crate::model::ConversationIdentity::Embedded {
            run: new.run.clone(),
            actor: new.actor.clone(),
            incarnation: new.incarnation.clone(),
        };
        store.bind_embedded_actor(&old, None).unwrap();
        store
            .initialize_context_model(&old_origin, "model-b")
            .unwrap();
        assert!(
            store
                .transfer_embedded_binding(&old, &new, &TransferAuthority(false))
                .is_err()
        );
        store.lock().unwrap().execute_batch("CREATE TRIGGER reject_successor BEFORE UPDATE ON embedded_bindings BEGIN SELECT RAISE(ABORT,'refuse'); END;").unwrap();
        assert!(
            store
                .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
                .is_err()
        );
        assert!(store.embedded_binding_matches(&old).unwrap());
        assert_eq!(
            store.context_model(&old_origin).unwrap().as_deref(),
            Some("model-b")
        );
        assert!(store.context_model(&new_origin).is_err());
        store
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_successor")
            .unwrap();
        store
            .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
            .unwrap();
        store
            .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
            .unwrap();
        assert_eq!(
            store.context_model(&new_origin).unwrap().as_deref(),
            Some("model-b")
        );
        assert!(store.context_model(&old_origin).is_err());
    }

    #[test]
    fn successor_binding_is_exact_idempotent_and_preserves_historical_observation() {
        let root = std::env::temp_dir().join(format!(
            "harness-binding-successor-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("store.sqlite");
        let store = Store::open(&path).unwrap();
        let old = HostIdentity {
            run: "run".into(),
            actor: AgentPath("/root".into()),
            incarnation: "1".into(),
        };
        let new = HostIdentity {
            incarnation: "2".into(),
            ..old.clone()
        };
        store.bind_embedded_actor(&old, None).unwrap();
        let item = Item(serde_json::json!({"type":"message","role":"user","content":[]}));
        let envelope = store
            .admit_embedded_input(&old, "operation", "operator", &item)
            .unwrap();
        assert!(
            store
                .transfer_embedded_binding(&old, &new, &TransferAuthority(false))
                .is_err()
        );
        assert!(store.embedded_binding_matches(&old).unwrap());
        assert_eq!(
            store
                .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
                .unwrap(),
            BindingSuccessorCommit::Installed
        );
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store
                .transfer_embedded_binding(&old, &new, &TransferAuthority(true))
                .unwrap(),
            BindingSuccessorCommit::AlreadyInstalled
        );
        assert!(matches!(
            store.embedded_input_state(&old, "operation").unwrap(),
            EmbeddedInputState::Admitted
        ));
        assert!(
            store
                .admit_embedded_input(&old, "later", "operator", &item)
                .is_err()
        );
        assert!(
            store
                .transfer_embedded_binding(
                    &old,
                    &HostIdentity {
                        incarnation: "3".into(),
                        ..new.clone()
                    },
                    &TransferAuthority(true)
                )
                .is_err()
        );
        assert!(
            store
                .transfer_embedded_binding(
                    &old,
                    &HostIdentity {
                        run: "other".into(),
                        ..new.clone()
                    },
                    &TransferAuthority(true)
                )
                .is_err()
        );
        let connection = store.lock().unwrap();
        connection
            .execute(
                "INSERT INTO requests(id,branch) VALUES ('retained-request','main')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE envelopes SET delivered_request='retained-request' WHERE id=?1",
                [envelope],
            )
            .unwrap();
        drop(connection);
        assert!(
            matches!(store.embedded_input_state(&old, "operation").unwrap(), EmbeddedInputState::Included(request) if request.0 == "retained-request")
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    use crate::{item::Item, model::AgentPath};
    use serde_json::json;

    #[test]
    fn input_identity_dedupe_is_exact_run_incarnation_and_operation() {
        let store = Store::memory().unwrap();
        let first = HostIdentity {
            run: "old-run".into(),
            actor: AgentPath("/root".into()),
            incarnation: "old".into(),
        };
        store.bind_embedded_actor(&first, None).unwrap();
        let item = Item(json!({"type":"message","role":"user","content":"same text"}));
        let first_envelope = store
            .admit_embedded_input(&first, "same-operation", "operator", &item)
            .unwrap();
        // Model a deliberately authorized binding transition in the fixture.
        // Input history remains immutable and cannot become a new admission.
        store.lock().unwrap().execute("UPDATE embedded_bindings SET run_id='new-run',incarnation='new' WHERE agent_path='/root'",[]).unwrap();
        let second = HostIdentity {
            run: "new-run".into(),
            actor: first.actor.clone(),
            incarnation: "new".into(),
        };
        assert!(matches!(
            store
                .embedded_input_state(&second, "same-operation")
                .unwrap(),
            EmbeddedInputState::Missing
        ));
        let second_envelope = store
            .admit_embedded_input(&second, "same-operation", "operator", &item)
            .unwrap();
        assert_ne!(first_envelope, second_envelope);
        assert_eq!(
            store
                .admit_embedded_input(&second, "same-operation", "operator", &item)
                .unwrap(),
            second_envelope
        );
        assert_eq!(store.unread("/root").unwrap().len(), 2);
        store
            .lock()
            .unwrap()
            .execute(
                "UPDATE embedded_bindings SET incarnation='third' WHERE agent_path='/root'",
                [],
            )
            .unwrap();
        let third = HostIdentity {
            incarnation: "third".into(),
            ..second
        };
        let third_envelope = store
            .admit_embedded_input(&third, "same-operation", "operator", &item)
            .unwrap();
        assert_ne!(second_envelope, third_envelope);
    }

    #[test]
    fn schema_six_input_migration_preserves_exact_binding_and_envelope() {
        let mut c = Connection::open_in_memory().unwrap();
        crate::store::schema::initialize(&mut c).unwrap();
        c.execute_batch("DROP TABLE embedded_commands; DROP TABLE embedded_inputs; CREATE TABLE embedded_inputs(agent_path TEXT NOT NULL REFERENCES embedded_bindings(agent_path),operation_id TEXT NOT NULL,envelope_id INTEGER NOT NULL REFERENCES envelopes(id),item_hash TEXT NOT NULL REFERENCES items(hash),PRIMARY KEY(agent_path,operation_id)); UPDATE schema_version SET version=6; INSERT INTO agents(path,parent_path,contract,fork_source,state,created_at) VALUES('/root',NULL,'{}','{}','active',17); INSERT INTO embedded_bindings VALUES('/root','legacy-run','legacy-incarnation'); INSERT INTO items VALUES('legacy-item','{}'); INSERT INTO envelopes(id,sender,recipient,class,item_hash,created_at) VALUES(7,'operator','/root','user','legacy-item',19); INSERT INTO embedded_inputs VALUES('/root','legacy-operation',7,'legacy-item');").unwrap();
        crate::store::schema::initialize(&mut c).unwrap();
        let row: (String, String, String, i64) = c
            .query_row(
                "SELECT run_id,incarnation,operation_id,envelope_id FROM embedded_inputs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "legacy-run".into(),
                "legacy-incarnation".into(),
                "legacy-operation".into(),
                7
            )
        );
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM embedded_commands", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            c.query_row("SELECT created_at FROM envelopes WHERE id=7", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            19
        );
    }

    #[test]
    fn embedded_input_state_requires_exact_incarnation_and_distinguishes_missing() {
        let store = Store::memory().unwrap();
        let identity = HostIdentity {
            run: "run".into(),
            actor: AgentPath("/root".into()),
            incarnation: "first".into(),
        };
        store.bind_embedded_actor(&identity, None).unwrap();
        assert!(matches!(
            store.embedded_input_state(&identity, "absent").unwrap(),
            EmbeddedInputState::Missing
        ));

        store
            .admit_embedded_input(
                &identity,
                "operation-1",
                "operator",
                &Item(json!({"type":"message","role":"user","content":"hello"})),
            )
            .unwrap();
        assert!(matches!(
            store
                .embedded_input_state(&identity, "operation-1")
                .unwrap(),
            EmbeddedInputState::Admitted
        ));

        let replacement = HostIdentity {
            incarnation: "replacement".into(),
            ..identity.clone()
        };
        assert!(matches!(
            store.embedded_input_state(&replacement, "operation-1"),
            Err(EmbeddedError::Binding(_))
        ));

        store
            .lock()
            .unwrap()
            .execute(
                "UPDATE envelopes SET recipient='/root/other' \
                 WHERE id=(SELECT envelope_id FROM embedded_inputs \
                           WHERE agent_path='/root' AND operation_id='operation-1')",
                [],
            )
            .unwrap();
        assert!(matches!(
            store.embedded_input_state(&identity, "operation-1"),
            Err(EmbeddedError::Binding(_))
        ));
    }
}
