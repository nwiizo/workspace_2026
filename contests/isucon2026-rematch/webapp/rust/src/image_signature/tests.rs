    use base64::Engine as _;

    use super::*;

    #[test]
    fn allocation_free_checks_match_the_string_checks() {
        for text in [
            "0", "-0", "00", "+0", "5", "+5", "05", "-5", "-05", "1700000000", "01700000000",
            "9223372036854775807", "-9223372036854775808", "9223372036854775808", "", "-", "+",
            "1e3", " 5", "5 ",
        ] {
            let old = text
                .parse::<i64>()
                .ok()
                .filter(|exp| exp.to_string() == text);
            assert_eq!(canonical_exp(text), old, "{text:?}");
        }

        let mut sigs = vec![
            String::new(),
            "A".repeat(43),
            "A".repeat(42) + "B",
            "A".repeat(42) + "E",
            "A".repeat(44),
            "A".repeat(42) + "=",
            "A".repeat(42) + "+",
            "_".repeat(43),
            "-".repeat(42) + "w",
        ];
        for seed in 0u8..64 {
            let bytes: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(37).wrapping_add(seed)).collect();
            sigs.push(URL_SAFE_NO_PAD.encode(&bytes));
            sigs.push(URL_SAFE_NO_PAD.encode(&bytes[..31]));
        }
        for text in &sigs {
            let old = URL_SAFE_NO_PAD
                .decode(text)
                .ok()
                .filter(|sig| sig.len() == 32 && URL_SAFE_NO_PAD.encode(sig) == *text);
            assert_eq!(decode_signature(text).map(|sig| sig.to_vec()), old, "{text:?}");
        }

        for hash in ["ab".repeat(32), "AB".repeat(32), "ab".repeat(31), "ab".repeat(33), "zz".repeat(32), "a".repeat(63)] {
            let old = hex::decode(&hash).ok().filter(|key| key.len() == 32);
            assert_eq!(image_signing_key_bytes(&hash).ok().map(|key| key.to_vec()), old, "{hash:?}");
        }
    }

    #[test]
    fn signed_url_preserves_escaping_expiration_and_signature() {
        let key = [71u8; 32];
        for (id, escaped) in [
            (
                "850d0839-b8a6-45bf-890c-53bb7a661b5f",
                "850d0839-b8a6-45bf-890c-53bb7a661b5f",
            ),
            ("/x? #é", "%2Fx%3F%20%23%C3%A9"),
            ("a-_.~$&+:=@", "a-_.~$&+:=@"),
        ] {
            let before = Utc::now().timestamp();
            let url = signed_image_url(&key, id);
            let after = Utc::now().timestamp();
            let (path, query) = url.split_once("?exp=").unwrap();
            assert_eq!(path, format!("/api/images/{escaped}"));
            let (exp, signature) = query.split_once("&sig=").unwrap();
            let exp: i64 = exp.parse().unwrap();
            assert!((image_exp_at(before)..=image_exp_at(after)).contains(&exp));
            assert_eq!(signature.len(), 43);
            assert_eq!(
                URL_SAFE_NO_PAD.decode(signature).unwrap(),
                compute_image_signature(&key, id, exp)
            );
        }
    }

    #[test]
    #[ignore = "release microbenchmark; no DB required"]
    fn compare_signed_url_formatting() {
        use std::hint::black_box;
        use std::time::Instant;

        let key = [72u8; 32];
        let id = "850d0839-b8a6-45bf-890c-53bb7a661b5f";
        let original = |key: &[u8], id: &str| {
            let exp = image_exp_at(Utc::now().timestamp());
            format!(
                "/api/images/{}?exp={}&sig={}",
                utf8_percent_encode(id, PATH_SEGMENT),
                exp,
                URL_SAFE_NO_PAD.encode(image_signature(key, id, exp))
            )
        };
        assert_eq!(original(&key, id), signed_image_url(&key, id));
        const CALLS: u32 = 500_000;
        for sample in 0..7 {
            // 順番を交互にし、両方とも署名キャッシュが温まった状態で比べる。
            for improved in [sample % 2 == 0, sample % 2 != 0] {
                let started = Instant::now();
                for _ in 0..CALLS {
                    black_box(if improved {
                        signed_image_url(black_box(&key), black_box(id))
                    } else {
                        original(black_box(&key), black_box(id))
                    });
                }
                eprintln!(
                    "signed_url sample={sample} improved={improved} ns_per_call={:.1}",
                    started.elapsed().as_nanos() as f64 / f64::from(CALLS)
                );
            }
        }
    }

    #[test]
    fn expiration_uses_hour_buckets() {
        assert_eq!(image_exp_at(0), 86_400);
        assert_eq!(image_exp_at(3599), 86_400);
        assert_eq!(image_exp_at(3600), 90_000);
        assert_eq!(image_exp_at(-1), 82_800);
        for timestamp in [0, 1, 3599, 3600, 86_399, 1_800_000_000] {
            let exp = image_exp_at(timestamp);
            assert_eq!(exp.rem_euclid(3600), 0);
            assert!(exp <= timestamp + 86_400);
            assert!(exp > timestamp + 86_400 - 3600);
        }
    }

    #[test]
    fn verify_misses_are_split_by_origin() {
        let v4 = crate::image_pack::canonical_uuid("665250d8-5057-4272-af01-1d5346fe921a").unwrap();
        let v7 = crate::image_pack::canonical_uuid("019a6b2e-1c3d-7f00-8a00-0123456789ab").unwrap();
        let reason = |id, exp, pending, issued| verify_miss_reason(id, exp, pending, issued, 100);
        assert_eq!(reason(v7, 100, true, Some(100)), VerifyMiss::Pending);
        assert_eq!(reason(v7, 100, false, Some(100)), VerifyMiss::Evicted);
        assert_eq!(reason(v7, 100, false, Some(200)), VerifyMiss::OtherExp);
        assert_eq!(reason(v7, 100, false, None), VerifyMiss::ForeignNew);
        assert_eq!(reason(v4, 90, false, None), VerifyMiss::InitialStaleExp);
        assert_eq!(reason(v4, 100, false, None), VerifyMiss::InitialCurrentExp);
    }

    #[test]
    fn issued_and_pending_are_recorded_for_the_verify_breakdown() {
        let id = "019a6b2e-1c3d-7f00-8a00-0000000000c1";
        let value = crate::image_pack::canonical_uuid(id).unwrap();
        prime(&[9u8; 32], id, 4242, [1u8; 32]);
        assert_eq!(
            issued_shard(value).lock().unwrap().get(&value).copied(),
            Some(4242)
        );
        sign_pending(id);
        assert!(PENDING.lock().unwrap().contains(&value));
        assert!(is_sign_pending(id));
        sign_settled(id);
        assert!(!PENDING.lock().unwrap().contains(&value));
        assert!(!is_sign_pending(id));
    }

    // N6：12h 刻みでも exp は 12h より先・24h 以内で、刻みの中では 1 つに固定される
    #[test]
    fn half_day_steps_keep_one_exp_within_the_lifetime() {
        let step = IMAGE_URL_EXP_STEP_MAX;
        let start = 1_794_204_000; // 2026-11-09 06:00 UTC（15:00 JST）
        let exp = exp_in_steps(start, step);
        assert_eq!(exp.rem_euclid(step), 0);
        for timestamp in (start..start + 4 * 3600).step_by(61) {
            // 走行（数分）を何本もまたいでも同じ値
            assert_eq!(exp_in_steps(timestamp, step), exp);
        }
        for timestamp in [0, 1, 43_199, 43_200, 86_399, start, start + 21_599] {
            let exp = exp_in_steps(timestamp, step);
            assert!(exp <= timestamp + 86_400);
            assert!(exp > timestamp + 43_200);
        }
        // 既定（環境変数なし）は従来の 1 時間刻み
        assert_eq!(image_exp_step(), IMAGE_URL_EXP_STEP);
    }

    // 元の実装（毎回鍵を設定）と一致することを確かめる
    fn reference(key: &[u8], image_id: &str, exp: i64) -> Vec<u8> {
        let mut value = format!("{exp}:{image_id}").into_bytes();
        for _ in 0..IMAGE_SIGNATURE_ITERATIONS {
            let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
            mac.update(&value);
            value = mac.finalize().into_bytes().to_vec();
        }
        value
    }

    #[test]
    fn matches_reference_implementation() {
        let key = [7u8; 32];
        for (id, exp) in [
            ("850d0839-b8a6-45bf-890c-53bb7a661b5f", 1_800_000_000),
            ("x", 0),
        ] {
            assert_eq!(
                compute_image_signature(&key, id, exp).to_vec(),
                reference(&key, id, exp)
            );
            assert_eq!(
                image_signature(&key, id, exp).to_vec(),
                reference(&key, id, exp)
            );
            assert_eq!(
                image_signature(&key, id, exp).to_vec(),
                reference(&key, id, exp)
            );
        }
    }

    // キャッシュは鍵・ID・exp のどれが違っても別の組として引き、prime で入れた値を返す
    #[test]
    fn cache_distinguishes_key_id_and_exp() {
        let id = "850d0839-b8a6-45bf-890c-53bb7a661b5f";
        let other = "850d0839-b8a6-45bf-890c-53bb7a661b60";
        let a = image_signature(&[1u8; 32], id, 3600);
        assert_eq!(a, compute_image_signature(&[1u8; 32], id, 3600));
        assert_ne!(a, image_signature(&[2u8; 32], id, 3600));
        assert_ne!(a, image_signature(&[1u8; 32], other, 3600));
        assert_ne!(a, image_signature(&[1u8; 32], id, 7200));
        assert_eq!(a, image_signature(&[1u8; 32], id, 3600));
        // prime した組は計算せずにその値を返す（事前計算に無い組）
        let primed = [9u8; 32];
        prime(&[3u8; 32], other, 7200, primed);
        assert_eq!(image_signature(&[3u8; 32], other, 7200), primed);
        // 鍵が 32 バイトでない・ID が UUID でない組はキャッシュせず正しく計算する
        assert_eq!(
            image_signature(&[4u8; 16], id, 3600),
            compute_image_signature(&[4u8; 16], id, 3600)
        );
        assert_eq!(
            image_signature(&[4u8; 32], "not-a-uuid", 3600),
            compute_image_signature(&[4u8; 32], "not-a-uuid", 3600)
        );
        assert!(CacheKey::new(&[4u8; 32], "not-a-uuid", 3600).is_none());
        assert!(CacheKey::new(&[4u8; 16], id, 3600).is_none());
        let cache_key = CacheKey::new(&[4u8; 32], id, 3600).unwrap();
        assert!(cache_key.shard() < SIGNATURE_SHARDS);
    }
