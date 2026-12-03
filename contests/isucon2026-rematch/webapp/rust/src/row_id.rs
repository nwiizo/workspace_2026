//! P5（maintainer 14:15 の依頼 6）：新しい行（投稿・画像・RealMoji・コメント・友達申請・関係）の ID。
//! `ISUREAL_ROW_ID_V7=1` で UUIDv7（先頭 48 bit がミリ秒の時刻）にし、主キー・image_id の索引への挿入を右端に寄せる
//! （無作為な挿入が索引のページを散らし DataFileRead を増やしていた）。既定は従来の v4。
//! session token・secret_key・利用者 ID など推測されてはならない値や作成時刻を隠したい値には使わない（v4 のまま）。
use std::sync::LazyLock;

use uuid::Uuid;

static V7: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_ROW_ID_V7").is_ok_and(|value| value == "1"));

pub fn new_row_id() -> String {
    if *V7 { Uuid::now_v7() } else { Uuid::new_v4() }.to_string()
}
