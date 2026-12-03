use super::*;

fn models(loaded: &Loaded, author: u128) -> Vec<serde_json::Value> {
    loaded
        .author_posts(author)
        .map(|post| serde_json::to_value(loaded.post(&post, &uuid_text(author))).unwrap())
        .collect()
}

#[test]
fn mapped_tables_match_export_interactions_and_survive_atomic_replacement() {
    let path = tests::write_temp(&tests::sample());
    let heap = Loaded::new(HistoryPack::read_mapped(&path).unwrap());
    let mapped = Loaded::read_mapped_records(&path).unwrap();
    assert_eq!(mapped.record_counts(), heap.record_counts());
    assert_eq!(models(&mapped, 42), models(&heap, 42));
    assert_eq!(mapped.author_posts(99).len(), 0);
    for (a, b) in mapped.author_posts(42).zip(heap.author_posts(42)) {
        assert_eq!(a.latitude.to_bits(), b.latitude.to_bits());
        assert_eq!(a.longitude.to_bits(), b.longitude.to_bits());
        assert_eq!(
            mapped.realmojis(a.realmojis).collect::<Vec<_>>(),
            heap.realmojis(b.realmojis).collect::<Vec<_>>()
        );
        assert_eq!(
            mapped.comments(a.comments).collect::<Vec<_>>(),
            heap.comments(b.comments).collect::<Vec<_>>()
        );
    }

    let empty = tests::write_temp(&HistoryPack::default());
    std::fs::rename(empty, &path).unwrap();
    let reopened = Loaded::read_mapped_records(&path).unwrap();
    assert_eq!(reopened.record_counts(), (0, 0, 0));
    assert_eq!(reopened.author_posts(42).len(), 0);
    // The running process keeps the verified inode; restart opens its replacement.
    assert_eq!(models(&mapped, 42), models(&heap, 42));
    std::fs::remove_file(path).unwrap();
    assert_eq!(models(&mapped, 42), models(&heap, 42));
}

#[test]
fn invalid_mapped_record_references_are_rejected_before_serving() {
    for corrupt in 0..5 {
        let mut pack = tests::sample();
        match corrupt {
            0 => pack.authors[0].posts.len = u32::MAX,
            1 => pack.posts[0].comments.len = u32::MAX,
            2 => pack.realmojis[0].reaction_type = u16::MAX,
            // Offset into the middle of the first Japanese character.
            3 => pack.posts[0].caption = Str { offset: 1, len: 1 },
            4 => {
                pack.comments[0].body = Str {
                    offset: u32::MAX,
                    len: 1,
                }
            }
            _ => unreachable!(),
        }
        let path = tests::write_temp(&pack);
        assert!(
            Loaded::read_mapped_records(&path).is_err(),
            "corrupt case {corrupt}"
        );
        std::fs::remove_file(path).unwrap();
    }
    let path = tests::write_temp(&tests::sample());
    let bytes = std::fs::read(&path).unwrap();
    for len in [0, 8, 32, bytes.len() - 1] {
        std::fs::write(&path, &bytes[..len]).unwrap();
        assert!(Loaded::read_mapped_records(&path).is_err());
    }
    std::fs::remove_file(path).unwrap();
}

fn scaled_sample() -> HistoryPack {
    // E687 counts; reproduce record storage without production user data.
    let (post_count, reaction_count, comment_count) = (618_901, 1_090_560, 529_632);
    let base = tests::sample();
    let mut pack = HistoryPack {
        symbols: base.symbols.clone(),
        strings: base.strings.clone(),
        posts: Vec::with_capacity(post_count),
        realmojis: Vec::with_capacity(reaction_count),
        comments: Vec::with_capacity(comment_count),
        ..Default::default()
    };
    for index in 0..reaction_count {
        pack.realmojis.push(RealmojiRecord {
            id: index as u128 + 1,
            ..base.realmojis[0]
        });
    }
    for index in 0..comment_count {
        pack.comments.push(CommentRecord {
            id: index as u128 + 1,
            ..base.comments[0]
        });
    }
    for index in 0..post_count {
        if index % 50 == 0 {
            pack.authors.push(AuthorRecord {
                author: (index / 50) as u128 + 42,
                posts: Span {
                    start: index as u32,
                    len: (post_count - index).min(50) as u32,
                },
            });
        }
        let span = |count| {
            let start = index * count / post_count;
            Span {
                start: start as u32,
                len: ((index + 1) * count / post_count - start) as u32,
            }
        };
        pack.posts.push(PostRecord {
            id: index as u128 + 1,
            image: index as u128 + 1_000_000,
            posted_at: index as i64,
            realmojis: span(reaction_count),
            comments: span(comment_count),
            ..base.posts[0]
        });
    }
    pack
}

fn retained_record_bytes(loaded: &Loaded) -> usize {
    loaded.pack.posts.capacity() * std::mem::size_of::<PostRecord>()
        + loaded.pack.realmojis.capacity() * std::mem::size_of::<RealmojiRecord>()
        + loaded.pack.comments.capacity() * std::mem::size_of::<CommentRecord>()
}

