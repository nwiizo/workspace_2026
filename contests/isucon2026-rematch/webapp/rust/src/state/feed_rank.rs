//! Rank borrowed FOF candidates before cloning the response page.
use super::*;

pub(super) fn candidates<'a>(inner: &'a Inner, viewer: &ViewerContext) -> Vec<&'a Post> {
    let active: FastSet<&str> = inner.windows.values().map(|w| w.id.as_str()).collect();
    viewer
        .friends_of_friends
        .iter()
        .filter(|author| *author != &viewer.user.id && !viewer.friends.contains(*author))
        .filter_map(|author| inner.posts_by_author.get(author))
        .flatten()
        .filter_map(|id| inner.posts.get(id))
        .filter(|post| {
            active.contains(post.posting_window_id.as_str())
                && inner
                    .users
                    .get(&post.author_id)
                    .is_some_and(|u| u.status == "active")
                && viewer.can_view(post)
        })
        .collect()
}

pub(super) fn score<'a>(
    inner: &Inner,
    viewer: &ViewerContext,
    post: &'a Post,
    connections: &mut FastMap<&'a str, i64>,
) -> i64 {
    let mutual = |id: &str| viewer.mutual_friends.get(id).copied().unwrap_or_default();
    let engagement = inner
        .engagers
        .get(&post.id)
        .into_iter()
        .flatten()
        .filter(|user| viewer.friends.contains(*user))
        .filter(|user| inner.users.get(*user).is_some_and(|u| u.status == "active"))
        .count() as i64;
    let author = post.author_id.as_str();
    // Each incident edge contributes mutual(other), also when both endpoints
    // are candidate authors. Reuse only within this request's locked snapshot.
    let connection = *connections.entry(author).or_insert_with(|| {
        inner
            .friends
            .get(author)
            .into_iter()
            .flat_map(|ids| ids.iter())
            .map(|other| mutual(other))
            .sum::<i64>()
    });
    10 * engagement + 3 * mutual(author) + connection.min(30)
}

impl OwnerState {
    /// All eligible posts are scored; only the best 51 after the score cursor
    /// are cloned. No await, serialization or signature work under this lock.
    pub(crate) fn ranked_feed_page(
        &self,
        viewer: &ViewerContext,
        before: Option<(i64, DateTime<Utc>, &str)>,
    ) -> Vec<(PostWithAuthor, i64)> {
        // M0：状態の読みロックの待ちを含め、採点の区間を持つ時間（長い読み手の後ろに書き手と巡回の読み手が並ぶか）
        let _timer = crate::phase::STATE_FEED_RANK.timer();
        let inner = self.inner.read().unwrap();
        let mut connections = FastMap::default();
        let mut ranked: Vec<_> = candidates(&inner, viewer)
            .into_iter()
            .filter_map(|post| {
                let score = score(&inner, viewer, post, &mut connections);
                before
                    .is_none_or(|cursor| (score, post.posted_at, post.id.as_str()) < cursor)
                    .then_some((post, score))
            })
            .collect();
        let descending = |(a, a_score): &(&Post, i64), (b, b_score): &(&Post, i64)| {
            (b_score, b.posted_at, b.id.as_str()).cmp(&(a_score, a.posted_at, a.id.as_str()))
        };
        if ranked.len() > 51 {
            ranked.select_nth_unstable_by(51, descending);
            ranked.truncate(51);
        }
        ranked.sort_by(descending);
        ranked
            .into_iter()
            .map(|(post, score)| {
                (
                    PostWithAuthor {
                        post: post.clone(),
                        author: User::clone(&inner.users[&post.author_id]),
                    },
                    score,
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
