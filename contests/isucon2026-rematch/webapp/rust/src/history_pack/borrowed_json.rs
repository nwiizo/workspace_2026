//! Serialize an unchanged history page without materializing owned API models.
//! Current users are sampled in the same order as the old path and kept only for this response.
use std::cell::OnceCell;
use std::sync::LazyLock;

use axum::http::StatusCode;
use axum::response::Response;
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;

use super::*;
use crate::api_error::Error;
use crate::timefmt::rfc3339_nano;

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_HISTORY_PACK_BORROWED_JSON").as_deref() == Ok("1"));

pub(crate) fn memories_json(
    user_id: &str,
    start: NaiveDate,
    end: NaiveDate,
    before_at: Option<DateTime<Utc>>,
    before_id: &str,
) -> Option<Result<Response, Error>> {
    if !*ENABLED {
        return super::memories(user_id, start, end, before_at, before_id)
            .map(crate::memory_api::memories_json);
    }
    let page = prepare(
        loaded()?,
        crate::state::owner()?,
        user_id,
        start,
        end,
        before_at,
        before_id,
    )?;
    crate::phase::MEMORIES_PACK.record(std::time::Duration::ZERO);
    Some(crate::response::json_with_capacity(
        StatusCode::OK,
        &page,
        page.capacity,
    ))
}

struct CurrentUser {
    user: User,
    uses: usize,
    json: OnceCell<Box<RawValue>>,
}

impl CurrentUser {
    fn fields(&self) -> UserFields<'_> {
        let user = &self.user;
        UserFields {
            id: &user.id,
            username: &user.username,
            display_name: &user.display_name,
            profile_image_url: crate::user_api::profile_image_url(user),
            bio: &user.bio,
            account_type: &user.account_type,
        }
    }
}

impl Serialize for CurrentUser {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.uses <= 1 {
            return self.fields().serialize(serializer);
        }
        self.json
            .get_or_init(|| {
                // The only fields are strings and an optional string; JSON is always produced by serde.
                serde_json::value::to_raw_value(&self.fields()).expect("serializable user fields")
            })
            .serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UserFields<'a> {
    id: &'a str,
    username: &'a str,
    display_name: &'a str,
    profile_image_url: Option<String>,
    bio: &'a str,
    account_type: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Page<'a> {
    items: Items<'a>,
    has_more: bool,
    #[serde(skip)]
    capacity: usize,
}

struct Items<'a> {
    loaded: &'a Loaded,
    author: u128,
    records: Vec<PostRecord>,
    users: HashMap<u128, Option<CurrentUser>>,
}

fn remember_user(
    users: &mut HashMap<u128, Option<CurrentUser>>,
    state: &crate::state::OwnerState,
    id: u128,
) -> bool {
    let current = users.entry(id).or_insert_with(|| {
        let mut user = state.user(&uuid_text(id))?;
        user.set_image_key().ok()?;
        Some(CurrentUser {
            user,
            uses: 0,
            json: OnceCell::new(),
        })
    });
    if let Some(user) = current {
        user.uses += 1;
    }
    current.is_some()
}

fn prepare<'a>(
    loaded: &'a Loaded,
    state: &crate::state::OwnerState,
    user_id: &str,
    start: NaiveDate,
    end: NaiveDate,
    before_at: Option<DateTime<Utc>>,
    before_id: &str,
) -> Option<Page<'a>> {
    let (author, indices) =
        unchanged_page(loaded, state, user_id, start, end, before_at, before_id)?;
    let mut users = HashMap::new();
    let mut records = Vec::new();
    let mut capacity = 128usize;
    let active = remember_user(&mut users, state, author);
    if active {
        records.reserve(indices.len().min(PAGE_SIZE));
        for index in indices.iter().take(PAGE_SIZE) {
            let record = loaded.post_record(*index);
            // Take the first 50 active users, not the first 50 records. Deleted users do not consume slots.
            let reactions = loaded
                .realmojis(record.realmojis)
                .filter(|r| remember_user(&mut users, state, r.reactor))
                .take(EMBED_LIMIT)
                .count();
            let comments = loaded
                .comments(record.comments)
                .filter(|c| remember_user(&mut users, state, c.author))
                .take(EMBED_LIMIT)
                .count();
            capacity = capacity
                .saturating_add(1024)
                .saturating_add((reactions + comments) * 512);
            records.push(record);
        }
        users.get_mut(&author).unwrap().as_mut().unwrap().uses += records.len().saturating_sub(1);
    }
    Some(Page {
        items: Items {
            loaded,
            author,
            records,
            users,
        },
        has_more: active && indices.len() > PAGE_SIZE,
        capacity: capacity.min(64 * 1024),
    })
}

