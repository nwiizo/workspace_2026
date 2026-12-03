use std::ops::Deref;
use std::sync::Arc;

use serde::{Serialize, Serializer};
use serde_json::value::RawValue;

use super::PostAuthorResponse;

#[derive(Clone)]
pub struct ResponseAuthor(Representation);

#[derive(Clone)]
enum Representation {
    Single(PostAuthorResponse),
    Shared(Arc<PreparedAuthor>),
}

struct PreparedAuthor {
    fields: PostAuthorResponse,
    json: Box<RawValue>,
}

impl From<PostAuthorResponse> for ResponseAuthor {
    fn from(fields: PostAuthorResponse) -> Self {
        // Single-post and feed responses keep their previous serialization path.
        Self(Representation::Single(fields))
    }
}

impl ResponseAuthor {
    pub(super) fn cached(fields: PostAuthorResponse) -> Self {
        // Only String and Option<String> fields, using serde's escaping.
        // No user-supplied JSON or unchecked RawValue is accepted.
        let json = serde_json::value::to_raw_value(&fields)
            .expect("post author contains only serializable strings");
        Self(Representation::Shared(Arc::new(PreparedAuthor {
            fields,
            json,
        })))
    }
}

impl Deref for ResponseAuthor {
    type Target = PostAuthorResponse;

    fn deref(&self) -> &Self::Target {
        match &self.0 {
            Representation::Single(fields) => fields,
            Representation::Shared(author) => &author.fields,
        }
    }
}

impl Serialize for ResponseAuthor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Representation::Single(fields) => fields.serialize(serializer),
            Representation::Shared(author) => author.json.serialize(serializer),
        }
    }
}
