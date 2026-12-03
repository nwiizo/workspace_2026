//! 複製（欧米・asia2）の本体：持ち主の差分を追い、手元の状態で読みを返し、届かない読みは持ち主へ中継する
use super::*;

impl Replica {
    pub(crate) async fn from_env(
        db: sqlx::PgPool,
        region: &str,
    ) -> anyhow::Result<Option<Arc<Self>>> {
        let Some(origin) = std::env::var("ISUREAL_STATE_REPLICA_OF")
            .ok()
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        // A1：複製の地域（`ISUREAL_STATE_REPLICA_REGION`、既定は名前）。待受が複数あるプロセス（asia2 は asia・europe・america）
        // では、その地域の待受だけを複製にする。follow は 1 プロセスに 1 本（同じ複製を返す）
        let replica_region = std::env::var("ISUREAL_STATE_REPLICA_REGION")
            .ok()
            .filter(|s| !s.is_empty());
        if replica_region.as_deref().is_some_and(|wanted| wanted != region) {
            return Ok(None);
        }
        if let Some(existing) = REPLICA.get() {
            return Ok(Some(Arc::clone(existing)));
        }
        ensure!(
            !crate::config::state_owner_wanted(),
            "state owner and replica are mutually exclusive"
        );
        ensure!(
            std::env::var("ISUREAL_STATE_REPLICAS")
                .unwrap_or_default()
                .is_empty(),
            "replica cannot configure downstream replicas"
        );
        let uri: Uri = origin.parse().context("invalid replica origin")?;
        ensure!(
            uri.scheme_str() == Some("http")
                && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
                && uri.path_and_query().is_none_or(|p| p.as_str() == "/"),
            "replica requires an HTTP origin without path or credentials"
        );
        let name = std::env::var("ISUREAL_STATE_REPLICA_ID")
            .context("replica requires ISUREAL_STATE_REPLICA_ID")?;
        ensure!(valid_replica_id(&name), "invalid replica identifier");
        let replica_region = replica_region.unwrap_or_else(|| name.clone());
        ensure!(valid_replica_id(&replica_region), "invalid replica region");
        let forward_origin =
            std::env::var("ISUREAL_STATE_FORWARD_TO").unwrap_or_else(|_| origin.clone());
        let forward_uri: Uri = forward_origin
            .parse()
            .context("invalid forwarding origin")?;
        ensure!(
            forward_uri.scheme_str() == Some("http")
                && forward_uri
                    .authority()
                    .is_some_and(|a| !a.as_str().contains('@'))
                && forward_uri
                    .path_and_query()
                    .is_none_or(|p| p.as_str() == "/"),
            "forwarding requires an HTTP origin without path or credentials"
        );
        let ban_db = db.clone();
        let state = Arc::clone(enable_replica(db).await);
        crate::regional_session::init_local(&replica_region).await?;
        let replica = Arc::new(Self {
            ip_bans: crate::ip_ban_store::IpBanList::default(),
            ban_db,
            initial_rows: Mutex::new(HashMap::new()),
            acks: Mutex::new(AckBook::default()),
            applied: tokio::sync::Notify::new(),
            progressed: tokio::sync::Notify::new(),
            apply_gate: tokio::sync::Mutex::new(()),
            follow_generation: std::sync::atomic::AtomicU64::new(0),
            follow_beat: Mutex::new(Instant::now()),
            n1_guard: super::n1::LagGuard::new(*super::n1::READ_LAG_MICROS),
            // 持ち主との内部の往復（poll・stream・ACK・中継）は小さい書き込みが多いので Nagle を切る
            http: Client::builder(TokioExecutor::new())
                .pool_max_idle_per_host(128)
                .build({
                    let mut connector = HttpConnector::new();
                    connector.set_nodelay(true);
                    connector
                }),
            origin: origin.trim_end_matches('/').to_owned(),
            forward_origin: forward_origin.trim_end_matches('/').to_owned(),
            forward_host: format!("{region}.isureal.internal").parse()?,
            name,
            region: replica_region,
            token: token_from_env()?,
            state,
            progress: progress_lock(),
            seq_reads: *SEQ_READS,
            recent_writes: Mutex::new(WriteBarriers::default()),
        });
        // A1：1 プロセスに 1 本（別の待受が先に作っていればそれを使い、follow を二重に起こさない）
        if REPLICA.set(Arc::clone(&replica)).is_err() {
            return Ok(REPLICA.get().cloned());
        }
        let worker = Arc::clone(&replica);
        // I1：取り込みは優先度を上げた専用ランタイムで（取りに行く先は持ち主の専用の待受で、中継の接続とは別のプール）
        PRIORITY.spawn(async move {
            worker.follow(0).await;
        });
        // main 依頼：follow の見張りは通常の実行系で（PRIORITY が塞がっても動く）
        let watcher = Arc::clone(&replica);
        tokio::spawn(async move {
            watcher.watch_follow().await;
        });
        if *HISTORY_ONLY && *LOCAL_SESSIONS && !crate::regional_session::local_configured() {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            if IMPORTS.set(sender).is_ok() {
                let importer = Arc::clone(&replica);
                PRIORITY.spawn(async move {
                    importer.deliver_imports(receiver).await;
                });
            }
        }
        Ok(Some(replica))
    }

