    use super::*;

    async fn state() -> OwnerState {
        let state = crate::state::replication::replica_state_for_test();
        state
            .record_registered_user(crate::user::User {
                id: "alice".to_owned(),
                username: "alice".to_owned(),
                region: "europe".to_owned(),
                status: "active".to_owned(),
                ..crate::user::User::default()
            })
            .await;
        state.mirror_session_record(Record::Login {
            user_id: "alice".to_owned(),
            token_hash: "initial".to_owned(),
            created_at: Utc::now(),
        });
        state
    }

    fn path() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("regional-session-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("sessions.log")
    }

    #[tokio::test]
    async fn pinned_authority_keeps_tokens_after_moving_and_recovers_its_route_on_restart() {
        let state = state().await;
        let path = path();
        let owner_path = path.with_extension("owner.log");
        let owner_log = SessionLog::open(owner_path.clone(), Duration::ZERO).unwrap();
        let generation = uuid::Uuid::new_v4().to_string();
        let store = Store::open(path.clone(), "europe".to_owned()).unwrap();
        store.reconcile(&generation).await.unwrap();
        store.applied(&generation);
        store
            .change(&state, &generation, "alice", "first", false)
            .await
            .unwrap();
        // Same order as PATCH /api/me: durable ownership before the DB region.
        state
            .pin_session_authority(&owner_log, "alice", "europe")
            .await
            .unwrap();
        let mut moved = state.user("alice").unwrap();
        moved.region = "america".to_owned();
        state.record_registered_user(moved.clone()).await;
        let session = store
            .lookup(&state, "first", None)
            .unwrap()
            .expect("moving keeps the token");
        assert_eq!(session.region, "america");
        assert_eq!(state.session_authority("alice").as_deref(), Some("europe"));
        state
            .pin_session_authority(&owner_log, "alice", "america")
            .await
            .unwrap();
        moved.region = "asia".to_owned();
        state.record_registered_user(moved.clone()).await;
        store
            .change(&state, &generation, "alice", "second", false)
            .await
            .unwrap();
        assert!(store.lookup(&state, "first", None).unwrap().is_none());
        assert!(store.lookup(&state, "initial", None).unwrap().is_none());
        assert_eq!(
            store
                .lookup(&state, "second", None)
                .unwrap()
                .unwrap()
                .region,
            "asia"
        );

        let restarted = crate::state::replication::replica_state_for_test();
        restarted.record_registered_user(moved).await;
        let reopened = SessionLog::open(owner_path, Duration::ZERO).unwrap();
        reopened
            .replay(|record| restarted.mirror_session_record(record))
            .unwrap();
        assert_eq!(
            restarted.session_authority("alice").as_deref(),
            Some("europe")
        );
        let store = Store::open(path.clone(), "europe".to_owned()).unwrap();
        store.applied(&generation);
        assert_eq!(
            store
                .lookup(&restarted, "second", None)
                .unwrap()
                .unwrap()
                .region,
            "asia"
        );
        store
            .change(&restarted, &generation, "alice", "second", true)
            .await
            .unwrap();
        assert!(store.lookup(&restarted, "second", None).unwrap().is_none());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn committed_login_replacement_logout_and_restart_are_authoritative_over_snapshot() {
        let state = state().await;
        let path = path();
        let generation = uuid::Uuid::new_v4().to_string();
        let store = Store::open(path.clone(), "europe".to_owned()).unwrap();
        assert!(store.lookup(&state, "initial", None).is_err());
        store.reconcile(&generation).await.unwrap();
        assert!(store.lookup(&state, "initial", None).is_err());
        store.applied(&generation);
        assert!(store.lookup(&state, "initial", None).unwrap().is_some());
        store
            .change(&state, &generation, "alice", "first", false)
            .await
            .unwrap();
        assert!(store.lookup(&state, "initial", None).unwrap().is_none());
        assert!(store.lookup(&state, "first", None).unwrap().is_some());
        store
            .change(&state, &generation, "alice", "second", false)
            .await
            .unwrap();
        // A delayed logout of first must not invalidate the later second login.
        store
            .change(&state, &generation, "alice", "first", true)
            .await
            .unwrap();
        assert!(store.lookup(&state, "first", None).unwrap().is_none());
        assert!(store.lookup(&state, "second", None).unwrap().is_some());
        drop(store);
        let store = Store::open(path.clone(), "europe".to_owned()).unwrap();
        assert!(store.lookup(&state, "second", None).is_err());
        store.reconcile(&generation).await.unwrap();
        store.applied(&generation);
        assert!(store.lookup(&state, "second", None).unwrap().is_some());
        assert!(store.lookup(&state, "initial", None).unwrap().is_none());
        store
            .change(&state, &generation, "alice", "second", true)
            .await
            .unwrap();
        drop(store);
        let store = Store::open(path.clone(), "europe".to_owned()).unwrap();
        store.reconcile(&generation).await.unwrap();
        store.applied(&generation);
        for token in ["initial", "first", "second"] {
            assert!(store.lookup(&state, token, None).unwrap().is_none());
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn initialize_resets_only_on_new_durable_generation_and_rejects_old_rpc() {
        let state = state().await;
        let path = path();
        let before = uuid::Uuid::new_v4().to_string();
        let after = uuid::Uuid::new_v4().to_string();
        let store = Store::open(path.clone(), "europe".to_owned()).unwrap();
        store.reconcile(&before).await.unwrap();
        store.applied(&before);
        store
            .change(&state, &before, "alice", "new-token", false)
            .await
            .unwrap();
        store.suspend();
        assert!(store.lookup(&state, "new-token", None).is_err());
        // A snapshot after an owner restart retains the same dataset identity.
        store.reconcile(&before).await.unwrap();
        store.applied(&before);
        assert!(store.lookup(&state, "new-token", None).unwrap().is_some());
        store.reconcile(&after).await.unwrap();
        assert!(store.lookup(&state, "initial", None).is_err());
        store.applied(&after);
        assert!(store.lookup(&state, "new-token", None).unwrap().is_none());
        assert!(store.lookup(&state, "initial", None).unwrap().is_some());
        assert!(store.lookup(&state, "initial", Some(&before)).is_err());
        assert!(
            store
                .change(&state, &before, "alice", "late", false)
                .await
                .is_err()
        );
        drop(store);
        let store = Store::open(path.clone(), "europe".to_owned()).unwrap();
        assert_eq!(store.generation(), Some(after.clone()));
        store.applied(&after);
        assert!(store.lookup(&state, "new-token", None).unwrap().is_none());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn withdrawn_users_and_stale_links_never_authenticate_or_issue_tokens() {
        let state = state().await;
        let path = path();
        let generation = uuid::Uuid::new_v4().to_string();
        let store = Store::open(path.clone(), "europe".to_owned()).unwrap();
        store.reconcile(&generation).await.unwrap();
        store.applied(&generation);
        store
            .change(&state, &generation, "alice", "current", false)
            .await
            .unwrap();
        let mut user = state.user("alice").unwrap();
        user.status = "deleted".to_owned();
        state.record_registered_user(user).await;
        assert!(store.lookup(&state, "current", None).unwrap().is_none());
        assert!(
            store
                .change(&state, &generation, "alice", "invalid", false)
                .await
                .is_err()
        );
        store.view.write().unwrap().applied_at = Some(Instant::now() - Duration::from_secs(4));
        assert!(store.lookup(&state, "current", None).is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
