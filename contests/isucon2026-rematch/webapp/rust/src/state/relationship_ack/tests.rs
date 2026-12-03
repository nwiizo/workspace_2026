    use super::*;
    use crate::state::add_edge;
    use std::sync::Arc;
    use crate::user::User;

    fn graph() -> Inner {
        let mut inner = Inner::default();
        for (id, region) in [
            ("a", "asia"),
            ("b", "asia"),
            ("c", "asia"),
            ("d", "europe"),
            ("e", "america"),
        ] {
            inner.users.insert(
                id.to_owned(),
                Arc::new(User {
                    id: id.to_owned(),
                    region: region.to_owned(),
                    status: "active".to_owned(),
                    ..User::default()
                }),
            );
        }
        add_edge(&mut inner.friends, "a", "c");
        add_edge(&mut inner.friends, "c", "d");
        add_edge(&mut inner.friends, "d", "e");
        inner
    }

    #[test]
    fn relationship_ack_includes_two_hop_readers_and_unknown_users() {
        let mut inner = graph();
        let ack = scope(&inner, "a", "b");
        assert!(
            ack.needs(Some("europe")),
            "d observes three-edge recommendation scores"
        );
        assert!(
            !ack.needs(Some("america")),
            "e is beyond the affected readers"
        );
        assert!(ack.needs(Some("asia")));
        assert!(ack.needs(Some("unclassified")));
        inner.users.remove("d");
        assert!(
            scope(&inner, "a", "b").all(),
            "missing user must not shrink the audience"
        );
    }

    #[test]
    fn relationship_ack_covers_both_endpoints_and_region_moves() {
        let mut inner = graph();
        inner.friends.clear();
        assert!(!scope(&inner, "a", "b").needs(Some("europe")));
        Arc::make_mut(inner.users.get_mut("b").unwrap()).region = "america".to_owned();
        assert!(scope(&inner, "a", "b").needs(Some("america")));
        Arc::make_mut(inner.users.get_mut("a").unwrap()).region = "unknown".to_owned();
        assert!(scope(&inner, "a", "b").all());
    }

    #[tokio::test]
    async fn relationship_ack_two_hop_reader_observes_real_recommendation_change() {
        use crate::post_model::{Post, PostLocation, PostWithAuthor};
        use crate::state::OwnerState;
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
            .unwrap();
        let state = OwnerState::from_inner(db, graph());
        let author = state.user("b").unwrap();
        let now = chrono::Utc::now();
        let post = PostWithAuthor {
            author,
            post: Post {
                id: "p".to_owned(),
                author_id: "b".to_owned(),
                posting_window_id: "w".to_owned(),
                image_id: "i".to_owned(),
                caption: String::new(),
                visibility: "public".to_owned(),
                post_location: PostLocation::default(),
                posted_at: now,
                on_time_deadline: now,
                window_ended_at: None,
            },
        };
        let score = |viewer| {
            state.recommendation_scores(&state.viewer_context(viewer, true).unwrap(), &[&post])["p"]
        };
        assert_eq!((score("d"), score("e")), (0, 0));
        add_edge(&mut state.inner.write().unwrap().friends, "a", "b");
        assert_eq!((score("d"), score("e")), (1, 0));
        let ack = scope(&state.inner.read().unwrap(), "a", "b");
        assert!(ack.needs(Some("europe")));
        assert!(!ack.needs(Some("america")));
    }
