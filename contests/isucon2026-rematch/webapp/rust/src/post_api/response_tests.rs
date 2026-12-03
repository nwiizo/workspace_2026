use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

fn user(profile: bool) -> User {
    User {
        id: uuid::Uuid::from_u128(101).to_string(),
        username: "history-user".to_owned(),
        display_name: "履歴の作者\"".to_owned(),
        bio: "日本語\nプロフィール".to_owned(),
        profile_image_id: profile.then(|| uuid::Uuid::from_u128(102).to_string()),
        account_type: "personal".to_owned(),
        image_key: vec![59; 32],
        ..User::default()
    }
}

fn posts(user: &User) -> Vec<Post> {
    let at = DateTime::from_timestamp(1_700_000_000, 123_000_000).unwrap();
    (0..50)
        .map(|index| Post {
            id: uuid::Uuid::from_u128(index + 1000).to_string(),
            author_id: user.id.clone(),
            posting_window_id: uuid::Uuid::from_u128(index + 2000).to_string(),
            image_id: uuid::Uuid::from_u128(index + 3000).to_string(),
            caption: format!("思い出 {index}\n"),
            visibility: "friends".to_owned(),
            post_location: PostLocation {
                kind: "approximate".to_owned(),
                locality: Some("東京".to_owned()),
                ..PostLocation::default()
            },
            posted_at: at,
            on_time_deadline: at + chrono::TimeDelta::seconds(10 - index as i64),
            window_ended_at: Some(at + chrono::TimeDelta::minutes(3)),
        })
        .collect()
}

// The previous construction, kept independent of the shared response helper.
fn original(post: &Post, user: &User) -> CreatePostResponse {
    CreatePostResponse {
        id: post.id.clone(),
        author: PostAuthorResponse {
            id: user.id.clone(),
            username: user.username.clone(),
            display_name: user.display_name.clone(),
            profile_image_url: profile_image_url(user),
            bio: user.bio.clone(),
            account_type: user.account_type.clone(),
        }
        .into(),
        posting_window_id: post.posting_window_id.clone(),
        image_url: signed_image_url(&user.image_key, &post.image_id),
        caption: post.caption.clone(),
        visibility: post.visibility.clone(),
        location: post.post_location.clone(),
        posted_at: post.posted_at,
        on_time: post.posted_at <= post.on_time_deadline,
        late_seconds: (post.posted_at - post.on_time_deadline)
            .num_seconds()
            .max(0),
    }
}

#[test]
fn repeated_history_author_shares_storage_within_one_response() {
    let author = user(false);
    let posts = posts(&author);
    let builder = PostResponseBuilder::new(&author, posts.len());
    let first = builder.build(&posts[0]);
    let second = builder.build(&posts[1]);
    assert_eq!(first.author.id.as_ptr(), second.author.id.as_ptr());
    assert_eq!(first.author.bio.as_ptr(), second.author.bio.as_ptr());
    assert_eq!(
        first.author.display_name.as_ptr(),
        second.author.display_name.as_ptr()
    );
    assert_eq!(
        serde_json::to_vec(&first.author).unwrap(),
        serde_json::to_vec(&original(&posts[0], &author).author).unwrap()
    );
}

// The previous builder reused the profile URL but cloned each author field.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviousPostResponse {
    id: String,
    author: PostAuthorResponse,
    posting_window_id: String,
    image_url: String,
    caption: String,
    visibility: String,
    location: PostLocation,
    #[serde(serialize_with = "rfc3339_nano")]
    posted_at: DateTime<Utc>,
    on_time: bool,
    late_seconds: i64,
}

fn previous_owned(post: Post, user: &User, profile: Option<String>) -> PreviousPostResponse {
    PreviousPostResponse {
        id: post.id,
        author: PostAuthorResponse {
            id: user.id.clone(),
            username: user.username.clone(),
            display_name: user.display_name.clone(),
            profile_image_url: profile,
            bio: user.bio.clone(),
            account_type: user.account_type.clone(),
        },
        posting_window_id: post.posting_window_id,
        image_url: signed_image_url(&user.image_key, &post.image_id),
        caption: post.caption,
        visibility: post.visibility,
        location: post.post_location,
        posted_at: post.posted_at,
        on_time: post.posted_at <= post.on_time_deadline,
        late_seconds: (post.posted_at - post.on_time_deadline)
            .num_seconds()
            .max(0),
    }
}