#[test]
#[ignore = "isolated process: HISTORY_PACK temp path, HISTORY_PACK_MMAP=1, RECORDS_MMAP=0 or 1"]
fn mapped_record_loader_honors_flag_and_reports_real_counts() {
    let path = std::path::PathBuf::from(std::env::var_os("ISUREAL_HISTORY_PACK").unwrap());
    assert!(
        path.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("isureal-mapped-record-loader-")
    );
    let sample = tests::sample();
    sample
        .write_to(std::fs::File::create(&path).unwrap())
        .unwrap();
    start_loading();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let loaded = loop {
        if let Some(loaded) = loaded() {
            break loaded;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "loader did not become ready"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    let enabled = std::env::var("ISUREAL_HISTORY_PACK_RECORDS_MMAP").as_deref() == Ok("1");
    assert_eq!(loaded.records.is_some(), enabled);
    assert_eq!(loaded.record_counts(), (4, 1, 1));
    assert_eq!(retained_record_bytes(loaded) == 0, enabled);
    assert!(census().contains("posts:4/realmojis:1/comments:1"));
    assert!(census().contains(&format!("records_mapped:{enabled}")));
    assert_eq!(models(loaded, 42), models(&Loaded::new(sample), 42));
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "manual release comparison at E687 record counts; local generated file, no DB"]
fn compare_mapped_record_storage_and_response_cost() {
    use std::hint::black_box;
    use std::time::Instant;

    let path = tests::write_temp(&scaled_sample());
    let started = Instant::now();
    let heap = Loaded::new(HistoryPack::read_mapped(&path).unwrap());
    let heap_load = started.elapsed();
    let started = Instant::now();
    let mapped = Loaded::read_mapped_records(&path).unwrap();
    let mapped_load = started.elapsed();
    assert_eq!(heap.record_counts(), mapped.record_counts());
    eprintln!(
        "mapped_records count={:?} retained_heap_bytes={} retained_mapped_bytes={} heap_load_ms={} mapped_load_ms={}",
        heap.record_counts(),
        retained_record_bytes(&heap),
        retained_record_bytes(&mapped),
        heap_load.as_millis(),
        mapped_load.as_millis()
    );
    assert_eq!(retained_record_bytes(&mapped), 0);
    let user = User {
        id: uuid_text(42),
        image_key: vec![17; 32],
        ..Default::default()
    };
    let start = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
    let render = |loaded: &Loaded, author, legacy| {
        let builder = crate::post_api::PostResponseBuilder::new(&user, 50);
        let item = |post: &PostRecord| MemoryPostResponse {
            create_post_response: builder.build_owned(loaded.post(post, &user.id)),
            realmojis: if legacy {
                loaded.pack.realmojis[post.realmojis.range()]
                    .iter()
                    .take(EMBED_LIMIT)
                    .map(|value| packed_realmoji_response(&loaded.pack, value, &user))
                    .collect()
            } else {
                loaded
                    .realmojis(post.realmojis)
                    .take(EMBED_LIMIT)
                    .map(|value| packed_realmoji_response(&loaded.pack, &value, &user))
                    .collect()
            },
            comments: if legacy {
                loaded.pack.comments[post.comments.range()]
                    .iter()
                    .take(EMBED_LIMIT)
                    .map(|value| packed_comment_response(&loaded.pack, value, &user))
                    .collect()
            } else {
                loaded
                    .comments(post.comments)
                    .take(EMBED_LIMIT)
                    .map(|value| packed_comment_response(&loaded.pack, &value, &user))
                    .collect()
            },
        };
        let posts: Vec<_> = if legacy {
            // Pre-change selection kept pointers to the decoded heap records.
            loaded.pack.posts[loaded.author_post_indices(author)]
                .iter()
                .rev()
                .filter(|post| post.date >= date_days(start) && post.date < date_days(end))
                .take(PAGE_SIZE + 1)
                .collect()
        } else {
            Vec::new()
        };
        let responses: Vec<_> = if legacy {
            posts.into_iter().take(PAGE_SIZE).map(item).collect()
        } else {
            loaded
                .select(author, start, end, None)
                .into_iter()
                .take(PAGE_SIZE)
                .map(|index| item(&loaded.post_record(index)))
                .collect()
        };
        serde_json::to_vec(&responses).unwrap()
    };
    for author in 42..74 {
        let expected = render(&heap, author, true);
        assert_eq!(expected, render(&heap, author, false));
        assert_eq!(expected, render(&mapped, author, false));
    }
    let run = |loaded, legacy| {
        let started = Instant::now();
        for index in 0..2000 {
            black_box(render(loaded, 42 + (index % 32), legacy));
        }
        started.elapsed().as_nanos() / 2000
    };
    for round in 0..7 {
        let (before, after) = if round % 2 == 0 {
            (run(&heap, true), run(&mapped, false))
        } else {
            let after = run(&mapped, false);
            (run(&heap, true), after)
        };
        let disabled = run(&heap, false);
        eprintln!(
            "mapped_records round={round} before_ns={before} disabled_ns={disabled} mapped_ns={after}"
        );
    }
    std::fs::remove_file(path).unwrap();
}
