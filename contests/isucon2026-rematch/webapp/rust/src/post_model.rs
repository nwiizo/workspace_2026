//! 投稿まわりの型。DB の問い合わせ（post）とメモリ上の状態（state）の両方が使うので、
//! post の速い経路が state を呼び、state が post の型を使う循環にならないよう、型だけをここに置く（post から再公開する）。

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, Row};

use crate::db::numeric_to_f64;
use crate::user::{User, valid_user_text};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PostLocation {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locality: Option<String>,
}

impl PostLocation {
    pub fn valid(&self) -> bool {
        match self.kind.as_str() {
            "none" => {
                self.latitude.is_none() && self.longitude.is_none() && self.locality.is_none()
            }
            "exact" => match (self.latitude, self.longitude) {
                (Some(latitude), Some(longitude)) => {
                    self.locality.is_none()
                        && (-90.0..=90.0).contains(&latitude)
                        && (-180.0..=180.0).contains(&longitude)
                }
                _ => false,
            },
            "approximate" => {
                self.latitude.is_none()
                    && self.longitude.is_none()
                    && self
                        .locality
                        .as_ref()
                        .is_some_and(|locality| valid_user_text(locality, 1, 100))
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Post {
    pub id: String,
    pub author_id: String,
    pub posting_window_id: String,
    pub image_id: String,
    pub caption: String,
    pub visibility: String,
    pub post_location: PostLocation,
    pub posted_at: DateTime<Utc>,
    pub on_time_deadline: DateTime<Utc>,
    pub window_ended_at: Option<DateTime<Utc>>,
}

impl FromRow<'_, PgRow> for Post {
    fn from_row(row: &PgRow) -> sqlx::Result<Post> {
        Ok(Post {
            id: row.try_get("id")?,
            author_id: row.try_get("author_id")?,
            posting_window_id: row.try_get("posting_window_id")?,
            image_id: row.try_get("image_id")?,
            caption: row.try_get("caption")?,
            visibility: row.try_get("visibility")?,
            post_location: PostLocation {
                kind: row.try_get("location_kind")?,
                latitude: numeric_to_f64(row.try_get("latitude")?),
                longitude: numeric_to_f64(row.try_get("longitude")?),
                locality: row.try_get("locality")?,
            },
            posted_at: row.try_get("posted_at")?,
            on_time_deadline: row.try_get("on_time_deadline")?,
            window_ended_at: row.try_get("window_ended_at")?,
        })
    }
}

pub const POST_COLUMNS: &str = r#"p.id, p.author_id, p.posting_window_id, p.image_id, p.caption, p.visibility,
  p.location_kind, p.latitude, p.longitude, p.locality, p.posted_at,
  w.on_time_deadline, w.ended_at AS window_ended_at"#;

#[derive(Debug, Clone, PartialEq)]
pub struct PostWithAuthor {
    pub post: Post,
    pub author: User,
}

impl FromRow<'_, PgRow> for PostWithAuthor {
    fn from_row(row: &PgRow) -> sqlx::Result<PostWithAuthor> {
        Ok(PostWithAuthor {
            post: Post::from_row(row)?,
            author: User::from_row_with_prefix(row, "author")?,
        })
    }
}

/// 利用者の友達・ブロックの集合。複製は共有（Arc）で、書き換えるときだけ複製する（要求ごとの集合の複製を省く）
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct SharedSet(std::sync::Arc<HashSet<String>>);

impl std::ops::Deref for SharedSet {
    type Target = HashSet<String>;
    fn deref(&self) -> &HashSet<String> {
        &self.0
    }
}

impl std::ops::DerefMut for SharedSet {
    fn deref_mut(&mut self) -> &mut HashSet<String> {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

impl serde::Serialize for SharedSet {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for SharedSet {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        HashSet::<String>::deserialize(deserializer).map(Self::from)
    }
}

impl FromIterator<String> for SharedSet {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        Self(std::sync::Arc::new(iter.into_iter().collect()))
    }
}

impl From<HashSet<String>> for SharedSet {
    fn from(set: HashSet<String>) -> Self {
        Self(std::sync::Arc::new(set))
    }
}

impl PartialEq<HashSet<String>> for SharedSet {
    fn eq(&self, other: &HashSet<String>) -> bool {
        *self.0 == *other
    }
}

impl<'a> IntoIterator for &'a SharedSet {
    type Item = &'a String;
    type IntoIter = std::collections::hash_set::Iter<'a, String>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

pub struct ViewerContext {
    pub user: std::sync::Arc<User>,
    pub has_posted_today: bool,
    pub friends: SharedSet,
    pub friends_of_friends: crate::fast_map::FastSet<String>,
    pub mutual_friends: crate::fast_map::FastMap<String, i64>,
    pub blocked: SharedSet,
}

#[derive(sqlx::FromRow)]
pub struct Friendship {
    pub user_low_id: String,
    pub user_high_id: String,
}

impl ViewerContext {
    pub fn can_view(&self, post: &Post) -> bool {
        if post.author_id == self.user.id {
            return true;
        }
        if post.window_ended_at.is_some()
            || !self.has_posted_today
            || self.blocked.contains(&post.author_id)
        {
            return false;
        }
        match post.visibility.as_str() {
            "public" => true,
            "friends" => self.friends.contains(&post.author_id),
            "friends_of_friends" => {
                self.friends.contains(&post.author_id)
                    || self.friends_of_friends.contains(&post.author_id)
            }
            _ => false,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PostPermissions {
    pub can_view: bool,
    pub can_comment: bool,
}