#[test]
fn shared_author_preserves_exact_json_and_refreshes_for_each_request() {
    let mut user = user(false);
    let text = format!(
        "{}\"\\\n日本語😀\u{2028}",
        (0..32).map(char::from).collect::<String>()
    );
    user.username = text.clone();
    user.display_name = text.clone();
    user.bio = text;
    let posts = posts(&user);
    let first = {
        let builder = PostResponseBuilder::new(&user, posts.len());
        let output: Vec<_> = posts
            .iter()
            .cloned()
            .map(|post| builder.build_owned(post))
            .collect();
        let previous: Vec<_> = posts
            .iter()
            .cloned()
            .map(|post| previous_owned(post, &user, None))
            .collect();
        assert_eq!(
            serde_json::to_vec(&output).unwrap(),
            serde_json::to_vec(&previous).unwrap()
        );
        output
    };
    let old_json = serde_json::to_vec(&first).unwrap();
    user.display_name = "new name".to_owned();
    user.bio = "changed bio".to_owned();
    let second = PostResponseBuilder::new(&user, 1).build_owned(posts[0].clone());
    assert_eq!(second.author.display_name, "new name");
    assert_eq!(second.author.bio, "changed bio");
    assert_ne!(first[0].author.id.as_ptr(), second.author.id.as_ptr());
    assert_eq!(serde_json::to_vec(&first).unwrap(), old_json);
    let previous = previous_owned(posts[0].clone(), &user, None);
    assert_eq!(
        serde_json::to_vec(&second).unwrap(),
        serde_json::to_vec(&previous).unwrap()
    );
}

#[test]
#[ignore = "manual release comparison of request-scoped author JSON; no DB"]
fn compare_shared_author_json() {
    use std::hint::black_box;
    use std::time::Instant;

    for bio_bytes in [0, 128, 1024] {
        let mut user = user(true);
        user.bio = "a".repeat(bio_bytes);
        let posts = posts(&user);
        for count in [1, 20, 50, 300] {
            let serialize = |shared: bool| {
                // Keep the previous response's layout as well as construction.
                // Both paths receive an owned Post, as the pack does.
                if shared {
                    let builder = PostResponseBuilder::new(&user, count);
                    let responses: Vec<_> = (0..count)
                        .map(|index| builder.build_owned(posts[index % posts.len()].clone()))
                        .collect();
                    serde_json::to_vec(&responses).unwrap()
                } else {
                    let profile = profile_image_url(&user);
                    let responses: Vec<_> = (0..count)
                        .map(|index| {
                            previous_owned(
                                posts[index % posts.len()].clone(),
                                &user,
                                profile.clone(),
                            )
                        })
                        .collect();
                    serde_json::to_vec(&responses).unwrap()
                }
            };
            // Warm signature lookup and check all emitted bytes before timing.
            assert_eq!(serialize(false), serialize(true));
            let iterations = 1000 / count.min(50);
            for sample in 0..9 {
                for shared in if sample % 2 == 0 {
                    [false, true]
                } else {
                    [true, false]
                } {
                    let started = Instant::now();
                    for _ in 0..iterations {
                        black_box(serialize(shared));
                    }
                    eprintln!(
                        "author_json posts={count} bio={bio_bytes} shared={shared} sample={sample} ns={}",
                        started.elapsed().as_nanos() / iterations as u128
                    );
                }
            }
        }
    }
}

fn verify_url(url: &str, image_id: &str, key: &[u8], first: i64, last: i64) {
    let (path, query) = url.split_once("?exp=").unwrap();
    assert_eq!(path, format!("/api/images/{image_id}"));
    let (exp, signature) = query.split_once("&sig=").unwrap();
    let exp = exp.parse::<i64>().unwrap();
    assert!(
        (crate::image_signature::image_exp_at(first)..=crate::image_signature::image_exp_at(last))
            .contains(&exp)
    );
    assert_eq!(
        URL_SAFE_NO_PAD.decode(signature).unwrap(),
        crate::image_signature::compute_image_signature(key, image_id, exp)
    );
}

