    // 持ち主の無いプロセス・/proc の無い環境でも 1 行を作れる（値は出せるものだけ）
    #[test]
    fn census_line_is_built_without_an_owner() {
        let line = super::line();
        assert!(line.starts_with("memory census rss="), "{line}");
        assert!(line.contains("recent_bodies="), "{line}");
        assert!(line.contains("mi_commit=") && line.contains("inflight=") && line.contains("tasks="), "{line}");
        assert!(line.contains("history_pack="), "{line}");
        assert!(
            line.contains("threads=") && line.contains("export_free="),
            "{line}"
        );
        assert!(line.contains("state=-") || line.contains("users="), "{line}");
    }
