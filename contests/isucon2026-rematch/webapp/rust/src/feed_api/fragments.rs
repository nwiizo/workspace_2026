//! Cache only viewer-independent JSON, after current authorization and selection.
//! Full input equality avoids invalidation hooks (including reset/reused IDs).
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::{LazyLock, RwLock};

use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;

use crate::api_error::Error;
use crate::image_signature::image_exp_at;
use crate::post_model::PostWithAuthor;
use crate::post_api::new_post_response_at_exp;

const SHARDS: usize = 64;
const MAX_ENTRIES_PER_SHARD: usize = 256;
const BYTES_PER_SHARD: usize = 16 * 1024 * 1024 / SHARDS;

static CACHE: LazyLock<Option<FragmentCache>> = LazyLock::new(|| {
    (std::env::var("ISUREAL_FEED_JSON_CACHE").as_deref() == Ok("1"))
        .then(|| FragmentCache::new(BYTES_PER_SHARD))
});

pub(super) fn cache() -> Option<&'static FragmentCache> {
    CACHE.as_ref()
}

struct Entry {
    input: PostWithAuthor,
    exp: i64,
    json: Bytes,
    weight: usize,
}

impl Entry {
    fn matches(&self, input: &PostWithAuthor, exp: i64) -> bool {
        self.exp == exp
            && self.input == *input
            // Float equality equates +0 and -0, but JSON does not.
            && self.input.post.post_location.latitude.map(f64::to_bits)
                == input.post.post_location.latitude.map(f64::to_bits)
            && self.input.post.post_location.longitude.map(f64::to_bits)
                == input.post.post_location.longitude.map(f64::to_bits)
    }
}

#[derive(Default)]
struct Shard {
    entries: HashMap<String, Entry, foldhash::fast::RandomState>,
    weight: usize,
}

pub(super) struct FragmentCache {
    shards: [RwLock<Shard>; SHARDS],
    hasher: foldhash::fast::RandomState,
    byte_limit: usize,
}

impl FragmentCache {
    fn new(byte_limit: usize) -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(Shard::default())),
            hasher: Default::default(),
            byte_limit,
        }
    }

    fn fragment(&self, input: &PostWithAuthor, exp: i64) -> Result<Bytes, Error> {
        let index = self.hasher.hash_one(&input.post.id) as usize & (SHARDS - 1);
        let shard = &self.shards[index];
        if let Some(entry) = shard.read().unwrap().entries.get(&input.post.id)
            && entry.matches(input, exp)
        {
            return Ok(entry.json.clone());
        }
        // Do signatures and serialization outside the shard lock. A racing old
        // input can replace a newer entry, but every hit checks the full input.
        let response = new_post_response_at_exp(&input.post, &input.author, exp);
        let mut json = Vec::with_capacity(768);
        serde_json::to_writer(&mut json, &response)?;
        let input = input.clone();
        let weight = input_weight(&input) + json.capacity() + input.post.id.len();
        let json = Bytes::from(json);
        if weight <= self.byte_limit {
            let mut shard = shard.write().unwrap();
            if let Some(old) = shard.entries.remove(&input.post.id) {
                shard.weight -= old.weight;
            }
            if shard.weight + weight > self.byte_limit
                || shard.entries.len() >= MAX_ENTRIES_PER_SHARD
            {
                shard.entries.clear();
                shard.weight = 0;
            }
            shard.weight += weight;
            shard.entries.insert(
                input.post.id.clone(),
                Entry {
                    input,
                    exp,
                    json: json.clone(),
                    weight,
                },
            );
        }
        Ok(json)
    }

    fn encode(
        &self,
        items: &[(&PostWithAuthor, Option<i64>)],
        has_more: bool,
        exp: i64,
    ) -> Result<Vec<u8>, Error> {
        let fragments = items
            .iter()
            .map(|(post, score)| self.fragment(post, exp).map(|json| (json, *score)))
            .collect::<Result<Vec<_>, _>>()?;
        let capacity = 32
            + fragments
                .iter()
                .map(|(json, _)| json.len() + 32)
                .sum::<usize>();
        let mut out = Vec::with_capacity(capacity);
        out.extend_from_slice(b"{\"items\":[");
        for (index, (json, score)) in fragments.iter().enumerate() {
            if index != 0 {
                out.push(b',');
            }
            if let Some(score) = score {
                // The fragment comes only from serde(CreatePostResponse), an
                // object. All string escaping is still handled by serde.
                debug_assert_eq!(json.last(), Some(&b'}'));
                out.extend_from_slice(&json[..json.len() - 1]);
                out.extend_from_slice(b",\"score\":");
                serde_json::to_writer(&mut out, score)?;
                out.push(b'}');
            } else {
                out.extend_from_slice(json);
            }
        }
        out.extend_from_slice(if has_more {
            b"],\"hasMore\":true}\n"
        } else {
            b"],\"hasMore\":false}\n"
        });
        Ok(out)
    }

    pub(super) fn response(
        &self,
        items: &[(&PostWithAuthor, Option<i64>)],
        has_more: bool,
    ) -> Result<Response, Error> {
        let exp = image_exp_at(chrono::Utc::now().timestamp());
        crate::response::blob(
            StatusCode::OK,
            "application/json",
            self.encode(items, has_more, exp)?,
        )
    }
}

// Account for owned input strings and JSON capacity. Hash-table capacity and
// allocator bookkeeping add overhead; the separate entry cap also bounds those.
fn input_weight(input: &PostWithAuthor) -> usize {
    let p = &input.post;
    let u = &input.author;
    std::mem::size_of::<Entry>()
        + std::mem::size_of::<String>()
        + [
            &p.id,
            &p.author_id,
            &p.posting_window_id,
            &p.image_id,
            &p.caption,
            &p.visibility,
            &p.post_location.kind,
            &u.id,
            &u.username,
            &u.secret_key_hash,
            &u.display_name,
            &u.bio,
            &u.region,
            &u.account_type,
            &u.status,
        ]
        .into_iter()
        .map(String::capacity)
        .sum::<usize>()
        + p.post_location
            .locality
            .as_ref()
            .map_or(0, String::capacity)
        + u.profile_image_id.as_ref().map_or(0, String::capacity)
        + u.image_key.capacity()
}

#[cfg(test)]
mod tests;
