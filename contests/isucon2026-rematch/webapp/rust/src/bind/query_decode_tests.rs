use super::*;

#[test]
fn query_decoding_preserves_text_bytes_errors_and_partial_pairs() {
    for (input, expected) in [
        ("", ""),
        ("1794330000", "1794330000"),
        ("日本語", "日本語"),
        ("a+b%2Bc", "a b+c"),
        ("%E6%97%A5%E6%9C%AC", "日本"),
        ("%00%7F", "\0\u{7f}"),
        ("%FF%FE", "��"),
        ("%E3%81", "�"),
        ("%E3%81x", "�x"),
        ("%2520", "%20"),
    ] {
        assert_eq!(query_unescape(input).unwrap(), expected, "{input:?}");
    }
    for (input, message) in [
        ("%", "invalid URL escape \"%\""),
        ("%4", "invalid URL escape \"%4\""),
        ("%GG", "invalid URL escape \"%GG\""),
        ("prefix%0x", "invalid URL escape \"%0x\""),
    ] {
        assert_eq!(query_unescape(input).unwrap_err(), message);
    }
    let parsed = query_params("x=first&x=second&bad=%GG&encoded%20key=a+b&skip=1;2&tail=ok");
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed["x"], ["first", "second"]);
    assert_eq!(parsed["encoded key"], ["a b"]);
    assert_eq!(parsed["tail"], ["ok"]);
    assert_eq!(
        parse_query("bad=%GG&skip=1;2").unwrap_err(),
        "invalid URL escape \"%GG\""
    );
    assert_eq!(
        parse_query("skip=1;2&bad=%GG").unwrap_err(),
        "invalid semicolon separator in query"
    );
}

// Frozen pre-change decoder, used only as the timing reference below.
fn original_unescape(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
                    .and_then(|hex| std::str::from_utf8(hex).ok());
                let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) else {
                    let end = (i + 3).min(bytes.len());
                    return Err(format!(
                        "invalid URL escape {:?}",
                        String::from_utf8_lossy(&bytes[i..end])
                    ));
                };
                decoded.push(byte);
                i += 3;
            }
            b'+' => {
                decoded.push(b' ');
                i += 1;
            }
            byte => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    Ok(String::from_utf8_lossy(&decoded).into_owned())
}

#[test]
#[ignore = "manual release comparison; query decoding only, no network"]
fn compare_query_decode() {
    use std::hint::black_box;
    let signature = "a".repeat(64);
    for (name, components) in [
        (
            "image",
            vec!["exp", "1794330000", "sig", signature.as_str()],
        ),
        ("month", vec!["month", "2026-11"]),
        ("escaped", vec!["username", "%E6%97%A5%E6%9C%AC+a%2Bb"]),
        ("invalid_utf8", vec!["name", "%FF%FE"]),
    ] {
        let run = |new| {
            let start = std::time::Instant::now();
            for _ in 0..100_000 {
                for input in &components {
                    black_box(if new {
                        query_unescape(black_box(input))
                    } else {
                        original_unescape(black_box(input))
                    })
                    .unwrap();
                }
            }
            start.elapsed().as_nanos() / 100_000
        };
        run(false);
        run(true);
        for pair in 0..5 {
            let (old, new) = if pair % 2 == 0 {
                (run(false), run(true))
            } else {
                let new = run(true);
                (run(false), new)
            };
            eprintln!("query_decode case={name} pair={pair} old_ns={old} new_ns={new}");
        }
    }
}
