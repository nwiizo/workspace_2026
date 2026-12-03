//! 利用者検索の文字列の正規化。API（user_read_api）とメモリ上の状態（state）の両方が使うので、
//! state が API のモジュールに依存して循環しないよう、ここに置く。

use unicode_normalization::UnicodeNormalization;

pub(crate) fn normalize_search_text(value: &str) -> String {
    caseless::default_case_fold_str(&value.nfc().collect::<String>())
        .nfc()
        .collect()
}
