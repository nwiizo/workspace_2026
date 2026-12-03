    use super::*;

    #[test]
    fn summary_counts_posters_without_a_feed() {
        let mut window = WindowTrace { region: "europe".into(), ..Default::default() };
        window.users.insert(
            "a".into(),
            UserTrace { posted: Some(Instant::now()), first_feed_ms: Some(120), feeds: 2, min_items: Some(3), max_fresh: 1, saw_own: false },
        );
        window.users.insert("b".into(), UserTrace { posted: Some(Instant::now()), ..Default::default() });
        window.users.insert(
            "c".into(),
            UserTrace { posted: Some(Instant::now()), first_feed_ms: Some(900), feeds: 1, min_items: Some(0), max_fresh: 0, saw_own: true },
        );
        let line = summary("w1", &window);
        assert!(line.contains("posted=3 fed=2 no_feed=1"), "{line}");
        assert!(line.contains("first_feed_ms_p50=120 p90=120 max=900"), "{line}");
        assert!(line.contains("empty_feed=1 no_fresh=1 saw_own=1"), "{line}");
    }

    #[test]
    fn user_lines_list_events_after_the_window_opened() {
        let opened = Instant::now();
        let mut window = WindowTrace { region: "europe".into(), opened: Some(opened), ..Default::default() };
        window.users.insert("u".into(), UserTrace { posted: Some(opened), ..Default::default() });
        window.users.insert("idle".into(), UserTrace::default());
        let mut events = HashMap::new();
        events.insert(
            "u".to_owned(),
            VecDeque::from([
                Event { at: opened, action: "create_post", status: 201, items: None },
                Event { at: opened, action: "ff", status: 0, items: Some((3, 1)) },
            ]),
        );
        let lines = user_lines("w1", &window, &events);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("user=u post_ms=0 ev=0:create_post:201,0:ff:3/1"), "{}", lines[0]);
    }
