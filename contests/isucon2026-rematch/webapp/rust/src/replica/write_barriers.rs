//! Successfully relayed writes must not be forgotten before the replica applies them.
use std::collections::{HashMap, HashSet};

use super::Cursor;

const MAX_KEYS: usize = 200_000;

#[derive(Default)]
pub(super) struct WriteBarriers {
    // None means a successful response did not give us an unambiguous cursor.
    required: HashMap<String, Option<Cursor>>,
    overflowed: bool,
    retired_epochs: HashSet<String>,
}

impl WriteBarriers {
    pub(super) fn remember(&mut self, key: String, cursor: Option<Cursor>) {
        self.remember_with_limit(key, cursor, MAX_KEYS);
    }

    fn remember_with_limit(&mut self, key: String, cursor: Option<Cursor>, limit: usize) {
        if cursor
            .as_ref()
            .is_some_and(|cursor| self.retired_epochs.contains(&cursor.epoch))
        {
            return;
        }
        if let Some(required) = self.required.get_mut(&key) {
            match (required.as_mut(), cursor) {
                (Some(old), Some(new)) if old.epoch == new.epoch => {
                    old.seq = old.seq.max(new.seq);
                }
                _ => *required = None,
            }
        } else if self.required.len() < limit {
            self.required.insert(key, cursor);
        } else {
            // Forgetting outstanding writes would let later reads serve old state.
            // At the cap, keep using the owner until this process is restarted.
            self.overflowed = true;
        }
    }

    pub(super) fn allows(&mut self, key: &str, applied: &Cursor) -> bool {
        if self.overflowed {
            return false;
        }
        match self.required.get(key) {
            Some(Some(required))
                if required.epoch == applied.epoch && required.seq <= applied.seq =>
            {
                self.required.remove(key);
                true
            }
            Some(_) => false,
            None => true,
        }
    }

    /// A replacement snapshot includes (or intentionally resets) the previous
    /// epoch. Keep requirements for any other epoch, including responses that
    /// arrived ahead of the snapshot. Ignore delayed responses of retired epochs.
    pub(super) fn replace_epoch(&mut self, previous: &Cursor, current: &Cursor) {
        if previous.epoch.is_empty() || previous.epoch == current.epoch {
            return;
        }
        self.required.retain(|_, required| {
            required
                .as_ref()
                .is_none_or(|cursor| cursor.epoch != previous.epoch)
        });
        if self.retired_epochs.len() < MAX_KEYS {
            self.retired_epochs.insert(previous.epoch.clone());
        } else {
            self.overflowed = true;
        }
    }
}

#[cfg(test)]
mod tests;
