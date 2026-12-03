    use super::*;

    fn cursor(epoch: &str, seq: u64) -> Cursor {
        Cursor {
            epoch: epoch.to_owned(),
            seq,
        }
    }

    #[test]
    fn capacity_and_missing_metadata_fail_closed() {
        let mut writes = WriteBarriers::default();
        writes.remember_with_limit("a".to_owned(), Some(cursor("e", 10)), 1);
        writes.remember_with_limit("b".to_owned(), Some(cursor("e", 20)), 1);
        assert!(!writes.allows("b", &cursor("e", 0)));
        assert!(!writes.allows("unrecorded", &cursor("e", 100)));
        assert_eq!(writes.required.len(), 1);

        let mut writes = WriteBarriers::default();
        writes.remember("a".to_owned(), None);
        writes.remember("a".to_owned(), Some(cursor("e", 1)));
        assert!(!writes.allows("a", &cursor("e", 100)));
    }

    #[test]
    fn out_of_order_and_different_epochs_cannot_lower_a_barrier() {
        let mut writes = WriteBarriers::default();
        writes.remember("a".to_owned(), Some(cursor("e", 20)));
        writes.remember("a".to_owned(), Some(cursor("e", 10)));
        assert!(!writes.allows("a", &cursor("e", 15)));
        assert!(!writes.allows("a", &cursor("other", 100)));
        assert!(writes.allows("a", &cursor("e", 20)));
        assert!(writes.required.is_empty());

        writes.remember("a".to_owned(), Some(cursor("new", 1)));
        writes.remember("a".to_owned(), Some(cursor("old", 100)));
        assert!(!writes.allows("a", &cursor("new", 100)));
    }

    #[test]
    fn replacing_an_epoch_keeps_future_writes_and_ignores_old_responses() {
        let mut writes = WriteBarriers::default();
        writes.remember("old-user".to_owned(), Some(cursor("old", 30)));
        writes.remember("new-user".to_owned(), Some(cursor("new", 20)));
        writes.replace_epoch(&cursor("old", 25), &cursor("new", 10));
        writes.remember("old-user".to_owned(), Some(cursor("old", 30)));
        assert!(writes.allows("old-user", &cursor("new", 10)));
        assert!(!writes.allows("new-user", &cursor("new", 10)));
        assert!(writes.allows("new-user", &cursor("new", 20)));
    }
