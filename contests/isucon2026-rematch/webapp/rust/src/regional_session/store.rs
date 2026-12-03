use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tokio::sync::{Mutex, RwLock as AsyncRwLock};

use crate::api_error::Error;
use crate::session::Session;
use crate::session_log::{Record, SessionLog};
use crate::state::OwnerState;

#[derive(Clone)]
struct Entry {
    hash: String,
    created_at: DateTime<Utc>,
}

#[derive(Default)]
struct View {
    generation: Option<String>,
    applied_at: Option<Instant>,
    users: HashMap<String, Option<Entry>>,
    tokens: HashMap<String, String>,
}

impl View {
    fn apply(&mut self, record: Record) {
        match record {
            Record::Authority { .. } => {}
            Record::Generation(generation) => {
                self.generation = Some(generation);
                self.users.clear();
                self.tokens.clear();
                self.applied_at = None;
            }
            Record::Login {
                user_id,
                token_hash,
                created_at,
            } => {
                if let Some(Some(old)) = self.users.insert(
                    user_id.clone(),
                    Some(Entry {
                        hash: token_hash.clone(),
                        created_at,
                    }),
                ) {
                    self.tokens.remove(&old.hash);
                }
                self.tokens.insert(token_hash, user_id);
            }
            Record::Logout {
                user_id,
                token_hash,
            } => {
                // A logout admitted before a concurrent replacement must not
                // revoke the newer login when it finally obtains the lock.
                let matches = self.users.get(&user_id).is_none_or(|entry| {
                    entry.as_ref().is_none_or(|entry| entry.hash == token_hash)
                });
                if matches {
                    self.users.insert(user_id, None);
                    self.tokens.remove(&token_hash);
                }
            }
        }
    }

    fn ready(&self, expected: Option<&str>) -> bool {
        self.generation.is_some()
            && expected.is_none_or(|value| self.generation.as_deref() == Some(value))
            && self
                .applied_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
    }
}

pub(super) struct Store {
    pub(super) region: String,
    log: SessionLog,
    view: RwLock<View>,
    reset: AsyncRwLock<()>,
    users: [Mutex<()>; 128],
}

impl Store {
    pub(super) fn open(path: PathBuf, region: String) -> std::io::Result<Self> {
        // Only the collection window changes. Every response still waits for
        // its record's fdatasync; the default preserves the previous 200us.
        let group_delay = std::env::var("ISUREAL_REGIONAL_SESSION_LOG_DELAY_US")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(200)
            .min(20_000);
        let log = SessionLog::open(path, Duration::from_micros(group_delay))?;
        let mut view = View::default();
        log.replay(|record| view.apply(record))?;
        Ok(Self {
            region,
            log,
            view: RwLock::new(view),
            reset: AsyncRwLock::new(()),
            users: std::array::from_fn(|_| Mutex::new(())),
        })
    }

    pub(super) fn generation(&self) -> Option<String> {
        self.view.read().unwrap().generation.clone()
    }

    pub(super) fn ready(&self) -> bool {
        self.view.read().unwrap().ready(None)
    }

    pub(super) fn suspend(&self) {
        self.view.write().unwrap().applied_at = None;
    }

    /// Called before applying a batch. ACK must follow durable reset and snapshot
    /// application, and reusing the same identity must preserve sessions.
    pub(super) async fn reconcile(&self, generation: &str) -> Result<(), Error> {
        if self.generation().as_deref() == Some(generation) {
            return Ok(());
        }
        let _reset = self.reset.write().await;
        if self.generation().as_deref() == Some(generation) {
            return Ok(());
        }
        self.suspend();
        self.log.truncate().map_err(anyhow::Error::from)?;
        let record = Record::Generation(generation.to_owned());
        self.log.append(&record).await?;
        self.view.write().unwrap().apply(record);
        Ok(())
    }

    pub(super) fn applied(&self, generation: &str) {
        let mut view = self.view.write().unwrap();
        if view.generation.as_deref() == Some(generation) {
            view.applied_at = Some(Instant::now());
        }
    }

    pub(super) fn lookup(
        &self,
        state: &OwnerState,
        hash: &str,
        expected: Option<&str>,
    ) -> Result<Option<Session>, Error> {
        let view = self.view.read().unwrap();
        if !view.ready(expected) {
            return Err(super::unavailable());
        }
        if let Some(user_id) = view.tokens.get(hash) {
            let Some(user) = state
                .user(user_id)
                .filter(|u| state.session_authority(&u.id).as_deref() == Some(&self.region))
            else {
                return Ok(None);
            };
            let Some(Some(entry)) = view.users.get(user_id) else {
                return Ok(None);
            };
            return Ok(Some(Session {
                region: user.region,
                token: String::new(),
                user_id: user_id.clone(),
                token_hash: hash.to_owned(),
                created_at: entry.created_at,
            }));
        }
        // Initial sessions are inherited from the current owner snapshot until
        // that user first logs in/out at the authority. Never revive a superseded
        // initial token from a later snapshot.
        Ok(state.session(hash).filter(|session| {
            state.session_authority(&session.user_id).as_deref() == Some(&self.region)
                && !view.users.contains_key(&session.user_id)
        }))
    }

    pub(super) async fn change(
        &self,
        state: &OwnerState,
        expected: &str,
        user_id: &str,
        hash: &str,
        logout: bool,
    ) -> Result<DateTime<Utc>, Error> {
        let _reset = self.reset.read().await;
        let shard = user_id.bytes().fold(0usize, |acc, b| {
            acc.wrapping_mul(31).wrapping_add(b as usize)
        }) % self.users.len();
        let _user = self.users[shard].lock().await;
        if !self.view.read().unwrap().ready(Some(expected)) {
            return Err(super::unavailable());
        }
        if state
            .user(user_id)
            .is_none_or(|user| state.session_authority(&user.id).as_deref() != Some(&self.region))
        {
            return Err(super::invalid_session());
        }
        let created_at = DateTime::from_timestamp_micros(Utc::now().timestamp_micros())
            .ok_or_else(super::unavailable)?;
        let record = if logout {
            Record::Logout {
                user_id: user_id.to_owned(),
                token_hash: hash.to_owned(),
            }
        } else {
            Record::Login {
                user_id: user_id.to_owned(),
                token_hash: hash.to_owned(),
                created_at,
            }
        };
        self.log.append(&record).await?;
        self.view.write().unwrap().apply(record);
        Ok(created_at)
    }
}

#[cfg(test)]
mod tests;
