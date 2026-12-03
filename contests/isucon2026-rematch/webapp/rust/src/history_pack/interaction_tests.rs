use super::*;
use crate::comment_model::Comment;
use crate::realmoji::RealMoji;

fn fixture() -> (HistoryPack, User) {
    let mut builder = Builder::default();
    let reaction_type = builder.symbol("instant").unwrap();
    let body = builder
        .string(Some("こんにちは\n\"コメント\\終わり"))
        .unwrap();
    builder.pack_mut().realmojis.push(RealmojiRecord {
        id: 501,
        image: 502,
        reactor: 503,
        created_at: 1_700_000_000_123_456,
        reaction_type,
    });
    builder.pack_mut().comments.push(CommentRecord {
        id: 504,
        author: 503,
        created_at: 1_700_000_001_654_321,
        body,
    });
    let user = User {
        id: uuid_text(503),
        username: "interaction-user".to_owned(),
        display_name: "表示名".to_owned(),
        bio: "プロフィール\n".to_owned(),
        account_type: "personal".to_owned(),
        image_key: vec![81; 32],
        ..User::default()
    };
    (builder.finish(), user)
}

fn original(
    pack: &HistoryPack,
    user: &User,
    post_id: &str,
) -> (ReplaceRealMojiResponse, CreateCommentResponse) {
    let reaction = &pack.realmojis[0];
    let reaction = RealMoji {
        id: uuid_text(reaction.id),
        post_id: post_id.to_owned(),
        reactor_id: user.id.clone(),
        image_id: uuid_text(reaction.image),
        reaction_type: pack.symbols[reaction.reaction_type as usize].clone(),
        created_at: micros_time(reaction.created_at),
        replaced_at: None,
        deleted_at: None,
    };
    let comment = &pack.comments[0];
    let comment = Comment {
        id: uuid_text(comment.id),
        post_id: post_id.to_owned(),
        author_id: user.id.clone(),
        body: pack.text(comment.body).unwrap_or_default().to_owned(),
        created_at: micros_time(comment.created_at),
        deleted_at: None,
    };
    (
        crate::interaction_api::realmoji::new_real_moji_response(&reaction, user),
        crate::interaction_api::comment::new_comment_response(&comment, user),
    )
}

fn direct(pack: &HistoryPack, user: &User) -> (ReplaceRealMojiResponse, CreateCommentResponse) {
    (
        packed_realmoji_response(pack, &pack.realmojis[0], user),
        packed_comment_response(pack, &pack.comments[0], user),
    )
}

#[test]
fn direct_interactions_match_previous_json_and_current_user() {
    let (pack, initial) = fixture();
    let mut updated = initial.clone();
    updated.display_name = "更新後の表示名".to_owned();
    updated.profile_image_id = Some(uuid_text(505));
    updated.image_key = vec![82; 32];
    for user in [initial, updated] {
        let old = original(&pack, &user, &uuid_text(500));
        let new = direct(&pack, &user);
        assert_eq!(
            serde_json::to_value(old).unwrap(),
            serde_json::to_value(new).unwrap()
        );
    }
}

#[test]
#[ignore = "manual release comparison of 50 reaction/comment pairs; no DB"]
fn compare_direct_interaction_responses() {
    use std::hint::black_box;
    use std::time::Instant;

    let (pack, mut user) = fixture();
    user.profile_image_id = Some(uuid_text(505));
    let post_id = uuid_text(500);
    let serialize = |optimized| {
        let responses: Vec<_> = (0..50)
            .map(|_| {
                if optimized {
                    direct(&pack, &user)
                } else {
                    original(&pack, &user, &post_id)
                }
            })
            .collect();
        serde_json::to_vec(&responses).unwrap()
    };
    assert_eq!(serialize(false), serialize(true));
    let run = |optimized| {
        let start = Instant::now();
        for _ in 0..2000 {
            black_box(serialize(optimized));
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
            "history_interactions round={round} pairs=50 before_ns={before} after_ns={after}"
        );
    }
}
