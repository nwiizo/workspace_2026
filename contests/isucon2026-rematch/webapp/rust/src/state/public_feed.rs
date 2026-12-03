//! A derived ordering only. Authorization and current author/window checks stay
//! in feed_posts, under the same Inner read lock, before taking 51 rows.
use std::collections::BTreeSet;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};

use super::*;

pub(super) fn enabled() -> bool {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| std::env::var("ISUREAL_PUBLIC_FEED_INDEX").as_deref() == Ok("1"));
    *ENABLED
}

#[derive(Clone, Default)]
pub(super) struct Index(BTreeSet<(DateTime<Utc>, String)>);

impl Index {
    pub(super) fn insert(&mut self, post: &Post) {
        if post.visibility == "public" {
            self.0.insert((post.posted_at, post.id.clone()));
        }
    }

    pub(super) fn remove(&mut self, post: &Post) {
        if post.visibility == "public" {
            self.0.remove(&(post.posted_at, post.id.clone()));
        }
    }

    pub(super) fn rebuild(&mut self, posts: &FastMap<String, Post>) {
        self.0.clear();
        for post in posts.values() {
            self.insert(post);
        }
    }

    pub(super) fn newest_before<'a>(
        &'a self,
        posts: &'a FastMap<String, Post>,
        before_at: Option<DateTime<Utc>>,
        before_id: &str,
    ) -> impl Iterator<Item = &'a Post> {
        let upper = before_at.map_or(Unbounded, |at| Excluded((at, before_id.to_owned())));
        self.0
            .range((Unbounded, upper))
            .rev()
            .filter_map(|(_, id)| posts.get(id))
    }
}

#[cfg(test)]
mod tests;
