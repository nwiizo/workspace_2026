//! 要求の振り分け（複製の手元か持ち主への中継か）と、書き込みの後の複製の ACK の待ち・位置の見出し。
//! 地域の門を持つ要求の記録（止まった要求の報告）もここ
use super::*;

/// E486（A1＋G1 で初期化が 60 秒で 504、asia1 の要求が 1 件も終わらない）の調べ：持ち主の要求の門を持って処理中の要求。
/// 初期化が門の書き込みを 1 秒以上待ったら、終わらない要求（経路・経過、本文や token は出さない）を毎秒記録に出す
pub(super) const GATE_SHARDS: usize = 16;
pub(super) type RequestStage = Arc<Mutex<(&'static str, Instant)>>;
pub(super) struct GateEntry {
    pub(super) method: Method,
    pub(super) uri: Uri,
    pub(super) started: Instant,
    pub(super) stage: Option<RequestStage>,
}
pub(super) type GateShard = Mutex<HashMap<u64, GateEntry>>;
pub(super) static GATE_HOLDERS: std::sync::LazyLock<Vec<GateShard>> =
    std::sync::LazyLock::new(|| (0..GATE_SHARDS).map(|_| Mutex::new(HashMap::new())).collect());
pub(super) static GATE_NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

tokio::task_local! {
    pub(super) static REQUEST_STAGE: RequestStage;
}

/// 停止した POST の待ち先を初期化の診断へ載せる。投稿以外では何もしない。
pub(crate) fn request_stage(stage: &'static str) {
    if !cfg!(feature = "measure") {
        return;
    }
    let _ = REQUEST_STAGE.try_with(|current| {
        *current.lock().unwrap() = (stage, Instant::now());
    });
}

pub(super) struct GateHolder(pub(super) u64, pub(super) Option<RequestStage>);

impl GateHolder {
    pub(super) fn new(method: &Method, uri: &Uri) -> Self {
        // 計測なしでは経路文字列・時刻・表・POSTの段階を作らない。
        // 実際の初期化との排他は dispatch の requests guard が持つ。
        if !cfg!(feature = "measure") {
            return Self(0, None);
        }
        let id = GATE_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stage = (*method == Method::POST && uri.path() == "/api/posts")
            .then(|| Arc::new(Mutex::new(("dispatch", Instant::now()))));
        GATE_HOLDERS[id as usize % GATE_SHARDS]
            .lock()
            .unwrap()
            .insert(id, GateEntry {
                method: method.clone(),
                uri: uri.clone(),
                started: Instant::now(),
                stage: stage.clone(),
            });
        Self(id, stage)
    }
}

impl Drop for GateHolder {
    fn drop(&mut self) {
        if !cfg!(feature = "measure") {
            return;
        }
        GATE_HOLDERS[self.0 as usize % GATE_SHARDS]
            .lock()
            .unwrap()
            .remove(&self.0);
    }
}

/// census：門を持って処理中の要求の数
pub(crate) fn gate_holder_count() -> usize {
    GATE_HOLDERS.iter().map(|shard| shard.lock().unwrap().len()).sum()
}

/// 門を持って処理中の要求の数と、古い順の `limit` 件（「GET /api/feeds/public 12.3s」）
pub(super) fn gate_holders(limit: usize) -> (usize, Vec<String>) {
    gate_holders_older_than(limit, Duration::ZERO)
}

pub(super) fn gate_holders_older_than(limit: usize, minimum_age: Duration) -> (usize, Vec<String>) {
    let mut all: Vec<(String, Duration, String)> = GATE_HOLDERS
        .iter()
        .flat_map(|shard| {
            shard
                .lock()
                .unwrap()
                .values()
                .filter(|entry| entry.started.elapsed() >= minimum_age)
                .map(|entry| {
                    let detail = entry.stage.as_ref().map(|stage| {
                        let (name, started) = *stage.lock().unwrap();
                        format!(" stage={name} stage_age={:.1}s", started.elapsed().as_secs_f64())
                    }).unwrap_or_default();
                    // Only diagnostics need text. Never include the URI query.
                    let description = format!("{} {}", entry.method, entry.uri.path());
                    (description, entry.started.elapsed(), detail)
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let count = all.len();
    all.sort_by_key(|(_, age, _)| std::cmp::Reverse(*age));
    let oldest = all
        .into_iter()
        .take(limit)
        .map(|(what, age, detail)| format!("{what} {:.1}s{detail}", age.as_secs_f64()))
        .collect();
    (count, oldest)
}

/// 次の走行前に再起動で回避する場合も、30 秒残った要求を census の周期で記録する。
pub(crate) fn report_stalled_requests() {
    let (count, oldest) = gate_holders_older_than(5, Duration::from_secs(30));
    if count > 0 {
        crate::logger::warn(&format!(
            "request gate stalled: {count} older than 30s, oldest [{}]",
            oldest.join(", ")
        ));
    }
}

/// 初期化の門（書き込み）を取る。1 秒を超えたら、待っている相手を毎秒記録する（待ちの順番は同じ future のまま保つ）
pub(super) async fn acquire_initialize_gate(journal: &Journal) -> tokio::sync::RwLockWriteGuard<'_, ()> {
    if !cfg!(feature = "measure") {
        return journal.requests.write().await;
    }
    let started = Instant::now();
    let acquire = journal.requests.write();
    tokio::pin!(acquire);
    loop {
        tokio::select! {
            gate = &mut acquire => {
                if started.elapsed() >= Duration::from_secs(1) {
                    crate::logger::warn(&format!(
                        "initialize acquired the request gate after {}ms",
                        started.elapsed().as_millis()
                    ));
                }
                return gate;
            }
            () = tokio::time::sleep(Duration::from_secs(1)) => {
                let (count, oldest) = gate_holders(5);
                crate::logger::warn(&format!(
                    "initialize waiting for the request gate {}ms: {count} in flight, oldest [{}]",
                    started.elapsed().as_millis(),
                    oldest.join(", ")
                ));
            }
        }
    }
}

pub(crate) async fn dispatch(
    State(replica): State<Option<Arc<Replica>>>,
    req: Request,
    next: Next,
) -> Response {
    // Retain the shared URI across next.run(req) without copying its path.
    let uri = req.uri().clone();
    let path = uri.path();
    if let Some(replica) = replica {
        // N1：鮮度は要求が届いた時刻で判定する（待っている間に基準が動かない）
        let arrived = chrono::Utc::now().timestamp_micros();
        if path.starts_with("/_internal/") {
            return StatusCode::NOT_FOUND.into_response();
        }
        // A1：asia1 の前段が署名した中継（asia2 への Memories）は振り分けない（asia2 の PG で答える。戻すと輪になる）
        if crate::session::owner_relayed(req.headers()) {
            return next.run(req).await;
        }
        // 延長戦 15b：ログイン・ログアウトは手元で受ける（持ち主へは列で届ける）
        // 手元で受けるのは「写しが知っていて、鍵が合い、この地域の利用者」のログインと、写しが知っているこの地域の
        // セッションのログアウトだけ。それ以外（未着の新しい利用者・鍵の誤り・ほかの地域）は持ち主へ中継し、401 と guard が
        // 読む失敗ログは asia1 の従来の経路に任せる
        if (local_sessions() || crate::regional_session::local_ready())
            && *req.method() == Method::POST && path == "/api/auth/login" {
            let (parts, body) = req.into_parts();
            let bytes = to_bytes(body, 64 * 1024).await.unwrap_or_default();
            let local = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|value| {
                    let username = value.get("username")?.as_str()?;
                    let secret = value.get("secretKey")?.as_str()?;
                    let user = replica.state.user_by_username(username)?;
                    let hash = hex::encode(sha2::Sha256::digest(secret.as_bytes()));
                    let authority = if crate::regional_session::local_configured() {
                        replica.state.session_authority(&user.id)
                    } else {
                        Some(user.region.clone())
                    };
                    (user.status == "active"
                        && authority.as_deref() == Some(&replica.region)
                        && bool::from(user.secret_key_hash.as_bytes().ct_eq(hash.as_bytes())))
                    .then_some(())
                })
                .is_some();
            let req = Request::from_parts(parts, Body::from(bytes));
            if local {
                crate::phase::REPLICA_LOGIN_LOCAL.record(Duration::ZERO);
                return next.run(req).await;
            }
            crate::phase::REPLICA_LOGIN_RELAY.record(Duration::ZERO);
            return replica
                .proxy(req)
                .await
                .unwrap_or_else(IntoResponse::into_response);
        }
        if (local_sessions() || crate::regional_session::local_ready())
            && *req.method() == Method::POST && path == "/api/auth/logout" {
            if replica.history_allowed(req.headers()) {
                return next.run(req).await;
            }
            return replica
                .proxy(req)
                .await
                .unwrap_or_else(IntoResponse::into_response);
        }
        // 延長戦 15a：画像の GET（欧米の nginx が履歴の複製へ送る）は、初期の投稿の画像だけを手元で返し、ほかは持ち主へ
        if *HISTORY_ONLY && *req.method() == Method::GET && path.starts_with("/api/images/") {
            let query = req.uri().query().map(str::to_owned);
            let ip = crate::ip_ban::extract_client_ip(&req);
            // 延長戦 15（アドバイザー）：差分を 1 秒以内に受けた複製だけが手元で返す（古い gone_posts・作者の状態で返さない）
            let fresh = replica.fresh_for(arrived, HISTORY_FRESH, false).await;
            // N2：走行中の新しい画像は、前に持ち主から受けた写しがあれば手元で返す（初期の画像の SQL より先に、メモリだけで）
            let image_id = path
                .strip_prefix("/api/images/")
                .filter(|id| crate::image_pack::canonical_uuid(id).is_some());
            if fresh
                && let Some(image_id) = image_id
                && let Some(response) = replica
                    .local_recent_image(image_id, query.as_deref(), &ip)
                    .await
            {
                return response;
            }
            if fresh
                && let Some(response) = replica.local_initial_image(path, query, ip).await
            {
                return response;
            }
            crate::phase::REPLICA_IMAGE_RELAY.record(Duration::ZERO);
            let response = replica
                .proxy(req)
                .await
                .unwrap_or_else(IntoResponse::into_response);
            return match image_id {
                Some(image_id) => replica.remember_relayed_image(image_id, response).await,
                None => response,
            };
        }
        // 延長戦 15：ログイン直後の履歴の要求は、セッションの差分が届く前に来ることがある（E422 で欧米の Memories が
        // 中継されて 0.37〜0.40 秒）。中継は往復 100ms 以上なので、先に少しだけ到着を待つ
        let history = history_read(req.method(), path);
        let local = local_read(req.method(), path);
        if history || ((*FULL_READS || replica.seq_reads) && local) {
            replica.wait_for_session(req.headers(), *HISTORY_SESSION_WAIT).await;
        }
        // 延長戦 15（H2）：履歴は 1 秒以内に差分を受けた複製だけが返す（取り消しの待ちの上限 2 秒より短い）。
        let fresh = local
            && replica
                .fresh_for(
                    arrived,
                    if history { HISTORY_FRESH } else { LINK_TIMEOUT },
                    !history,
                )
                .await;
        let progress = replica.progress.read().await;
        let fresh = fresh && (!replica.seq_reads || progress.seq_read_ready());
        // 延長戦 15：履歴の要求を地域内で返せなかった理由を数える（E424 で欧米の Memories が平均 0.32〜0.37 秒と中継が多い）
        let relay_reason: Option<&'static crate::phase::Phase> = if !local {
            Some(&crate::phase::REPLICA_RELAY_OTHER)
        } else if !fresh {
            Some(&crate::phase::REPLICA_HISTORY_RELAY_LINK)
        } else if !replica.caught_up_for(req.headers(), &progress.cursor) {
            Some(&crate::phase::REPLICA_HISTORY_RELAY_SESSION)
        } else if (history || *FULL_READS || replica.seq_reads)
            && !replica.history_allowed(req.headers())
        {
            // N1：手元で返すのは自分の地域の利用者だけ（取り消しは利用者の地域の複製だけを待つため）
            Some(&crate::phase::REPLICA_HISTORY_RELAY_USER)
        } else {
            None
        };
        if history {
            relay_reason
                .unwrap_or(&crate::phase::REPLICA_HISTORY_LOCAL)
                .record(Duration::ZERO);
        } else if local && relay_reason.is_none() {
            crate::phase::REPLICA_READ_LOCAL.record(Duration::ZERO);
        } else if local && !fresh {
            crate::phase::REPLICA_READ_RELAY_STALE.record(Duration::ZERO);
        }
        if relay_reason.is_none() {
            let cursor = progress.cursor.clone();
            drop(progress);
            // H5：手元の答えが古いと分かったら（ハンドラの印）、同じ要求を持ち主へ中継し直す。GET なので本体は無い
            let retry = (history || *FULL_READS || replica.seq_reads)
                .then(|| (req.uri().clone(), req.headers().clone()));
            let mut response = next.run(req).await;
            if let Some((uri, headers)) = retry
                && (response.headers().contains_key(crate::memory_api::HISTORY_RELAY_HEADER)
                    || response.extensions().get::<crate::api_error::ReadFromOwner>().is_some())
            {
                if history {
                    crate::phase::REPLICA_HISTORY_RELAY_STALE.record(Duration::ZERO);
                } else {
                    crate::phase::REPLICA_READ_RELAY_STALE.record(Duration::ZERO);
                }
                let mut again = Request::new(Body::empty());
                *again.method_mut() = Method::GET;
                *again.uri_mut() = uri;
                *again.headers_mut() = headers;
                return replica
                    .proxy(again)
                    .await
                    .unwrap_or_else(IntoResponse::into_response);
            }
            response
                .headers_mut()
                .insert("x-isureal-read", HeaderValue::from_static("replica"));
            response
                .headers_mut()
                .insert("x-isureal-state-epoch", cursor.epoch.parse().unwrap());
            response
                .headers_mut()
                .insert("x-isureal-state-seq", cursor.seq.into());
            return response;
        }
        drop(progress);
        return replica
            .proxy(req)
            .await
            .unwrap_or_else(IntoResponse::into_response);
    }
    let writing = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let journal = raw_owner().and_then(|state| state.journal());
    let initializing = path == "/api/initialize" && *req.method() == Method::POST;
    // Initialization cannot overlap a write whose post-commit refresh still
    // belongs to the previous dataset. Polls must stay available to ACK the reset.
    let _initialize_gate = if initializing {
        match journal {
            Some(journal) => Some(acquire_initialize_gate(journal).await),
            None => None,
        }
    } else {
        None
    };
    if initializing
        && journal.is_some()
        && let Some(state) = raw_owner()
    {
        state.begin_replication_initialize();
    }
    let _request_gate =
        if !initializing && !path.starts_with("/_internal/") && path != "/api/notifications" {
            match journal {
                Some(journal) => {
                    let gate = journal.requests.read().await;
                    Some((gate, GateHolder::new(req.method(), &uri)))
                }
                None => None,
            }
        } else {
            None
        };
    if writing && !initializing && journal.is_some_and(|j| !j.log.lock().unwrap().healthy) {
        return unavailable().into_response();
    }
    // C2（main、architect 未着手1）：この要求の処理中に差分が増えていなければ ACK を待たない（Inner を変えない書き込みの往復を省く）
    let seq_before = journal.map(|j| j.cursor().seq);
    // E420：ACK=auth の取り消しは、取り消される利用者の地域の複製だけを待つ（複製は自分の地域の利用者だけを地域内で返す）。
    // 全複製を待つと、asia の履歴ユーザーのログアウトまで欧米の複製の往復を払い、平均 0.008→0.601 秒になった
    let wait = match journal {
        Some(journal) if journal.ack_auth_only && writing => {
            auth_wait(
                req.method(),
                path,
                req.headers(),
                crate::regional_session::owner_configured(),
            )
        }
        _ => None,
    };
    // E734/E735（A）：投稿の地域の待ちが処理の前に決まらない（欧米で手元ログインした token が持ち主に未着）なら、
    // 処理の後（token の取り込み後）に決め直す。それでも決まらなければ全複製を待つ（待たずに 201 を返さない）
    let late_post_wait = (wait.is_none()
        && journal.is_some_and(|journal| journal.ack_auth_only)
        && is_post_write(req.method(), path))
    .then(|| (req.method().clone(), session_headers(req.headers())));
    let post_create = req.method() == Method::POST && path == "/api/posts";
    let edge_acks = post_create.then(|| edge_ack_region(req.headers())).flatten();
    // N1′：asia の待受の成功の書き込みは、処理の後 H まで応答を返さない（受け口が D だけ古い印で手元の読みを返すため）
    let n1_hold = req
        .extensions()
        .get::<super::N1Hold>()
        .map(|hold| hold.0)
        .filter(|_| !initializing && super::n1::holds(req.method(), path));
    let stage = _request_gate.as_ref().and_then(|(_, holder)| holder.1.clone());
    let mut response = match stage {
        Some(stage) => {
            let response = REQUEST_STAGE.scope(stage.clone(), next.run(req)).await;
            *stage.lock().unwrap() = ("replica_ack", Instant::now());
            response
        }
        None => next.run(req).await,
    };
    let handled = tokio::time::Instant::now();
    let wait = narrow_fresh_wait(wait, response.extensions().get::<FreshUserWrite>(), *FRESH_USER_WAIT);
    if initializing && journal.is_some_and(|journal| !journal.log.lock().unwrap().healthy) {
        return unavailable().into_response();
    }
    if writing
        && response.status().is_success()
        && let Some(journal) = journal
    {
        if !journal.log.lock().unwrap().healthy {
            return unavailable().into_response();
        }
        let cursor = journal.cursor();
        // I2：ACK=sessions でも、ログアウトは全複製の ACK を待つ（失効した token を地域内で受け付けない）。
        // ログインは新しい token が未着なら複製が持ち主へ中継するので待たない（利用者の地域の複製だけは state 側で上限つきで待つ）
        let session_only = (journal.ack_skip_sessions && path == "/api/auth/login")
            || crate::regional_session::is_response(&response);
        let owner_session = crate::regional_session::is_owner_response(&response);
        let relationship = crate::regional_session::owner_configured()
            .then(|| response.extensions().get::<RelationshipAck>().copied()).flatten();
        if journal.ack_auth_only {
            if initializing {
                // H6：初期化は全複製が新しい世代の写真を当てるまで待つ（上限つき。初期化の応答は失敗にしない）
                let waited = Instant::now();
                let timeout = if crate::regional_session::owner_configured() {
                    REGIONAL_INITIALIZE_TIMEOUT
                } else {
                    SYNC_TIMEOUT
                };
                let applied = journal
                    .wait_applied_scope_for(&cursor, None, false, timeout)
                    .await
                    .is_ok();
                // E486 の調べ：全複製が新しい世代を当てたか（どの複製が遅れたかは ACK の位置で）
                let acks = journal
                    .log
                    .lock()
                    .unwrap()
                    .acks
                    .iter()
                    .map(|(name, seq)| format!("{name}={seq:?}"))
                    .collect::<Vec<_>>()
                    .join(",");
                crate::logger::warn(&format!(
                    "initialize replicas applied={applied} in {}ms (target seq {}, acks {acks})",
                    waited.elapsed().as_millis(),
                    cursor.seq
                ));
                // Authorities may still hold tokens for the previous dataset.
                // A successful initialize must wait for their durable reset.
                if !applied && crate::regional_session::owner_configured() {
                    return unavailable().into_response();
                }
            } else if let Some(wait) = &wait.or_else(|| {
                let (method, headers) = late_post_wait?;
                Some(match auth_wait(&method, path, &headers, crate::regional_session::owner_configured()) {
                    Some(wait) => {
                        crate::phase::REPLICA_POST_WAIT_LATE.record(Duration::ZERO);
                        wait
                    }
                    None => {
                        crate::phase::REPLICA_POST_WAIT_ALL.record(Duration::ZERO);
                        AuthWait { scope: WaitScope::All, strict: false }
                    }
                })
            })
                && seq_before != Some(cursor.seq)
                && !edge_acks.as_deref().is_some_and(|edge| {
                    let skip = matches!(&wait.scope, WaitScope::Region(region) if region == edge);
                    if skip {
                        crate::phase::POST_REPLICA_ACK_EDGE_SKIP.record(Duration::ZERO);
                    }
                    skip
                })
            {
                // POST_TOTAL_EDGE ends inside the handler, before this ACK wait.
                let ack_timer = (post_create
                    && matches!(&wait.scope, WaitScope::Region(region) if region != "asia"))
                    .then(|| crate::phase::POST_REPLICA_ACK_EDGE.timer());
                let applied = match &wait.scope {
                    WaitScope::Region(region) => {
                        let _timer = crate::phase::REPLICA_AUTH_WAIT_REGION.timer();
                        journal.wait_region_applied(region, *REVOKE_WAIT).await
                    }
                    WaitScope::All => {
                        let _timer = crate::phase::REPLICA_AUTH_WAIT_ALL.timer();
                        tokio::time::timeout(*REVOKE_WAIT, journal.wait_applied(&cursor))
                            .await
                            .is_ok_and(|result| result.is_ok())
                    }
                };
                drop(ack_timer);
                if !applied && !wait.strict {
                    crate::phase::REPLICA_POST_WAIT_TIMEOUT.record(Duration::ZERO);
                }
                // H2：取り消し・利用者の変更が複製に届かないまま成功を返さない
                if !applied && wait.strict {
                    return unavailable().into_response();
                }
            }
        } else if journal.ack_sync && !session_only
            && (initializing || seq_before != Some(cursor.seq)) {
            let applied = if owner_session && !initializing {
                journal.wait_owner_session(&cursor).await
            } else if let Some(scope) = relationship.filter(|_| !initializing) {
                if scope.changed() {
                    journal.wait_applied_scope(&cursor, Some(scope), true).await
                } else {
                    // Pending/rejected/cancelled requests only changed owner SQL.
                    // Their lists always use the owner, even in seq mode.
                    Ok(())
                }
            } else {
                journal.wait_applied(&cursor).await
            };
            if applied.is_err() {
                return unavailable().into_response();
            }
        }
        // 差分を出さなかった書き込み（申請だけの友達申請など）は受け口の読みに出ないので保留しない
        if let Some(hold) = n1_hold
            && seq_before != Some(cursor.seq)
        {
            super::n1::hold_response(handled, hold).await;
        }
        response
            .headers_mut()
            .insert("x-isureal-state-epoch", cursor.epoch.parse().unwrap());
        response
            .headers_mut()
            .insert("x-isureal-state-seq", cursor.seq.into());
    }
    response
}
