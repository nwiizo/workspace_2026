use super::*;
use crate::feed_api::{FeedItemResponse, GetFeedResponse};
use crate::post_model::{Post, PostLocation};
use crate::user::User;
use chrono::{DateTime, TimeDelta};

fn fixture(count: usize) -> Vec<PostWithAuthor> {
    let at = DateTime::from_timestamp(1_793_923_200, 123_456_789).unwrap();
    (0..count)
        .map(|n| {
            let author = User {
                id: uuid::Uuid::from_u128(n as u128 + 1000).to_string(),
                username: format!("author{n}"),
                display_name: "写真\"\\\n\u{0000}😀".into(),
                bio: "東京\t\u{2028}".into(),
                image_key: vec![n as u8; 32],
                profile_image_id: (n % 2 == 0)
                    .then(|| uuid::Uuid::from_u128(n as u128 + 2000).to_string()),
                status: "active".into(),
                region: "asia".into(),
                account_type: "personal".into(),
                ..Default::default()
            };
            PostWithAuthor {
                post: Post {
                    id: uuid::Uuid::from_u128(n as u128 + 3000).to_string(),
                    author_id: author.id.clone(),
                    posting_window_id: "window".into(),
                    image_id: uuid::Uuid::from_u128(n as u128 + 4000).to_string(),
                    caption: format!("日本語 \"\\\n\u{0000} {n}"),
                    visibility: "public".into(),
                    post_location: match n % 3 {
                        0 => PostLocation {
                            kind: "none".into(),
                            ..Default::default()
                        },
                        1 => PostLocation {
                            kind: "exact".into(),
                            latitude: Some(-0.0),
                            longitude: Some(139.123),
                            locality: None,
                        },
                        _ => PostLocation {
                            kind: "approximate".into(),
                            locality: Some("東京".into()),
                            ..Default::default()
                        },
                    },
                    posted_at: at,
                    on_time_deadline: at + TimeDelta::seconds(10 - n as i64),
                    window_ended_at: None,
                },
                author,
            }
        })
        .collect()
}

fn original(items: &[(&PostWithAuthor, Option<i64>)], has_more: bool, exp: i64) -> Vec<u8> {
    let items = items
        .iter()
        .map(|(p, score)| FeedItemResponse {
            create_post_response: new_post_response_at_exp(&p.post, &p.author, exp),
            score: *score,
        })
        .collect();
    let mut json = serde_json::to_vec(&GetFeedResponse { items, has_more }).unwrap();
    json.push(b'\n');
    json
}

#[test]
fn fragments_match_complete_json_on_miss_hit_scores_and_expiry() {
    let posts = fixture(50);
    let cache = FragmentCache::new(BYTES_PER_SHARD);
    for count in [0, 1, 49, 50] {
        for ranked in [false, true] {
            let items: Vec<_> = posts[..count]
                .iter()
                .enumerate()
                .map(|(n, p)| {
                    (
                        p,
                        ranked.then_some(match n % 4 {
                            0 => i64::MIN,
                            1 => i64::MAX,
                            2 => 0,
                            _ => n as i64,
                        }),
                    )
                })
                .collect();
            for exp in [1_794_009_600, 1_794_052_800, 1_794_009_600] {
                for has_more in [false, true] {
                    for _ in 0..2 {
                        assert_eq!(
                            cache.encode(&items, has_more, exp).unwrap(),
                            original(&items, has_more, exp)
                        );
                    }
                }
            }
        }
    }
    // The original public builder is also byte-identical within this expiry.
    let exp = image_exp_at(chrono::Utc::now().timestamp());
    let p = &posts[0];
    assert_eq!(
        serde_json::to_vec(&new_post_response_at_exp(&p.post, &p.author, exp)).unwrap(),
        serde_json::to_vec(&crate::post_api::new_post_response(&p.post, &p.author)).unwrap()
    );
}

