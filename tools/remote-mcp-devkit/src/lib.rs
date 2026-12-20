pub mod cleanup;
pub mod cli;
pub mod client_dance;
pub mod config;
pub mod doctor;
pub mod mock_as;
pub mod oauth_code;
pub mod pkce;
pub mod proxy;
pub mod smoke;
pub mod state;
pub mod tls;

fn preview(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(max_bytes);
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::preview;

    #[test]
    fn preview_never_extends_the_byte_limit_to_finish_a_character() {
        assert_eq!(preview("abc", 3), "abc");
        assert_eq!(preview("abcde", 3), "abc…");
        assert_eq!(preview("0123456789界", 12), "0123456789…");
        assert_eq!(preview("界", 0), "…");
    }
}
