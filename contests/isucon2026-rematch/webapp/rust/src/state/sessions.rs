//! 持ち主のメモリのセッション：セッションのログの反映、ログイン・ログアウト・複製からの取り込み、セッションの持ち主の地域
use super::*;
use crate::session_record::Session;

impl Inner {
    /// I3：セッションのログの 1 行を反映する（Login はその利用者の有効なセッションを置き換え、Logout は 1 つを外す）
    pub(super) fn apply_session_record(&mut self, record: crate::session_log::Record) {
        use crate::session_log::Record;
        match record {
            Record::Generation(_) => {}
            Record::Authority { user_id, region } => {
                self.session_authorities.entry(user_id).or_insert(region);
            }
            Record::Login {
                user_id,
                token_hash,
                created_at,
            } => {
                if let Some(old) = self.sessions_by_user.remove(&user_id) {
                    for token in old {
                        self.sessions.remove(&token);
                        if token != token_hash {
                            crate::replica::session_lookup::mark_revoked(&token);
                        }
                    }
                }
                self.sessions.insert(
                    token_hash.clone(),
                    CachedSession {
                        user_id: user_id.clone(),
                        created_at,
                    },
                );
                self.sessions_by_user
                    .insert(user_id, FastSet::from_iter([token_hash]));
            }
            Record::Logout {
                user_id,
                token_hash,
            } => {
                if self
                    .sessions
                    .get(&token_hash)
                    .is_some_and(|session| session.user_id == user_id)
                {
                    self.sessions.remove(&token_hash);
                }
                crate::replica::session_lookup::mark_revoked(&token_hash);
                if let Some(tokens) = self.sessions_by_user.get_mut(&user_id) {
                    tokens.remove(&token_hash);
                    if tokens.is_empty() {
                        self.sessions_by_user.remove(&user_id);
                    }
                }
            }
        }
    }
}

impl OwnerState {
    /// セッション確認（`login_sessions s JOIN users u ... s.active AND u.status = 'active'` と同じ）
    pub fn session(&self, token_hash: &str) -> Option<Session> {
        let inner = self.inner.read().unwrap();
        let cached = inner.sessions.get(token_hash)?;
        let user = inner.users.get(&cached.user_id)?;
        if user.status != "active" {
            return None;
        }
        Some(Session {
            region: user.region.clone(),
            token: String::new(),
            user_id: cached.user_id.clone(),
            token_hash: token_hash.to_owned(),
            created_at: cached.created_at,
        })
    }

    pub(crate) fn session_generation(&self) -> Option<String> {
        self.inner.read().unwrap().session_generation.clone()
    }

    pub(crate) fn session_authority(&self, user_id: &str) -> Option<String> {
        let inner = self.inner.read().unwrap();
        let user = inner.users.get(user_id)?;
        Some(inner.session_authorities.get(user_id).unwrap_or(&user.region).clone())
    }

    /// The caller holds the users row lock. Persist before changing region, so
    /// rollback or a crash cannot move authentication to a different authority.
    pub(crate) async fn pin_session_authority(
        &self,
        log: &crate::session_log::SessionLog,
        user_id: &str,
        current_region: &str,
    ) -> Result<(), Error> {
        let _all = self.sessions_refresh.read().await;
        if self.inner.read().unwrap().session_authorities.contains_key(user_id) {
            return Ok(());
        }
        let record = crate::session_log::Record::Authority {
            user_id: user_id.to_owned(), region: current_region.to_owned(),
        };
        log.append(&record).await?;
        let mut inner = self.inner.write().unwrap();
        inner.apply_session_record(record);
        let region = inner.session_authorities[user_id].clone();
        self.publish(|| replication::Change::SessionAuthority {
            user_id: user_id.to_owned(), region,
        });
        Ok(())
    }

    /// 延長戦 15b：欧米の複製が手元で受けたログイン・ログアウトを自分の写しに当てる（持ち主へは別に届ける。
    /// 持ち主の差分が後から同じ内容で上書きする）
    pub fn mirror_session_record(&self, record: crate::session_log::Record) {
        self.inner.write().unwrap().apply_session_record(record);
    }

