// E867 #53725：最終日に 3 地域がほぼ同時に開くと、先に開いた地域の `refresh_windows`（自分のコミットの後・ほかの地域の
// コミットの前に DB から読んだ期間の一覧）が、後から開いた地域の「通知の表を入れた後・期間を差し替える前」に入り、
// その期間の通知の表を消していた。表が無いと SSE は 5 秒ごとの SQL まで配らない。
use super::*;
use chrono::TimeDelta;

fn window(region: &str, starts_at: DateTime<Utc>) -> PostingWindow {
    PostingWindow {
        id: uuid::Uuid::new_v4().to_string(),
        region: region.to_owned(),
        local_date: starts_at.date_naive(),
        starts_at,
        on_time_deadline: starts_at + TimeDelta::seconds(9),
        ended_at: None,
    }
}

fn state() -> OwnerState {
    let db = PgPoolOptions::new()
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    OwnerState::from_inner(db, Inner::default())
}

fn notification_id(
    state: &OwnerState,
    user: &str,
    region: &str,
    connected_at: DateTime<Utc>,
) -> Option<String> {
    state
        .notification_for(user, region, connected_at)
        .flatten()
        .map(|notification| notification.id)
}

#[tokio::test]
async fn a_refresh_loaded_before_an_opening_keeps_the_new_window_and_its_notifications() {
    let state = state();
    let now = Utc::now();
    let old = window("europe", now - TimeDelta::seconds(12));
    state.open_window(
        old.clone(),
        vec![("eu".to_owned(), "n-old".to_owned())],
        None,
    );
    // 別の地域の refresh_windows が、欧州のコミットの前に DB から読んだ一覧
    let stale: FastMap<String, PostingWindow> =
        [("europe".to_owned(), old.clone())].into_iter().collect();

    let new = window("europe", now);
    state.open_window(
        new.clone(),
        vec![("eu".to_owned(), "n-new".to_owned())],
        Some(new.local_date),
    );
    merge_loaded_windows(&mut state.inner.write().unwrap(), stale);

    let connected_at = now - TimeDelta::seconds(1);
    assert_eq!(state.active_window("europe").map(|w| w.id), Some(new.id));
    assert_eq!(
        notification_id(&state, "eu", "europe", connected_at).as_deref(),
        Some("n-new")
    );
}

#[tokio::test]
async fn split_steps_lose_the_notification_table_when_a_stale_refresh_interleaves() {
    // 従来の 3 回のロック（通知の表 → 期間）の間に古い一覧の作り直しが入った形。open_window はこの間を作らない
    let state = state();
    let now = Utc::now();
    let old = window("europe", now - TimeDelta::seconds(12));
    state.open_window(
        old.clone(),
        vec![("eu".to_owned(), "n-old".to_owned())],
        None,
    );
    let stale: FastMap<String, PostingWindow> =
        [("europe".to_owned(), old.clone())].into_iter().collect();

    let new = window("europe", now);
    state.set_window_notifications(&new.id, vec![("eu".to_owned(), "n-new".to_owned())]);
    merge_loaded_windows(&mut state.inner.write().unwrap(), stale);
    state.set_active_window(new.clone());

    // 期間は有効なのに表が無い＝メモリでは決められず（None）、SSE は SQL の確認まで配らない
    assert_eq!(state.active_window("europe").map(|w| w.id), Some(new.id));
    assert!(
        state
            .notification_for("eu", "europe", now - TimeDelta::seconds(1))
            .is_none()
    );
}

#[tokio::test]
async fn a_refresh_drops_only_ended_windows_tables() {
    let state = state();
    let now = Utc::now();
    let asia = window("asia", now - TimeDelta::seconds(3));
    let europe = window("europe", now - TimeDelta::seconds(12));
    state.open_window(
        asia.clone(),
        vec![("as".to_owned(), "n-asia".to_owned())],
        None,
    );
    state.open_window(
        europe.clone(),
        vec![("eu".to_owned(), "n-eu".to_owned())],
        None,
    );
    // europe の期間が DB で終わり、一覧に無い（読み込みは europe の開始より後）
    let mut ended = europe.clone();
    ended.ended_at = Some(now);
    let loaded: FastMap<String, PostingWindow> =
        [("asia".to_owned(), asia.clone())].into_iter().collect();
    state
        .inner
        .write()
        .unwrap()
        .windows
        .insert("europe".to_owned(), ended);
    merge_loaded_windows(&mut state.inner.write().unwrap(), loaded);

    let connected_at = now - TimeDelta::seconds(20);
    assert_eq!(
        notification_id(&state, "as", "asia", connected_at).as_deref(),
        Some("n-asia")
    );
    assert!(state.active_window("europe").is_none());
    assert!(
        !state
            .inner
            .read()
            .unwrap()
            .notifications
            .contains_key(&europe.id)
    );
}
