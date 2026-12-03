//! RealMoji の応答の形（作成・一覧・Memories・export で共通）
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::image_signature::signed_image_url;
use crate::realmoji::RealMoji;
use crate::relationship_list_api::{RelationshipUserResponse, new_relationship_user_response};
use crate::timefmt::rfc3339_nano;
use crate::user::User;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceRealMojiResponse {
    pub id: String,
    pub reactor: RelationshipUserResponse,
    pub reaction_type: String,
    pub image_url: String,
    #[serde(serialize_with = "rfc3339_nano")]
    pub created_at: DateTime<Utc>,
}

pub fn new_real_moji_response(reaction: &RealMoji, user: &User) -> ReplaceRealMojiResponse {
    ReplaceRealMojiResponse {
        id: reaction.id.clone(),
        reactor: new_relationship_user_response(user),
        reaction_type: reaction.reaction_type.clone(),
        image_url: signed_image_url(&user.image_key, &reaction.image_id),
        created_at: reaction.created_at,
    }
}