    /// 延長戦 15b：手元で受けたログイン・ログアウトを、受けた順に 1 件ずつ持ち主へ届ける（失敗したら少し待って同じ件をやり直す）
    pub(super) async fn deliver_imports(
        &self,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<SessionImport>,
    ) {
        while let Some(import) = receiver.recv().await {
            // main（E448）：たまっている分をまとめて 1 回で送る（届いた順のまま）
            let mut batch = vec![import];
            while batch.len() < IMPORT_BATCH_MAX {
                match receiver.try_recv() {
                    Ok(next) => batch.push(next),
                    Err(_) => break,
                }
            }
            let Ok(body) = serde_json::to_vec(&batch) else {
                continue;
            };
            for attempt in 0..20 {
                let request = Request::builder()
                    .method(Method::POST)
                    .uri(format!("{}/_internal/session/import", self.origin))
                    .header(TOKEN_HEADER, self.token.clone())
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.clone()));
                let Ok(request) = request else {
                    break;
                };
                let started = Instant::now();
                match tokio::time::timeout(LINK_TIMEOUT, self.http.request(request)).await {
                    Ok(Ok(response)) if response.status().is_success() => {
                        crate::phase::REPLICA_SESSION_IMPORT.since(started);
                        break;
                    }
                    _ => {
                        crate::phase::REPLICA_SESSION_IMPORT_FAIL.since(started);
                        tokio::time::sleep(Duration::from_millis(50 * (attempt + 1))).await;
                    }
                }
            }
        }
    }

    /// `patient`：再接続の最初の poll（写真が来うる）。持ち主が state 全体を複製・直列化してからヘッダを返すので、
    /// ヘッダも SNAPSHOT_TIMEOUT まで待つ。通常の poll はヘッダを LINK_TIMEOUT、本体は大きければ SNAPSHOT_TIMEOUT
    pub(super) async fn poll(&self, cursor: &Cursor, noack: bool, patient: bool) -> anyhow::Result<Batch> {
        let request = Request::builder()
            .uri(format!(
                "{}/_internal/state/changes?replica={}&epoch={}&seq={}{}{}",
                self.origin,
                self.name,
                cursor.epoch,
                cursor.seq,
                if *HISTORY_ONLY && !*FULL_READS { "&scope=history" } else { "" },
                if noack { "&noack=true" } else { "" }
            ))
            .header(TOKEN_HEADER, self.token.clone())
            .body(Body::empty())?;
        fetch_batch(&self.http, request, patient).await
    }

    /// 見張り（通常の実行系）：差分が STALE_WARN_AFTER 届かなければ記録し、follow の心拍が FOLLOW_RESTART_AFTER 止まったら
    /// 世代を上げて新しい follow をこの実行系で起こす（古い follow は当てる前に世代を見て抜ける）
    pub(super) async fn watch_follow(self: Arc<Self>) {
        loop {
            tokio::time::sleep(WATCH_INTERVAL).await;
            let beat = self.follow_beat.lock().unwrap().elapsed();
            // follow が progress の書き込みを持ったまま止まっていても見張りは止まらない（try_read）
            let received = self
                .progress
                .try_read()
                .ok()
                .map(|progress| progress.received_at.map(|at| at.elapsed()));
            let stale = match received {
                Some(Some(elapsed)) => elapsed >= STALE_WARN_AFTER,
                Some(None) | None => true,
            };
            if stale && beat >= STALE_WARN_AFTER {
                crate::logger::warn(&format!(
                    "state replica stale: last batch {}, follow beat {}ms ago",
                    match received {
                        Some(Some(elapsed)) => format!("{}ms ago", elapsed.as_millis()),
                        Some(None) => "none since disconnect".to_owned(),
                        None => "unknown (progress locked)".to_owned(),
                    },
                    beat.as_millis()
                ));
            }
            if beat >= FOLLOW_RESTART_AFTER {
                let generation = self
                    .follow_generation
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    + 1;
                self.beat();
                crate::phase::REPLICA_FOLLOW_RESTART.record(Duration::ZERO);
                crate::logger::warn(&format!(
                    "state replica follow restarted on the shared runtime: generation={generation}"
                ));
                let worker = Arc::clone(&self);
                tokio::spawn(async move {
                    worker.follow(generation).await;
                });
            }
        }
    }

    pub(super) fn beat(&self) {
        *self.follow_beat.lock().unwrap() = Instant::now();
    }

    pub(super) fn current_follower(&self, generation: u64) -> bool {
        self.follow_generation
            .load(std::sync::atomic::Ordering::Acquire)
            == generation
    }

    /// 受け取り確認を ACK_PIPELINE 本まで同時に送る（埋まっていれば送らない。既定 1 本＝従来どおり）。届いた最大の位置を
    /// 覚え、follow は当てた位置と違えば次の batch のたびに送り直す（アドバイザー N2：1 回の失敗の後、更新が止まると確認が
    /// 戻らず、待つ側が上限まで待っていた）
    pub(super) fn send_ack(self: &Arc<Self>, cursor: Cursor) {
        if !self.acks.lock().unwrap().begin(&cursor, *ACK_PIPELINE) {
            return;
        }
        let Ok(request) = Request::builder()
            .uri(format!(
                "{}/_internal/state/ack?replica={}&epoch={}&seq={}",
                self.origin, self.name, cursor.epoch, cursor.seq
            ))
            .header(TOKEN_HEADER, self.token.clone())
            .body(Body::empty())
        else {
            self.acks.lock().unwrap().finish(cursor, false);
            return;
        };
        let pending = self.http.request(request);
        let this = Arc::clone(self);
        // follow と同じ実行系で（見張りが起こし直した follow は通常の実行系）
        tokio::runtime::Handle::current().spawn(async move {
            let started = Instant::now();
            let ok = matches!(
                tokio::time::timeout(LINK_TIMEOUT, pending).await,
                Ok(Ok(response)) if response.status().is_success()
            );
            if ok {
                crate::phase::REPLICA_ACK_RTT.since(started);
            } else {
                crate::phase::REPLICA_ACK_FAIL.record(Duration::ZERO);
            }
            this.acks.lock().unwrap().finish(cursor, ok);
        });
    }

    /// EA：当てた位置が target 以上（同じ世代）になるまで、cap まで待つ
    pub(super) async fn wait_applied_cursor(&self, target: &Cursor, cap: Duration) -> bool {
        let wait = async {
            loop {
                let notified = self.applied.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let progress = self.progress.read().await;
                    if progress.cursor.epoch == target.epoch && progress.cursor.seq >= target.seq {
                        return;
                    }
                }
                notified.await;
            }
        };
        tokio::time::timeout(cap, wait).await.is_ok()
    }

    pub(super) fn ack_pending(&self, applied: &Cursor) -> bool {
        self.acks.lock().unwrap().pending(applied)
    }

    /// follow と同じ実行系で poll を 1 つ出しておく（応答を待つ間も持ち主の側で待機させる）
    pub(super) fn spawn_poll(
        self: &Arc<Self>,
        cursor: Cursor,
        noack: bool,
        patient: bool,
    ) -> tokio::task::JoinHandle<anyhow::Result<Batch>> {
        let this = Arc::clone(self);
        tokio::runtime::Handle::current()
            .spawn(async move { this.poll(&cursor, noack, patient).await })
    }

    /// 延長戦 15：先読みの poll。応答を受け取ったら、当てる前に次の poll（noack）を出しておく。これで持ち主の側には
    /// いつも待機中の poll があり、変更は片道 1 回で届く（従来は「応答の片道＋次の poll の片道」の間の変更が待たされた）。
    /// 受け取り確認は当てた直後に /ack で送る。当てるのに失敗したら先読みを捨て、当てた位置から出し直す
    pub(super) async fn follow(self: Arc<Self>, generation: u64) {
        // main 依頼：切断してから最初に当てるまで（再接続の記録。成功しても従来は何も残らなかった）
        let mut disconnected: Option<Instant> = None;
        loop {
            if !self.current_follower(generation) {
                return;
            }
            self.beat();
            // B：持ち主が流す 1 本の応答で受ける（差分も印も片道で届く）。切れたら下の後始末をして張り直す
            if *STREAM {
                let err = match self.follow_stream(generation, &mut disconnected).await {
                    Ok(()) => return,
                    Err(err) => err,
                };
                self.mark_disconnected(&err, &mut disconnected).await;
                continue;
            }
            let start = self.progress.read().await.cursor.clone();
            // 起動・再接続の最初の poll は写真が来うるので待つ
            let mut inflight = self.spawn_poll(start, false, true);
            let err = loop {
                let batch = match tokio::time::timeout(POLL_TOTAL_TIMEOUT, &mut inflight).await {
                    Ok(Ok(Ok(batch))) => batch,
                    Ok(Ok(Err(err))) => break err,
                    Ok(Err(join)) => break anyhow::anyhow!("replication poll task failed: {join}"),
                    Err(_) => {
                        inflight.abort();
                        break anyhow::anyhow!("replication link timed out");
                    }
                };
                self.beat();
                inflight = self.spawn_poll(batch.cursor.clone(), true, false);
                match self.receive_batch(generation, batch, &mut disconnected).await {
                    Ok(true) => {}
                    Ok(false) => {
                        inflight.abort();
                        return;
                    }
                    Err(err) => {
                        inflight.abort();
                        break err;
                    }
                }
            };
            self.mark_disconnected(&err, &mut disconnected).await;
        }
    }

    /// 切断の後始末：鮮度を捨て、記録して少し待つ
    pub(super) async fn mark_disconnected(&self, err: &anyhow::Error, disconnected: &mut Option<Instant>) {
        {
            let mut progress = self.progress.write().await;
            progress.received_at = None;
            progress.as_of_micros = None;
            progress.synchronous_writes = false;
            crate::regional_session::suspend_local();
        }
        // Do not log payloads, tokens or user data from the stream.
        crate::logger::warn(&format!("state replica disconnected: {err}"));
        crate::phase::REPLICA_DISCONNECT.record(Duration::ZERO);
        disconnected.get_or_insert_with(Instant::now);
        self.beat();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    /// 受けた batch を当てる（poll・stream で共通）。Ok(false) は世代が古い（見張りが起こし直した）ので抜ける
    pub(super) async fn receive_batch(
        self: &Arc<Self>,
        generation: u64,
        batch: Batch,
        disconnected: &mut Option<Instant>,
    ) -> anyhow::Result<bool> {
        // 適用の間は progress の書きロックを持たない（読み手＝全要求の dispatch と B の印の待ちを止めない）。
        // 位置は適用が済んでから進めるので、読み手は「新しい位置で古い状態」を見ない（状態が先、位置が後）。
        // 位置・full_state を書くのは follow だけで、follow どうしは apply_gate で直列にする
        let _gate = self.apply_gate.lock().await;
        let (current_cursor, current_full_state) = {
            let progress = self.progress.read().await;
            (progress.cursor.clone(), progress.full_state)
        };
        if !self.current_follower(generation) {
            return Ok(false);
        }
        if let Some(at) = disconnected.take() {
            crate::logger::warn(&format!(
                "state replica reconnected after {}ms (snapshot={}, generation={generation})",
                at.elapsed().as_millis(),
                batch.snapshot.is_some()
            ));
        }
        let as_of = batch.as_of_micros;
        let blob_gc_nonce = batch.blob_gc_nonce.clone();
        let previous = (batch.cursor.epoch != current_cursor.epoch)
            .then(|| current_cursor.clone());
        let full_state = (batch.snapshot.is_some() || current_full_state) && !batch.filtered;
        let synchronous_writes = batch.synchronous_writes;
        let session_generation = match &batch.snapshot {
            Some(snapshot) => snapshot.session_generation(),
            None => self.state.session_generation(),
        };
        if crate::regional_session::local_configured() {
            batch.validate(&current_cursor)?;
            let authorization_synced = synchronous_writes
                || (batch.synchronous_user_auth
                    && *FULL_READS
                    && !self.seq_reads
                    && FRESH_WAIT.is_some()
                    && full_state);
            crate::regional_session::reconcile(session_generation.as_deref(), authorization_synced)
                .await.map_err(|_| anyhow::anyhow!("session authority generation unavailable"))?;
        }
        // アドバイザー N3：位置が進まない空の batch（long-poll の時間切れ・ACK だけの起床・stream の印）は当てない。
        // 当てると状態の write lock・画像の可否のキャッシュの破棄・window の通知が走る。鮮度だけ更新する
        if batch.snapshot.is_none() && batch.changes.is_empty() && batch.cursor == current_cursor
        {
            batch.validate(&current_cursor)?;
            let mut progress = self.progress.write().await;
            progress.received_at = Some(Instant::now());
            progress.full_state = full_state;
            progress.synchronous_writes = synchronous_writes;
            progress.blob_gc_nonce = blob_gc_nonce;
            if as_of.is_some() {
                progress.as_of_micros = as_of;
            }
            let cursor = progress.cursor.clone();
            crate::regional_session::applied(session_generation.as_deref());
            drop(progress);
            self.progressed.notify_waiters();
            if self.ack_pending(&cursor) {
                self.send_ack(cursor);
            }
            return Ok(true);
        }
        let applied = self
            .state
            .apply_replication(&current_cursor, batch);
        if let Ok(cursor) = &applied {
            if let Some(previous) = &previous {
                self.recent_writes.lock().unwrap().replace_epoch(previous, cursor);
            }
            {
                let mut progress = self.progress.write().await;
                progress.cursor = cursor.clone();
                progress.received_at = Some(Instant::now());
                progress.full_state = full_state;
                progress.synchronous_writes = synchronous_writes;
                progress.blob_gc_nonce = blob_gc_nonce;
                crate::regional_session::applied(session_generation.as_deref());
                if as_of.is_some() {
                    progress.as_of_micros = as_of;
                }
            }
        }
        self.applied.notify_waiters();
        self.progressed.notify_waiters();
        self.beat();
        // 位置が進んだら（絞って中身が空でも）受け取り確認を送る。届いていなければ次の batch でも送り直す
        let cursor = applied?;
        if self.ack_pending(&cursor) {
            self.send_ack(cursor);
        }
        Ok(true)
    }

    /// B：持ち主の /_internal/state/stream を 1 本開き、流れてくる batch を順に当てる。印（空の batch）は数 ms ごとに
    /// 来るので、LINK_TIMEOUT 何も届かなければ切れたとみなす（最初の 1 つは写真が来うるので SNAPSHOT_TIMEOUT）。
    /// Ok(()) は世代が古くなって抜けたとき
    pub(super) async fn follow_stream(
        self: &Arc<Self>,
        generation: u64,
        disconnected: &mut Option<Instant>,
    ) -> anyhow::Result<()> {
        use futures_util::StreamExt;
        let start = self.progress.read().await.cursor.clone();
        let request = Request::builder()
            .uri(format!(
                "{}/_internal/state/stream?replica={}&epoch={}&seq={}{}",
                self.origin,
                self.name,
                start.epoch,
                start.seq,
                if *HISTORY_ONLY && !*FULL_READS { "&scope=history" } else { "" },
            ))
            .header(TOKEN_HEADER, self.token.clone())
            .body(Body::empty())?;
        let response = tokio::time::timeout(SNAPSHOT_TIMEOUT, self.http.request(request))
            .await
            .map_err(|_| anyhow::anyhow!("replication stream timed out (head)"))?
            .context("replication transport failed")?;
        ensure!(
            response.status().is_success(),
            "replication stream failed: {}",
            response.status()
        );
        let mut body = Body::new(response.into_body()).into_data_stream();
        let mut frames = FrameReader::default();
        let mut idle = SNAPSHOT_TIMEOUT;
        loop {
            while let Some(frame) = frames.next_frame()? {
                let batch = parse_batch(frame).await?;
                self.beat();
                if let Some(as_of) = batch.as_of_micros {
                    let now = chrono::Utc::now().timestamp_micros();
                    let lag = now.saturating_sub(as_of);
                    crate::phase::REPLICA_MARK_LAG
                        .record(Duration::from_micros(u64::try_from(lag).unwrap_or(0)));
                    // N1′：割れた印が当たって見える前に D を止める
                    self.n1_guard.observe(now, as_of);
                }
                let applying = Instant::now();
                let received = self.receive_batch(generation, batch, disconnected).await?;
                crate::phase::REPLICA_MARK_APPLY.since(applying);
                if !received {
                    return Ok(());
                }
                idle = LINK_TIMEOUT;
            }
            let chunk = tokio::time::timeout(idle, body.next())
                .await
                .map_err(|_| anyhow::anyhow!("replication stream timed out (idle {idle:?})"))?
                .ok_or_else(|| anyhow::anyhow!("replication stream ended"))?
                .context("replication stream failed")?;
            // 大きいフレーム（写真）の途中でも、届き続ける限り（各 chunk が LINK_TIMEOUT 以内なら）待つ
            frames.push(&chunk)?;
        }
    }

    /// 延長戦 15a：初期の投稿の画像を手元の PG18 から返す。返すのは次の全部を満たすときだけで、それ以外（失敗・不明）は
    /// None を返して持ち主へ中継する（403 と guard が読む失敗ログは asia1 の従来の経路に任せる）。
    /// - 手元の初期データで、その画像が削除されていない投稿の画像である
    /// - その投稿が複製の gone_posts に無い（走行中の削除。期間外も含むので返さない側に倒れる）
    /// - 作者が有効（複製の利用者）で、署名が正しく、期限内
    /// - E504：投稿の画像でなければ、初期データの現在の RealMoji の画像で、走行中も見える（`initial_realmoji`）
    /// - N2b：どちらでもなければ、複製の状態で有効な利用者の現在のプロフィール画像で、本体が pack にある
    /// - 接続元が IP BAN されていない（正の DB の一覧）
    pub(super) async fn local_initial_image(
        &self,
        path: &str,
        query: Option<String>,
        ip: String,
    ) -> Option<Response> {
        let db = crate::db::history_db_opt()?;
        let image_id = path.strip_prefix("/api/images/")?;
        crate::image_pack::canonical_uuid(image_id)?;
        let (exp, sig) = signed_image_query(query.as_deref())?;
        if self.ip_bans.banned(&self.ban_db, &ip).await.ok()? {
            return None;
        }
        let row = self.initial_image_row(db, image_id).await?;
        // N2b：走行中に投稿した作者（changed_in_run）でも、初期の投稿の可否は「削除されていない」だけで決まる。
        // 削除は持ち主の読み直しが投稿の差分（gone）を件数の差分（run_authors）より先に出すので、gone_posts を見れば
        // 作者ごと中継していたときと同じ早さで外れる（E465 で欧米の画像の中継の約 8 割が初期の画像＝毎日投稿する作者）
        let (owner_id, secret_key_hash) = match &*row {
            InitialImageRow::Post { post_id, author_id } => {
                if self.state.is_gone_post(post_id) {
                    return None;
                }
                let author = self.state.user(author_id)?;
                (Some(author_id.clone()), author.secret_key_hash)
            }
            InitialImageRow::Realmoji {
                post_id,
                reactor_id,
                author_id,
            } => match self.initial_realmoji(post_id, reactor_id, author_id, image_id) {
                InitialRealmoji::Visible {
                    reactor_id,
                    secret_key_hash,
                } => (Some(reactor_id), secret_key_hash),
                InitialRealmoji::Hidden => return None,
            },
            // N2b：初期のプロフィール画像（有効な利用者の現在のプロフィール画像、持ち主の image_api のメモリの経路と
            // 同じ条件）。本体は pack にあるときだけ返す
            InitialImageRow::Neither => (None, self.state.visible_profile_image(image_id)?),
        };
        let key = crate::image_signature::image_signing_key_bytes(&secret_key_hash).ok()?;
        let expected = crate::image_signature::image_signature_for_verify(&key, image_id, exp);
        if !bool::from(sig.as_slice().ct_eq(&expected)) {
            return None;
        }
        // 延長戦 15：手元に pack（欧米の PG18 から作った初期画像の 1 ファイル）があれば、そこから読む
        let mut response = if let Some(data) = crate::image_pack::read(image_id).await {
            crate::response::blob_bytes(StatusCode::OK, "image/jpeg", data).ok()?
        } else {
            let author_id = owner_id?;
            let (media_type, data): (String, Vec<u8>) = sqlx::query_as(
                "SELECT d.media_type, o.data FROM image_directory d \
                 JOIN image_objects o ON o.id = d.id AND o.created_at = d.created_at \
                 WHERE d.id = $1 AND d.owner_user_id = $2 AND o.blob_external = false",
            )
            .bind(image_id)
            .bind(&author_id)
            .fetch_optional(db)
            .await
            .ok()??;
            crate::response::blob(StatusCode::OK, &media_type, data).ok()?
        };
        crate::phase::REPLICA_IMAGE_LOCAL.record(Duration::ZERO);
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        Some(response)
    }

    /// 手元の初期データで、画像が削除されていない投稿のものか、現在の RealMoji（差し替え・削除されていない、投稿は削除
    /// されていない、画像の所有者＝反応した人）のものかを引く。RealMoji の条件は持ち主の image_api の SQL と同じ。
    /// 初期データは走行中に書かれないので、結果を覚えて 2 回目からは SQL を省く。DB の失敗は覚えずに None（中継）
    pub(super) async fn initial_image_row(
        &self,
        db: &sqlx::PgPool,
        image_id: &str,
    ) -> Option<Arc<InitialImageRow>> {
        if let Some(row) = self.initial_rows.lock().unwrap().get(image_id) {
            return Some(row.clone());
        }
        let post: Option<(String, String)> = sqlx::query_as(
            "SELECT id, author_id FROM posts WHERE image_id = $1 AND deleted_at IS NULL LIMIT 1",
        )
        .bind(image_id)
        .fetch_optional(db)
        .await
        .ok()?;
        let row = match post {
            Some((post_id, author_id)) => InitialImageRow::Post { post_id, author_id },
            None => {
                let realmoji: Option<(String, String, String)> = sqlx::query_as(
                    "SELECT r.post_id, r.reactor_id, p.author_id FROM realmojis r \
                     JOIN posts p ON p.id = r.post_id AND p.deleted_at IS NULL \
                     JOIN image_directory d ON d.id = r.image_id AND d.owner_user_id = r.reactor_id \
                     WHERE r.image_id = $1 AND r.replaced_at IS NULL AND r.deleted_at IS NULL LIMIT 1",
                )
                .bind(image_id)
                .fetch_optional(db)
                .await
                .ok()?;
                match realmoji {
                    Some((post_id, reactor_id, author_id)) => InitialImageRow::Realmoji {
                        post_id,
                        reactor_id,
                        author_id,
                    },
                    None => InitialImageRow::Neither,
                }
            }
        };
        let row = Arc::new(row);
        let mut rows = self.initial_rows.lock().unwrap();
        if rows.len() < INITIAL_ROWS_MAX {
            rows.insert(image_id.into(), row.clone());
        }
        Some(row)
    }

    /// E504（E500 の europe1：画像の中継 6,629 件のうち初期画像 5,457 件、標本 40 件中 38 件が RealMoji の画像）：
    /// 初期データの現在の RealMoji の行が、走行中も見えるかを複製の状態で確かめる：
    /// 投稿が gone_posts に無い・投稿者と反応した人が有効・走行中に一覧を書き換えた投稿なら今の一覧にある
    pub(super) fn initial_realmoji(
        &self,
        post_id: &str,
        reactor_id: &str,
        author_id: &str,
        image_id: &str,
    ) -> InitialRealmoji {
        let visible = !self.state.is_gone_post(post_id)
            && self.state.user(author_id).is_some()
            && self
                .state
                .initial_realmoji_current(post_id, reactor_id, image_id);
        match self.state.user(reactor_id).filter(|_| visible) {
            Some(reactor) => InitialRealmoji::Visible {
                reactor_id: reactor_id.to_owned(),
                secret_key_hash: reactor.secret_key_hash,
            },
            None => InitialRealmoji::Hidden,
        }
    }

    /// N2：走行中の新しい画像を、手元の写しから返す。返すのは次の全部を満たすときだけで、それ以外は None を返して
    /// 持ち主へ中継する（403 と guard が読む失敗ログは asia1 の従来の経路に任せる）。
    /// - 写しがある（前に持ち主が 200 で返した本体。本体は作成後に変わらない）
    /// - 複製の状態で、削除されていない投稿の画像か、有効な利用者の現在のプロフィール画像（持ち主の image_api の
    ///   メモリの経路と同じ条件。投稿の削除・退会・プロフィール画像の変更は差分で状態から外れ、ここで中継へ倒れる）
    /// - 署名が正しく期限内、接続元が IP BAN されていない
    pub(super) async fn local_recent_image(
        &self,
        image_id: &str,
        query: Option<&str>,
        ip: &str,
    ) -> Option<Response> {
        let data = RECENT_IMAGES.lock().unwrap().get(image_id)?;
        let (exp, sig) = signed_image_query(query)?;
        let secret_key_hash = self.visible_image_key(image_id)?;
        if self.ip_bans.banned(&self.ban_db, ip).await.ok()? {
            return None;
        }
        let key = crate::image_signature::image_signing_key_bytes(&secret_key_hash).ok()?;
        let expected = crate::image_signature::image_signature_for_verify(&key, image_id, exp);
        if !bool::from(sig.as_slice().ct_eq(&expected)) {
            return None;
        }
        let mut response =
            crate::response::blob_bytes(StatusCode::OK, RECENT_IMAGE_TYPE, data).ok()?;
        crate::phase::REPLICA_IMAGE_RECENT.record(Duration::ZERO);
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        Some(response)
    }

    /// 複製の状態で見える画像（現在の投稿・プロフィール画像）なら作者の secret_key_hash
    pub(super) fn visible_image_key(&self, image_id: &str) -> Option<String> {
        self.state
            .visible_post_image(image_id)
            .or_else(|| self.state.visible_profile_image(image_id))
    }

    /// N2：持ち主が 200 で返した新しい画像の本体を覚える（写しが有効で、手元の判定で後から返せる画像だけ）。
    /// 本体は中継の応答から一度読み切り、同じ内容で返す
    pub(super) async fn remember_relayed_image(&self, image_id: &str, response: Response) -> Response {
        let cap = RECENT_IMAGES.lock().unwrap().cap();
        let len = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<usize>().ok());
        let rememberable = response.status() == StatusCode::OK
            && response
                .headers()
                .get(header::CONTENT_TYPE)
                .map(HeaderValue::as_bytes)
                == Some(RECENT_IMAGE_TYPE.as_bytes())
            && len.is_some_and(|len| len > 0 && len <= cap.min(RECENT_IMAGE_MAX_BYTES))
            && self.visible_image_key(image_id).is_some();
        let (Some(len), true) = (len, rememberable) else {
            return response;
        };
        let (parts, body) = response.into_parts();
        let Ok(data) = to_bytes(body, len).await else {
            return unavailable().into_response();
        };
        // 中継の受信の領域を共有しない（容量の勘定を本体の大きさに合わせる）
        RECENT_IMAGES
            .lock()
            .unwrap()
            .insert(image_id, bytes::Bytes::copy_from_slice(&data));
        crate::phase::REPLICA_IMAGE_REMEMBER.record(Duration::ZERO);
        Response::from_parts(parts, Body::from(data))
    }

    /// この要求を手元で返せる鮮度か。B（FRESH_WAIT）が有効なら到着時刻以降の印を待ち、無効なら
    /// 最後に差分を受けてから `fallback` 以内か
    ///
    /// `mark` が false（履歴の経路：画像 GET・Memories・export）は B の印を待たず、従来の `fallback` の判定にする。
    /// E651：履歴の巡回は 1 件ずつ順に進むので、印の待ち（平均 57ms）で回数が約 7 割減った
    pub(super) async fn fresh_for(&self, arrived_micros: i64, fallback: Duration, mark: bool) -> bool {
        if self.seq_reads {
            return self.progress.read().await.seq_read_ready();
        }
        // B：到着時刻以降の印を、上限まで待つ
        if let Some(wait) = FRESH_WAIT.filter(|_| mark) {
            let started = Instant::now();
            loop {
                // 登録してから読む（読みと待ちの間の更新を取りこぼさない）。印は数 ms ごとに来るので起床は十分に速い
                let notified = self.progressed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let progress = self.progress.read().await;
                // 印を当てる側（observe → 当てる）より後に読む：割れた印が見えるなら D はもう 0
                let lag = self.n1_guard.lag_at(chrono::Utc::now().timestamp_micros());
                let marked = (!*FULL_READS || progress.full_state)
                    && marked_after(progress.as_of_micros, arrived_micros, *FRESH_AHEAD_MICROS, lag);
                drop(progress);
                let remaining = wait.saturating_sub(started.elapsed());
                if marked || remaining.is_zero() {
                    crate::phase::REPLICA_FRESH_WAIT.since(started);
                    return marked;
                }
                let _ = tokio::time::timeout(remaining, notified).await;
            }
        }
        self.progress
            .read()
            .await
            .received_at
            .is_some_and(|time| time.elapsed() < fallback)
    }

    /// token の利用者のセッションが複製に届くまで、上限まで待つ（届いていれば即座に返る。token が無ければ待たない）
    pub(super) async fn wait_for_session(&self, headers: &HeaderMap, cap: Duration) {
        let Some(token) = session_key(headers)
            .and_then(|key| key.strip_prefix("Bearer ").map(str::to_owned))
        else {
            return;
        };
        let hash = hex::encode(sha2::Sha256::digest(token.as_bytes()));
        let deadline = Instant::now() + cap;
        while self.known_session(&hash).is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// 延長戦 14：Memories・export を手元の初期データで返してよいか。走行中に投稿の作成・削除があった利用者は、
    /// 初期データと食い違うので持ち主へ中継する（token が未着のときも中継）
    pub(super) fn history_allowed(&self, headers: &HeaderMap) -> bool {
        let Some(token) = session_key(headers).and_then(|key| {
            key.strip_prefix("Bearer ").map(str::to_owned)
        }) else {
            return false;
        };
        let hash = hex::encode(sha2::Sha256::digest(token.as_bytes()));
        // E420：持ち主は、取り消し（ログアウトなど）では利用者の地域の複製だけを待つ。そのため複製が地域内で返すのは、
        // 自分の地域（複製の名前）の利用者だけにする。ほかの地域の利用者の token は持ち主へ中継する
        // 走行中に変わった作者の扱いはハンドラで行う（Memories は期間が走行の日付と重なるときだけ、export は常に中継）
        self.known_session(&hash)
            .is_some_and(|session| session.region == self.region)
    }

    /// C3：このセッションの最近の書き込みを適用済み（または記録無し）なら true（地域内で返せる）。未適用なら false（owner へ中継）。
    /// 既知の token でなければ false（新しい login の session が未着のときに 401 を返さない）
    pub(super) fn caught_up_for(&self, headers: &HeaderMap, applied: &Cursor) -> bool {
        if self.seq_reads {
            let Some(key) = self.user_write_key(headers) else {
                return false;
            };
            return self.recent_writes.lock().unwrap().allows(&key, applied);
        }
        let Some(key) = session_key(headers) else {
            return true;
        };
        let mut user_key = None;
        if let Some(token) = key.strip_prefix("Bearer ") {
            let hash = hex::encode(sha2::Sha256::digest(token.as_bytes()));
            let Some(session) = self.known_session(&hash) else {
                return false;
            };
            user_key = Some(edge_user_key(&session.user_id));
        }
        let mut writes = self.recent_writes.lock().unwrap();
        // E734/E735：受け口の投稿は利用者ごとにも覚える（ログインし直した token でも、その投稿を当てるまで中継する）
        if let Some(user_key) = user_key
            && !writes.allows(&user_key, applied)
        {
            return false;
        }
        writes.allows(&key, applied)
    }

    /// E734/E735：受け口（edge_post）が持ち主へ渡した書き込みの成功応答の位置を、proxy と同じく覚える。
    /// 受け口は proxy を通らないので、覚えないと複製が投稿を当てる前に同じ利用者の Memories を手元の初期データで返す
    pub(super) fn remember_edge_write(&self, request: &HeaderMap, response: &HeaderMap) {
        let Some(cursor) = response_cursor(response) else {
            return;
        };
        let mut keys = Vec::with_capacity(2);
        if self.seq_reads {
            keys.extend(self.user_write_key(request));
        } else if let Some(key) = session_key(request) {
            if let Some(token) = key.strip_prefix("Bearer ") {
                let hash = hex::encode(sha2::Sha256::digest(token.as_bytes()));
                if let Some(session) = self.known_session(&hash) {
                    keys.push(edge_user_key(&session.user_id));
                }
            }
            keys.push(key);
        }
        if keys.is_empty() {
            return;
        }
        let mut writes = self.recent_writes.lock().unwrap();
        for key in keys {
            writes.remember(key, Some(cursor.clone()));
        }
        crate::phase::REPLICA_EDGE_REMEMBER.record(Duration::ZERO);
    }

    pub(super) fn user_write_key(&self, headers: &HeaderMap) -> Option<String> {
        let key = session_key(headers)?;
        let token = key.strip_prefix("Bearer ")?;
        let hash = hex::encode(sha2::Sha256::digest(token.as_bytes()));
        self.known_session(&hash).map(|session| session.user_id)
    }

    pub(super) fn known_session(&self, hash: &str) -> Option<crate::session::Session> {
        match crate::regional_session::local_session(&self.state, hash) {
            Some(result) => result.ok().flatten(),
            None if self.state.session_generation().is_some() => {
                // With regional authorities, copied EU/US tokens are not the
                // authority, even when their user has moved to Asia. EU/US
                // processes missing their authority log must relay every token.
                self.state.session(hash).filter(|session| self.region == "asia"
                    && self.state.session_authority(&session.user_id).as_deref() == Some("asia"))
            }
            None => self.state.session(hash),
        }
    }

    pub(super) async fn proxy(&self, mut request: Request) -> Result<Response, Error> {
        let bounded_fallback = local_read(request.method(), request.uri().path());
        let writing = !matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS);
        let key = if !writing {
            None
        } else if self.seq_reads {
            self.user_write_key(request.headers())
        } else {
            session_key(request.headers())
        };
        let path = request.uri().path_and_query().map_or("/", |p| p.as_str());
        *request.uri_mut() = format!("{}{path}", self.forward_origin)
            .parse()
            .map_err(|_| unavailable())?;
        // Only service-to-service replication uses the token. Never trust a public
        // caller's copy of it, and never forward hop-by-hop headers to another hop.
        request.headers_mut().remove(TOKEN_HEADER);
        strip_hop_headers(request.headers_mut());
        request
            .headers_mut()
            .insert(header::HOST, self.forward_host.clone());
        let pending = self.http.request(request);
        // A lost owner must also terminate the fallback for normally local GETs.
        // Uploads, exports and writes may legitimately outlast the link timeout.
        let response = if bounded_fallback {
            tokio::time::timeout(LINK_TIMEOUT, pending)
                .await
                .map_err(|_| unavailable())?
        } else {
            pending.await
        }
        .map_err(|_| unavailable())?;
        let (mut parts, body) = response.into_parts();
        strip_hop_headers(&mut parts.headers);
        parts
            .headers
            .insert("x-isureal-read", HeaderValue::from_static("owner"));
        if let Some(key) = key
            && parts.status.is_success()
        {
            let cursor = response_cursor(&parts.headers);
            self.recent_writes.lock().unwrap().remember(key, cursor);
        }
        Ok(Response::from_parts(parts, Body::new(body)))
    }
}