#[test]
fn author_reuse_preserves_json_signatures_and_updated_user() {
    let initial = user(true);
    let mut updated = initial.clone();
    updated.display_name = "更新した作者".to_owned();
    updated.bio = "新しい自己紹介".to_owned();
    updated.profile_image_id = Some(uuid::Uuid::from_u128(103).to_string());
    updated.image_key = vec![60; 32];
    for author in [initial, updated, user(false)] {
        let before = Utc::now().timestamp();
        let builder = PostResponseBuilder::new(&author, 2);
        // An empty page does not generate a profile image URL.
        assert!(builder.author.get().is_none());
        let posts = posts(&author);
        for post in [posts.first().unwrap(), posts.last().unwrap()] {
            let actual = builder.build(post);
            let expected = original(post, &author);
            let after = Utc::now().timestamp();
            verify_url(
                &actual.image_url,
                &post.image_id,
                &author.image_key,
                before,
                after,
            );
            if let Some(image_id) = &author.profile_image_id {
                verify_url(
                    actual.author.profile_image_url.as_ref().unwrap(),
                    image_id,
                    &author.image_key,
                    before,
                    after,
                );
            }
            let actual = serde_json::to_value(actual).unwrap();
            let mut expected = serde_json::to_value(expected).unwrap();
            // A run crossing an expiry bucket may legitimately choose either
            // expiry. Both URLs were verified against their current key above.
            expected["imageUrl"] = actual["imageUrl"].clone();
            if author.profile_image_id.is_some() {
                expected["author"]["profileImageUrl"] = actual["author"]["profileImageUrl"].clone();
            }
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn owned_post_preserves_json_and_transfers_field_storage() {
    let mut updated = user(true);
    updated.image_key = vec![61; 32];
    updated.profile_image_id = Some(uuid::Uuid::from_u128(104).to_string());
    updated.display_name = "更新後の作者".to_owned();
    for author in [user(false), user(true), updated] {
        let before = Utc::now().timestamp();
        let builder = PostResponseBuilder::new(&author, 3);
        let mut posts = posts(&author);
        posts[10].post_location = PostLocation::default();
        for post in [&posts[0], &posts[10], &posts[49]] {
            let expected = original(post, &author);
            let owned = post.clone();
            let pointers = [
                owned.id.as_ptr(),
                owned.posting_window_id.as_ptr(),
                owned.caption.as_ptr(),
                owned.visibility.as_ptr(),
                owned.post_location.kind.as_ptr(),
            ];
            let locality_pointer = owned.post_location.locality.as_ref().map(|s| s.as_ptr());
            let actual = builder.build_owned(owned);
            let after = Utc::now().timestamp();
            verify_url(
                &actual.image_url,
                &post.image_id,
                &author.image_key,
                before,
                after,
            );
            if let Some(image_id) = &author.profile_image_id {
                verify_url(
                    actual.author.profile_image_url.as_ref().unwrap(),
                    image_id,
                    &author.image_key,
                    before,
                    after,
                );
            }
            let actual_json = serde_json::to_value(&actual).unwrap();
            let mut expected_json = serde_json::to_value(expected).unwrap();
            // URL expiry may roll over between the two constructions.
            expected_json["imageUrl"] = actual_json["imageUrl"].clone();
            if author.profile_image_id.is_some() {
                expected_json["author"]["profileImageUrl"] =
                    actual_json["author"]["profileImageUrl"].clone();
            }
            assert_eq!(actual_json, expected_json);
            assert_eq!(
                [
                    actual.id.as_ptr(),
                    actual.posting_window_id.as_ptr(),
                    actual.caption.as_ptr(),
                    actual.visibility.as_ptr(),
                    actual.location.kind.as_ptr(),
                ],
                pointers,
                "the response must own the existing field buffers"
            );
            assert_eq!(
                actual.location.locality.as_ref().map(|s| s.as_ptr()),
                locality_pointer
            );
        }
    }
}

#[test]
#[ignore = "manual release comparison of owned 50-post history response construction; no DB"]
fn compare_owned_post_responses() {
    use std::hint::black_box;
    use std::time::Instant;

    let user = user(true);
    let posts = posts(&user);
    let serialize = |owned| {
        let builder = PostResponseBuilder::new(&user, posts.len());
        let responses: Vec<_> = posts
            .iter()
            .map(|template| {
                // Both paths create their input Post as the pack reader does.
                let post = template.clone();
                if owned {
                    builder.build_owned(post)
                } else {
                    builder.build(&post)
                }
            })
            .collect();
        serde_json::to_vec(&responses).unwrap()
    };
    assert_eq!(serialize(false), serialize(true));
    let run = |owned| {
        let start = Instant::now();
        for _ in 0..2000 {
            black_box(serialize(owned));
        }
        start.elapsed().as_nanos() / 2000
    };
    for round in 0..7 {
        let (before, after) = if round % 2 == 0 {
            (run(false), run(true))
        } else {
            let after = run(true);
            (run(false), after)
        };
        eprintln!("owned_post round={round} posts=50 before_ns={before} after_ns={after}");
    }
}

#[test]
#[ignore = "manual release comparison of 50-post history response construction; no DB"]
fn compare_repeated_author_response() {
    use std::hint::black_box;
    use std::time::Instant;

    for (has_profile, count) in [(false, 1), (true, 1), (false, 50), (true, 50)] {
        let user = user(has_profile);
        let mut posts = posts(&user);
        posts.truncate(count);
        let serialize = |reuse| {
            let builder = PostResponseBuilder::new(&user, posts.len());
            let responses: Vec<_> = posts
                .iter()
                .map(|post| {
                    if reuse {
                        builder.build(post)
                    } else {
                        original(post, &user)
                    }
                })
                .collect();
            serde_json::to_vec(&responses).unwrap()
        };
        assert_eq!(serialize(false), serialize(true));
        let run = |reuse| {
            let start = Instant::now();
            for _ in 0..2000 {
                black_box(serialize(reuse));
            }
            start.elapsed().as_nanos() / 2000
        };
        for round in 0..7 {
            let (before, after) = if round % 2 == 0 {
                (run(false), run(true))
            } else {
                let after = run(true);
                (run(false), after)
            };
            eprintln!(
                "author_response round={round} posts={count} profile={has_profile} before_ns={before} after_ns={after}"
            );
        }
    }
}
