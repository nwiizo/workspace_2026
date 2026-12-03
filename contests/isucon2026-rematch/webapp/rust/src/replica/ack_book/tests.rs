    use super::*;

    fn cursor(epoch: &str, seq: u64) -> Cursor {
        Cursor {
            epoch: epoch.to_owned(),
            seq,
        }
    }

    #[test]
    fn limit_one_sends_one_at_a_time_like_before() {
        let mut book = AckBook::default();
        assert!(book.begin(&cursor("e", 1), 1));
        // 送信中は次の位置も送らない（従来の ack_inflight と同じ）
        assert!(!book.begin(&cursor("e", 2), 1));
        book.finish(cursor("e", 1), true);
        assert!(!book.pending(&cursor("e", 1)));
        assert!(book.pending(&cursor("e", 2)));
        assert!(book.begin(&cursor("e", 2), 1));
    }

    #[test]
    fn pipelined_acks_do_not_wait_for_the_previous_round_trip() {
        let mut book = AckBook::default();
        assert!(book.begin(&cursor("e", 1), 4));
        assert!(book.begin(&cursor("e", 2), 4));
        assert!(book.begin(&cursor("e", 3), 4));
        assert!(book.begin(&cursor("e", 4), 4));
        // 枠が埋まれば送らない（次の batch で送る）
        assert!(!book.begin(&cursor("e", 5), 4));
        // 同じ位置は二重に送らない
        book.finish(cursor("e", 1), true);
        assert!(!book.begin(&cursor("e", 4), 4));
        assert!(book.begin(&cursor("e", 5), 4));
    }

    #[test]
    fn late_older_ack_does_not_lower_the_delivered_position() {
        let mut book = AckBook::default();
        assert!(book.begin(&cursor("e", 1), 4));
        assert!(book.begin(&cursor("e", 2), 4));
        book.finish(cursor("e", 2), true);
        book.finish(cursor("e", 1), true);
        assert!(!book.pending(&cursor("e", 2)));
    }

    #[test]
    fn failed_latest_ack_is_sent_again_on_the_next_batch() {
        let mut book = AckBook::default();
        assert!(book.begin(&cursor("e", 7), 4));
        book.finish(cursor("e", 7), false);
        assert!(book.pending(&cursor("e", 7)));
        assert!(book.begin(&cursor("e", 7), 4));
    }

    #[test]
    fn failed_older_ack_keeps_the_newer_one_in_flight() {
        let mut book = AckBook::default();
        assert!(book.begin(&cursor("e", 1), 4));
        assert!(book.begin(&cursor("e", 2), 4));
        book.finish(cursor("e", 1), false);
        // 2 は送信中なので送り直さない。2 が届けば 1 も含めて届いたことになる
        assert!(!book.begin(&cursor("e", 2), 4));
        book.finish(cursor("e", 2), true);
        assert!(!book.pending(&cursor("e", 2)));
    }

    #[test]
    fn new_epoch_replaces_the_delivered_position() {
        let mut book = AckBook::default();
        assert!(book.begin(&cursor("old", 100), 4));
        book.finish(cursor("old", 100), true);
        assert!(book.pending(&cursor("new", 0)));
        assert!(book.begin(&cursor("new", 0), 4));
        book.finish(cursor("new", 0), true);
        assert!(!book.pending(&cursor("new", 0)));
    }