    /// ログインのcallbackが再ログイン・ログアウトより遅れることがあるため、現在の有効なセッションを読み直す。
    /// 作成時刻だけでは、後続のログアウトによって空になった状態への古いtokenの復活を防げない。
    pub async fn record_login_session(
        &self,
        user_id: &str,
        _token_hash: &str,
        _created_at: DateTime<Utc>,
    ) {
        self.refresh_sessions(user_id).await;
    }

    /// I3：ログインをログとメモリへ順に反映し、ログの同期が完了してから成功を返す（利用者が有効なときだけ、
    /// その利用者の有効なセッションを置き換える）。利用者が無い・退会済みなら None（401）。
    /// 同じ利用者のログイン・ログアウト・読み直しとは session_refresh で直列にし、ログの順とメモリの順を揃える。
    pub async fn login_with_log(
        &self,
        log: &crate::session_log::SessionLog,
        user_id: &str,
        token_hash: &str,
    ) -> Result<Option<DateTime<Utc>>, Error> {
        let lock_wait = crate::phase::LOGIN_STATE_LOCK.timer();
        let all = self.sessions_refresh.read().await;
        let guard = self.session_refresh[key_shard("session", user_id)]
            .lock()
            .await;
        drop(lock_wait);
        let Some(user) = self.user(user_id) else {
            return Ok(None);
        };
        let created_at = DateTime::from_timestamp_micros(Utc::now().timestamp_micros())
            .ok_or_else(|| anyhow::anyhow!("invalid timestamp"))?;
        let record = crate::session_log::Record::Login {
            user_id: user_id.to_owned(),
            token_hash: token_hash.to_owned(),
            created_at,
        };
        let append_timer = crate::phase::LOGIN_LOG_APPEND.timer();
        let pending_sync = log.append_pending(&record)?;
        let replaced = {
            let mut inner = self.inner.write().unwrap();
            let replaced = inner
                .sessions_by_user
                .get(user_id)
                .is_some_and(|tokens| !tokens.is_empty());
            inner.apply_session_record(record);
            self.publish(|| replication::Change::sessions(&inner, user_id));
            replaced
        };
        drop(guard);
        // 同じ shard の次の要求も同じ fdatasync にまとめられる。初期化の
        // reload/truncate を防ぐ sessions_refresh は同期が終わるまで保持する。
        {
            let _sync = crate::phase::LOGIN_LOG_SYNC.timer();
            pending_sync.wait().await?;
        }
        drop(append_timer);
        drop(all);
        // I2：その利用者の地域の複製が取り込むまで（上限つきで）待つ
        if let Some(journal) = &self.replication
            && !crate::regional_session::owner_configured()
        {
            let _ack = crate::phase::LOGIN_REPLICA_ACK.timer();
            crate::replica::after_session_change(journal, &user.region).await;
            // 延長戦 15（アドバイザー H1）：以前のセッションを置き換えたなら、地域の複製が古い token を外すまで待つ。
            // 届かないまま成功を返すと、複製が古い token で Memories を返しうる
            if replaced && !crate::replica::after_login_replaced(journal, &user.region).await {
                return Err(crate::api_error::new_api_error(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "replication_unavailable",
                ));
            }
        }
        Ok(Some(created_at))
    }

