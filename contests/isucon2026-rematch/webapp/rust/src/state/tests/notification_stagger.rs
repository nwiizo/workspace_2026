use super::*;
use crate::session_record::Session;
use crate::context::HandlerContext;
use crate::notification_api::get_notifications_handler;
use axum::{Extension, extract::State};
use chrono::TimeDelta;
use http_body_util::BodyExt;
use std::time::Duration;

const REGIONS: [&str; 3] = ["asia", "europe", "america"];
const DELAYS: [i64; 3] = [700, 900, 1100];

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

fn open(state: &OwnerState, region: &str, starts_at: DateTime<Utc>) -> PostingWindow {
    let window = window(region, starts_at);
    state.set_window_notifications(&window.id, vec![(region.to_owned(), window.id.clone())]);
    state.set_active_window(window.clone());
    window
}

fn old_windows(state: &OwnerState) {
    let now = Utc::now();
    for (index, region) in REGIONS.iter().enumerate() {
        open(
            state,
            region,
            now - TimeDelta::seconds(12 - index as i64 * 3),
        );
    }
}

async fn subscribe(state: &OwnerState, region: &str) -> Body {
    let context = Arc::new(HandlerContext {
        db: state.db.clone(),
        config: crate::config::config_from_env(),
        ip_bans: crate::ip_ban_store::IpBanList::default(),
        window_version: state.subscribe_windows(),
    });
    let session = Session {
        user_id: region.to_owned(),
        region: region.to_owned(),
        token: String::new(),
        token_hash: String::new(),
        created_at: Utc::now(),
    };
    let body = get_notifications_handler(State(context), Extension(session))
        .await
        .unwrap()
        .into_body();
    // Docker's PG clock can lead the host clock. Production windows use the DB
    // clock too; this fixture publishes windows directly with the host clock,
    // so first ensure that its next window is newer than the SSE connection.
    let db_now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&state.db)
        .await
        .unwrap();
    if let Ok(ahead) = (db_now - Utc::now()).to_std() {
        assert!(ahead < Duration::from_secs(3), "test clocks differ too far");
        tokio::time::sleep(ahead + Duration::from_millis(20)).await;
    }
    body
}