#[test]
fn current_input_is_checked_even_after_id_reuse_or_racing_old_writer() {
    let original_input = fixture(2).remove(1);
    let cache = FragmentCache::new(BYTES_PER_SHARD);
    let exp = 1_794_009_600;
    let first = cache.fragment(&original_input, exp).unwrap();
    assert_eq!(
        first.as_ptr(),
        cache.fragment(&original_input, exp).unwrap().as_ptr()
    );
    let changes: &[fn(&mut PostWithAuthor)] = &[
        |p| p.post.caption.push_str("new"),
        |p| p.post.author_id.push('x'),
        |p| p.post.posting_window_id.push('x'),
        |p| p.post.image_id.push('x'),
        |p| p.post.visibility = "friends".into(),
        |p| p.post.posted_at += TimeDelta::seconds(1),
        |p| p.post.on_time_deadline -= TimeDelta::seconds(20),
        |p| p.post.window_ended_at = Some(p.post.posted_at),
        |p| p.post.post_location.latitude = Some(0.0),
        |p| p.post.post_location.longitude = Some(138.0),
        |p| {
            p.post.post_location = PostLocation {
                kind: "approximate".into(),
                locality: Some("京都".into()),
                ..Default::default()
            }
        },
        |p| p.author.id.push('x'),
        |p| p.author.username.push('x'),
        |p| p.author.display_name.push('x'),
        |p| p.author.bio.push('x'),
        |p| p.author.profile_image_id = Some(uuid::Uuid::from_u128(9000).to_string()),
        |p| p.author.account_type = "certified_public".into(),
        |p| p.author.status = "deleted".into(),
        |p| p.author.region = "europe".into(),
        |p| p.author.secret_key_hash.push('x'),
        |p| p.author.image_key[0] ^= 255,
    ];
    for change in changes {
        let before = cache.fragment(&original_input, exp).unwrap();
        let mut input = original_input.clone();
        change(&mut input);
        let changed = cache.fragment(&input, exp).unwrap();
        assert_ne!(before.as_ptr(), changed.as_ptr());
        assert_eq!(
            changed.as_ref(),
            serde_json::to_vec(&new_post_response_at_exp(&input.post, &input.author, exp)).unwrap()
        );
        // Initialize can reuse an ID, and an old request can finish after a
        // newer one: either direction must check against the caller's snapshot.
        assert_eq!(cache.fragment(&original_input, exp).unwrap(), first);
        assert_eq!(cache.fragment(&input, exp).unwrap(), changed);
    }
    let later = cache.fragment(&original_input, exp + 43_200).unwrap();
    assert_ne!(later, first);
    assert!(String::from_utf8_lossy(&later).contains("exp=1794052800"));
    assert_eq!(cache.fragment(&original_input, exp).unwrap(), first);
}

#[test]
fn retained_inputs_are_bounded_and_eviction_does_not_change_live_responses() {
    let cache = FragmentCache::new(2500);
    let mut posts = fixture(200);
    let exp = 1_794_009_600;
    let retained = cache.fragment(&posts[0], exp).unwrap();
    let expected = retained.to_vec();
    for post in &posts {
        assert_eq!(
            cache.fragment(post, exp).unwrap().as_ref(),
            serde_json::to_vec(&new_post_response_at_exp(&post.post, &post.author, exp)).unwrap()
        );
    }
    assert_eq!(retained.as_ref(), expected);
    posts[0].post.caption = "large".repeat(10_000);
    let large = cache.fragment(&posts[0], exp).unwrap();
    assert_eq!(
        large.as_ref(),
        serde_json::to_vec(&new_post_response_at_exp(
            &posts[0].post,
            &posts[0].author,
            exp
        ))
        .unwrap()
    );
    for shard in &cache.shards {
        let shard = shard.read().unwrap();
        assert!(shard.weight <= 2500);
        assert!(shard.entries.len() <= MAX_ENTRIES_PER_SHARD);
        assert_eq!(
            shard.weight,
            shard.entries.values().map(|e| e.weight).sum::<usize>()
        );
        assert!(
            !shard
                .entries
                .values()
                .any(|e| e.input.post.caption.len() > 2500)
        );
    }
}

#[test]
fn concurrent_readers_never_receive_another_inputs_json() {
    let cache = FragmentCache::new(BYTES_PER_SHARD);
    let mut variants = fixture(1);
    for index in 1..8 {
        let mut input = variants[0].clone();
        input.author.display_name = format!("variant {index}");
        input.author.image_key[0] = index;
        variants.push(input);
    }
    std::thread::scope(|scope| {
        for input in &variants {
            let cache = &cache;
            scope.spawn(move || {
                let exp = 1_794_009_600;
                let expected =
                    serde_json::to_vec(&new_post_response_at_exp(&input.post, &input.author, exp))
                        .unwrap();
                for _ in 0..100 {
                    assert_eq!(cache.fragment(input, exp).unwrap().as_ref(), expected);
                }
            });
        }
    });
}

#[tokio::test]
async fn response_preserves_status_content_type_and_newline() {
    let cache = FragmentCache::new(BYTES_PER_SHARD);
    let response = cache.response(&[], false).unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[axum::http::header::CONTENT_TYPE],
        "application/json"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), b"{\"items\":[],\"hasMore\":false}\n");
}

#[test]
#[ignore = "manual release comparison; JSON/signatures, synthetic posts, no DB"]
fn compare_feed_fragment_cost() {
    use std::hint::black_box;
    use std::time::Instant;
    let posts = fixture(50);
    let exp = image_exp_at(chrono::Utc::now().timestamp());
    for count in [1, 10, 50] {
        let items: Vec<_> = posts[..count].iter().map(|p| (p, Some(15))).collect();
        let cache = FragmentCache::new(BYTES_PER_SHARD);
        assert_eq!(
            cache.encode(&items, true, exp).unwrap(),
            original(&items, true, exp)
        );
        for round in 0..4 {
            for mode in if round % 2 == 0 { [0, 1, 2] } else { [2, 1, 0] } {
                let start = Instant::now();
                for _ in 0..1000 {
                    if mode == 2 {
                        for shard in &cache.shards {
                            *shard.write().unwrap() = Shard::default();
                        }
                    }
                    black_box(if mode == 0 {
                        original(black_box(&items), true, exp)
                    } else {
                        cache.encode(black_box(&items), true, exp).unwrap()
                    });
                }
                eprintln!(
                    "count={count} round={round} mode={mode} ns={}",
                    start.elapsed().as_nanos() / 1000
                );
            }
        }
    }
}
