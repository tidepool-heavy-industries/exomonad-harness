//! Pin membership is part of a retained occurrence. It never changes the
//! canonical message, its projected speaker, or its editing authority.
use super::*;
use crate::context::{ContextChange, ContextPatch, ContextPin};

// Bound the portion of a plain-text handoff reserved for standing notes,
// independently of the equally sized allowance for recent human messages.
const MAX_PINS: usize = 8;
const MAX_PIN_BYTES: usize = 16 * 1024;

#[derive(Default)]
pub(in crate::store) struct Budget<'a> {
    keys: HashSet<&'a str>,
    bytes: usize,
}

impl<'a> Budget<'a> {
    pub(in crate::store) fn add(&mut self, key: &'a str, bytes: usize) -> Result<()> {
        if key.is_empty()
            || key.len() > 64
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
        {
            return Err(ContextError::InvalidRetention(
                "expected a 1..64 byte pin key containing ASCII letters, digits or ._/-".into(),
            )
            .into());
        }
        if !self.keys.insert(key) {
            return Err(ContextError::InvalidRetention(format!(
                "pin {key} already has an owner, unpin it in the same patch"
            ))
            .into());
        }
        self.bytes = self.bytes.saturating_add(bytes);
        if self.keys.len() > MAX_PINS || self.bytes > MAX_PIN_BYTES {
            return Err(ContextError::InvalidRetention(format!(
                "{} pins ({MAX_PINS} allowed), {} UTF-8 bytes ({MAX_PIN_BYTES} allowed)",
                self.keys.len(),
                self.bytes
            ))
            .into());
        }
        Ok(())
    }
}

pub(super) fn validate(occurrences: &[Occurrence]) -> Result<()> {
    let mut budget = Budget::default();
    for item in occurrences {
        if let Some(key) = item.pin.as_deref() {
            if !removable_note(item) {
                return Err(ContextError::NativeEdit.into());
            }
            let (_, body) = message(&project_bodies(item)?).ok_or(ContextError::NativeEdit)?;
            budget.add(key, body.len())?;
        }
    }
    Ok(())
}

pub(super) fn inspect(snapshot: &ContextSnapshot) -> Result<Vec<ContextPin>> {
    validate(&snapshot.prefix)?;
    Ok(snapshot
        .prefix
        .iter()
        .filter_map(|item| {
            Some(ContextPin {
                reference: reference(std::slice::from_ref(item)),
                key: item.pin.clone()?,
            })
        })
        .collect())
}

pub(super) fn target<'a>(items: &'a [Occurrence], id: &ContextReference) -> Option<&'a Occurrence> {
    let mut matches = items
        .iter()
        .filter(|item| removable_note(item) && reference(std::slice::from_ref(item)) == *id);
    let one = matches.next()?;
    matches.next().is_none().then_some(one)
}

pub(super) fn apply(items: &mut [Occurrence], patch: &ContextPatch) -> Result<()> {
    // Append matches by admitted change position, never by note body. Two
    // different slots can intentionally display byte-identical snapshots.
    let mut new = items.iter_mut().filter(|i| i.origin.request.0.is_empty());
    for change in &patch.changes {
        let pin = match change {
            ContextChange::AppendContextNote { .. } => None,
            ContextChange::AppendPinnedContextNote { key, .. } => Some(key.clone()),
            _ => continue,
        };
        new.next().ok_or(ContextError::UnsupportedState)?.pin = pin;
    }
    if new.next().is_some() {
        return Err(ContextError::UnsupportedState.into());
    }
    for change in &patch.changes {
        if let ContextChange::SetContextPin {
            reference: id, key, ..
        } = change
        {
            let origin = target(items, id)
                .ok_or(ContextError::NativeEdit)?
                .origin
                .clone();
            let item = items
                .iter_mut()
                .find(|i| i.origin == origin)
                .ok_or(ContextError::InvalidReference)?;
            item.pin = key.clone();
        }
    }
    Ok(())
}

pub(super) fn restore(items: &mut [Occurrence], evidence: &[(usize, String)]) -> Result<()> {
    for item in items.iter_mut() {
        item.pin = None;
    }
    for (index, key) in evidence {
        let item = items
            .get_mut(*index)
            .ok_or(ContextError::UnsupportedState)?;
        if item.pin.replace(key.clone()).is_some() {
            return Err(ContextError::UnsupportedState.into());
        }
    }
    Ok(())
}
