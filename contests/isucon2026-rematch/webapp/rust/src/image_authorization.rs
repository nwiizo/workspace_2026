//! 画像の閲覧可否の判定に要る値（持ち主のメモリの可否キャッシュと全履歴の索引が持ち、画像の GET が使う）
#[derive(Clone)]
pub(crate) struct ImageAuthorization {
    pub owner_user_id: String,
    pub secret_key_hash: String,
    pub media_type: String,
}