impl Serialize for Items<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.records.len()))?;
        for record in &self.records {
            let author = self.users[&self.author]
                .as_ref()
                .expect("prepared active author");
            let pack = &self.loaded.pack;
            let posted_at = micros_time(record.posted_at);
            let deadline = micros_time(record.on_time_deadline);
            seq.serialize_element(&Memory {
                id: Id(record.id),
                author,
                posting_window_id: Id(record.window),
                image_url: image_url(&author.user, record.image),
                caption: pack.text(record.caption).unwrap_or_default(),
                visibility: &pack.symbols[record.visibility as usize],
                location: Location {
                    kind: &pack.symbols[record.location_kind as usize],
                    latitude: option_f64(record.latitude),
                    longitude: option_f64(record.longitude),
                    locality: pack.text(record.locality),
                },
                posted_at,
                on_time: posted_at <= deadline,
                late_seconds: (posted_at - deadline).num_seconds().max(0),
                realmojis: Reactions {
                    items: self,
                    span: record.realmojis,
                },
                comments: Comments {
                    items: self,
                    span: record.comments,
                },
            })?;
        }
        seq.end()
    }
}

struct Id(u128);
impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(
            Uuid::from_u128(self.0)
                .hyphenated()
                .encode_lower(&mut Uuid::encode_buffer()),
        )
    }
}

fn image_url(user: &User, id: u128) -> String {
    crate::image_signature::signed_image_url(
        &user.image_key,
        Uuid::from_u128(id)
            .hyphenated()
            .encode_lower(&mut Uuid::encode_buffer()),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Location<'a> {
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    latitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    longitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    locality: Option<&'a str>,
}

// Keep field order identical to MemoryPostResponse's flattened CreatePostResponse.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Memory<'a> {
    id: Id,
    author: &'a CurrentUser,
    posting_window_id: Id,
    image_url: String,
    caption: &'a str,
    visibility: &'a str,
    location: Location<'a>,
    #[serde(serialize_with = "rfc3339_nano")]
    posted_at: DateTime<Utc>,
    on_time: bool,
    late_seconds: i64,
    realmojis: Reactions<'a>,
    comments: Comments<'a>,
}

struct Reactions<'a> {
    items: &'a Items<'a>,
    span: Span,
}
struct Comments<'a> {
    items: &'a Items<'a>,
    span: Span,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Reaction<'a> {
    id: Id,
    reactor: &'a CurrentUser,
    reaction_type: &'a str,
    image_url: String,
    #[serde(serialize_with = "rfc3339_nano")]
    created_at: DateTime<Utc>,
}

impl Serialize for Reactions<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let records = self
            .items
            .loaded
            .realmojis(self.span)
            .filter_map(|r| self.items.users.get(&r.reactor)?.as_ref().map(|u| (r, u)))
            .take(EMBED_LIMIT);
        let mut seq = serializer.serialize_seq(None)?;
        for (record, user) in records {
            seq.serialize_element(&Reaction {
                id: Id(record.id),
                reactor: user,
                reaction_type: &self.items.loaded.pack.symbols[record.reaction_type as usize],
                image_url: image_url(&user.user, record.image),
                created_at: micros_time(record.created_at),
            })?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Comment<'a> {
    id: Id,
    author: &'a CurrentUser,
    body: &'a str,
    #[serde(serialize_with = "rfc3339_nano")]
    created_at: DateTime<Utc>,
}

impl Serialize for Comments<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let records = self
            .items
            .loaded
            .comments(self.span)
            .filter_map(|c| self.items.users.get(&c.author)?.as_ref().map(|u| (c, u)))
            .take(EMBED_LIMIT);
        let mut seq = serializer.serialize_seq(None)?;
        for (record, user) in records {
            seq.serialize_element(&Comment {
                id: Id(record.id),
                author: user,
                body: self.items.loaded.pack.text(record.body).unwrap_or_default(),
                created_at: micros_time(record.created_at),
            })?;
        }
        seq.end()
    }
}

#[cfg(test)]
mod tests;