    /// main（E448）：地域の複製が手元で受けたログインの取り込み（届けの列・未知の token の問い合わせ）。
    /// login_with_log と同じくログに書いてからメモリへ当てるが、地域の複製の適用は待たない（送ってきた複製が当て済み）。
    /// 次のものは当てない（Ok(false)）：利用者が無い・退会済み、持ち主が失効させた token、既に有効な同じ token、
    /// 複製でのログインの時刻（`created_at`）より新しい別の token が有効なとき（遅れて届いた古いログインが新しい token を
    /// 置き換えて取り消すのを防ぐ）。時刻が無い（古い複製）ときは最後の判定を省く。
    pub async fn import_login(
        &self,
        log: &crate::session_log::SessionLog,
        user_id: &str,
        token_hash: &str,
        created_at: Option<DateTime<Utc>>,
    ) -> Result<bool, Error> {
        let all = self.sessions_refresh.read().await;
        let guard = self.session_refresh[key_shard("session", user_id)]
            .lock()
            .await;
        if self.user(user_id).is_none() || crate::replica::session_lookup::is_revoked(token_hash) {
            return Ok(false);
        }
        {
            let inner = self.inner.read().unwrap();
            if inner
                .sessions
                .get(token_hash)
                .is_some_and(|session| session.user_id == user_id)
            {
                return Ok(false);
            }
            let newer_exists = created_at.is_some_and(|created_at| {
                inner.sessions_by_user.get(user_id).is_some_and(|tokens| {
                    tokens.iter().any(|token| {
                        token != token_hash
                            && inner
                                .sessions
                                .get(token)
                                .is_some_and(|session| session.created_at > created_at)
                    })
                })
            });
            if newer_exists {
                return Ok(false);
            }
        }
        let created_at = match created_at {
            Some(created_at) => created_at,
            None => DateTime::from_timestamp_micros(Utc::now().timestamp_micros())
                .ok_or_else(|| anyhow::anyhow!("invalid timestamp"))?,
        };
        let record = crate::session_log::Record::Login {
            user_id: user_id.to_owned(),
            token_hash: token_hash.to_owned(),
            created_at,
        };
        log.append(&record).await?;
        let mut inner = self.inner.write().unwrap();
        inner.apply_session_record(record);
        self.publish(|| replication::Change::sessions(&inner, user_id));
        drop(inner);
        drop((guard, all));
        Ok(true)
    }

    /// I3：ログとメモリから順に失効させ、同期完了まで成功を返さない。
    pub async fn logout_with_log(
        &self,
        log: &crate::session_log::SessionLog,
        user_id: &str,
        token_hash: &str,
    ) -> Result<(), Error> {
        let _all = self.sessions_refresh.read().await;
        let guard = self.session_refresh[key_shard("session", user_id)]
            .lock()
            .await;
        let record = crate::session_log::Record::Logout {
            user_id: user_id.to_owned(),
            token_hash: token_hash.to_owned(),
        };
        let pending_sync = log.append_pending(&record)?;
        {
            let mut inner = self.inner.write().unwrap();
            inner.apply_session_record(record);
            self.publish(|| replication::Change::sessions(&inner, user_id));
        }
        drop(guard);
        pending_sync.wait().await
    }

    /// 利用者の有効なセッションを DB から読み直し、同じロックの下で複製へ公開する。
    /// I3 のログが有効なときは、退会（全セッションの無効化）だけが呼ぶ。
    pub async fn refresh_sessions(&self, user_id: &str) {
        let _all = self.sessions_refresh.read().await;
        let _guard = self.session_refresh[key_shard("session", user_id)].lock().await;
        let rows: Result<Vec<(String, DateTime<Utc>)>, sqlx::Error> = sqlx::query_as(
            "SELECT token_hash, created_at FROM login_sessions WHERE user_id = $1 AND active = true",
        )
        .bind(user_id)
        .fetch_all(&self.db)
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(err) => return self.disable("refresh_sessions", &err.into()),
        };
        let mut inner = self.inner.write().unwrap();
        if let Some(old) = inner.sessions_by_user.remove(user_id) {
            for token_hash in old {
                inner.sessions.remove(&token_hash);
            }
        }
        let mut tokens = HashSet::new();
        for (token_hash, created_at) in rows {
            tokens.insert(token_hash.clone());
            inner.sessions.insert(
                token_hash,
                CachedSession {
                    user_id: user_id.to_owned(),
                    created_at,
                },
            );
        }
        if !tokens.is_empty() {
            inner
                .sessions_by_user
                .insert(user_id.to_owned(), tokens.into_iter().collect());
        }
        self.publish(|| replication::Change::sessions(&inner, user_id));
    }

}