fn assert_event(bytes: &[u8], expected: &PostingWindow) {
    let text = std::str::from_utf8(bytes).unwrap();
    assert_eq!(text.matches("data: ").count(), 1, "{text}");
    let value: serde_json::Value =
        serde_json::from_str(text.trim().strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(value["id"], expected.id);
    assert_eq!(value["postingWindowId"], expected.id);
    assert_eq!(value["region"], expected.region);
    let created: DateTime<Utc> = value["createdAt"].as_str().unwrap().parse().unwrap();
    assert_eq!(created, expected.starts_at);
}

#[tokio::test]
#[ignore = "requires STAGGER_TEST_DATABASE_URL; run alone (global owner and settings)"]
async fn leading_region_waits_for_commits_and_preserves_sse_boundaries() {
    // The real handler only needs PG's clock: the owner serves users/windows just
    // as after an admin transaction commits. No production database is used.
    let db = PgPoolOptions::new()
        .max_connections(2)
        .connect(&std::env::var("STAGGER_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    // SAFETY: this ignored scenario runs alone in a dedicated process.
    unsafe {
        std::env::set_var("ISUREAL_NOTIFY_MEMORY_ONLY", "1");
        std::env::set_var("ISUREAL_FINAL_STAGGER_MS", "2500");
        std::env::set_var("ISUREAL_FINAL_STAGGER_GRACE_MS", "300");
        for (region, delay) in REGIONS.iter().zip(DELAYS) {
            std::env::set_var(
                format!("ISUREAL_FINAL_STAGGER_{}_MS", region.to_uppercase()),
                delay.to_string(),
            );
        }
    }
    let mut inner = Inner::default();
    for region in REGIONS {
        inner.users.insert(
            region.to_owned(),
            Arc::new(User {
                id: region.to_owned(),
                region: region.to_owned(),
                status: "active".to_owned(),
                ..User::default()
            }),
        );
    }
    let state = Arc::new(OwnerState::from_inner(db, inner));
    assert!(OWNER.set(state.clone()).is_ok());

    // Each of the three regions may commit first. Its peers still have old
    // windows, then commit separately while the first SSE waits.
    for (index, leading) in REGIONS.iter().enumerate() {
        old_windows(&state);
        let mut body = Box::pin(subscribe(&state, leading).await.collect());
        assert!(futures_util::poll!(body.as_mut()).is_pending());
        tokio::time::sleep(Duration::from_millis(2)).await;
        let opened = open(&state, leading, Utc::now());
        assert!(
            futures_util::poll!(body.as_mut()).is_pending(),
            "{leading} sent before the other regions committed"
        );
        for peer in REGIONS.into_iter().filter(|region| region != leading) {
            tokio::time::sleep(Duration::from_millis(80)).await;
            open(&state, peer, Utc::now());
            assert!(
                futures_util::poll!(body.as_mut()).is_pending(),
                "early after {peer} commit"
            );
        }
        let bytes = tokio::time::timeout(Duration::from_secs(2), body)
            .await
            .unwrap()
            .unwrap()
            .to_bytes();
        assert_event(&bytes, &opened);
        let elapsed = (Utc::now() - opened.starts_at).num_milliseconds();
        assert!(elapsed >= DELAYS[index], "{leading}: {elapsed}ms");
        assert!(
            elapsed < DELAYS[index] + 300,
            "{leading}: unexpected extra wait {elapsed}ms"
        );
    }

    // Ordinary region openings three seconds apart are not staggered.
    old_windows(&state);
    open(&state, "america", Utc::now() - TimeDelta::seconds(3));
    let mut body = Box::pin(subscribe(&state, "asia").await.collect());
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    tokio::time::sleep(Duration::from_millis(2)).await;
    let opened = open(&state, "asia", Utc::now());
    let bytes = tokio::time::timeout(Duration::from_millis(100), body)
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    assert_event(&bytes, &opened);

    // No peer arrives: the recognition grace is bounded, not the full delay.
    old_windows(&state);
    let mut body = Box::pin(subscribe(&state, "asia").await.collect());
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    tokio::time::sleep(Duration::from_millis(2)).await;
    let opened = open(&state, "asia", Utc::now());
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    let bytes = tokio::time::timeout(Duration::from_millis(500), body)
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    assert_event(&bytes, &opened);
    assert!((Utc::now() - opened.starts_at).num_milliseconds() >= 300);

    // Initialization removes the windows while the SSE is waiting. The old
    // notification must never escape; dropping the body cancels its wait.
    old_windows(&state);
    let mut body = Box::pin(subscribe(&state, "asia").await.collect());
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    tokio::time::sleep(Duration::from_millis(2)).await;
    open(&state, "asia", Utc::now());
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    state.inner.write().unwrap().windows.clear();
    state.window_version.send_modify(|version| *version += 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(400), body.as_mut())
            .await
            .is_err()
    );
    drop(body);

    // A replacement window during a full stagger invalidates the old event.
    old_windows(&state);
    let mut body = Box::pin(subscribe(&state, "asia").await.collect());
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    tokio::time::sleep(Duration::from_millis(2)).await;
    let now = Utc::now();
    for region in REGIONS {
        open(&state, region, now);
    }
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let replacement = open(&state, "asia", Utc::now());
    let bytes = tokio::time::timeout(Duration::from_secs(2), body)
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    assert_event(&bytes, &replacement);

    // Recipient deletion while delayed must still close without sending data.
    old_windows(&state);
    let mut body = Box::pin(subscribe(&state, "asia").await.collect());
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    tokio::time::sleep(Duration::from_millis(2)).await;
    let now = Utc::now();
    for region in REGIONS {
        open(&state, region, now);
    }
    assert!(futures_util::poll!(body.as_mut()).is_pending());
    Arc::make_mut(state.inner.write().unwrap().users.get_mut("asia").unwrap()).status =
        "deleted".to_owned();
    let bytes = tokio::time::timeout(Duration::from_secs(2), body)
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    assert!(
        bytes.is_empty(),
        "deleted recipient received a notification"
    );
}
