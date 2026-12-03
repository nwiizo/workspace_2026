    use super::*;

    #[tokio::test]
    #[ignore = "requires concurrency=1, local-first=1, and no remote validators"]
    async fn non_jpeg_does_not_wait_for_validation_permit() {
        let permits = PERMITS
            .as_ref()
            .expect("run with ISUREAL_JPEG_CONCURRENCY=1");
        let held = permits.acquire().await.unwrap();
        let decode = decode(Bytes::from_static(&[0, 0]));
        tokio::pin!(decode);
        let before_release = futures_util::poll!(decode.as_mut());
        drop(held);
        match before_release {
            std::task::Poll::Ready(result) => assert!(result.is_err()),
            std::task::Poll::Pending => {
                assert!(
                    decode.await.is_err(),
                    "the eventual verdict must still reject"
                );
                panic!("non-JPEG waited for a full JPEG validation permit");
            }
        }
    }

    #[tokio::test]
    async fn decode_prefilter_preserves_acceptance() {
        let tiny = include_bytes!("../state/tiny.jpg").to_vec();
        let mut after_soi = tiny.clone();
        after_soi.splice(2..2, [0x12, 0, 0x34]);
        let mut large_body = tiny.clone();
        large_body.resize(4 * 1024 * 1024 + 1, 0);
        for data in [
            Vec::new(),
            vec![0xff],
            vec![0xff, 0xd9],
            vec![0, 0],
            b"ISUReal: this is not a JPEG".to_vec(),
            b"\0\0\0\x18ftypmp42".to_vec(),
            vec![0xff, 0xd8],
            vec![0xff, 0xd8, 0xff],
            tiny,
            after_soi,
            large_body,
        ] {
            let expected = outcome(validate_full(&data));
            assert_eq!(outcome(decode(Bytes::from(data)).await), expected);
        }
    }

    #[test]
    fn rejects_header_only_truncation() {
        let sample = include_bytes!("../state/tiny.jpg");
        let end = sample
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xda])
            .unwrap();
        let truncated = &sample[..end];
        assert!(validate_full(truncated).is_err());
        assert!(
            validate(truncated).is_err(),
            "SOF metadata alone must not accept a JPEG"
        );
        assert!(validate_entropy(truncated).is_err());
    }

    // 延長戦 12：ヘッダーだけの検査は、正しい JPEG を同じ寸法で受け、SOI が無い・SOF の前で切れた入力は拒否する
    // （SOS より後の破損は検出しない。それが全体の検査との違い）
    #[test]
    fn header_validation_accepts_valid_and_rejects_broken_headers() {
        let sample = include_bytes!("../state/tiny.jpg");
        let full = validate_full(sample).unwrap();
        let header = validate_header(sample).unwrap();
        assert_eq!((header.width, header.height), (full.width, full.height));
        assert!(validate_header(b"not a jpeg").is_err());
        let sof = sample
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xc0] || bytes == [0xff, 0xc2])
            .unwrap();
        assert!(validate_header(&sample[..sof + 4]).is_err());
    }

    #[test]
    fn entropy_validation_checks_markers_and_scan_data() {
        let sample = include_bytes!("../state/tiny.jpg");
        assert!(fast::validate(sample).is_some(), "exercise the fast path");
        let sof = sample.windows(2).position(|b| b == [0xff, 0xc0]).unwrap();
        let sos = sample.windows(2).position(|b| b == [0xff, 0xda]).unwrap();
        let scan_start =
            sos + 2 + usize::from(u16::from_be_bytes([sample[sos + 2], sample[sos + 3]]));
        let mut cases = vec![
            ("missing EOI", sample[..sample.len() - 2].to_vec()),
            ("scan cut", sample[..scan_start + 1].to_vec()),
            ("EOI before frame", vec![0xff, 0xd8, 0xff, 0xd9]),
        ];
        for (name, index, bytes) in [
            ("SOF length", sof + 2, &[0, 1][..]),
            ("zero width", sof + 7, &[0, 0][..]),
            ("SOS length", sos + 2, &[0, 1][..]),
            ("scan before frame", sof, &[0xff, 0xda][..]),
        ] {
            let mut broken = sample.to_vec();
            broken[index..index + bytes.len()].copy_from_slice(bytes);
            cases.push((name, broken));
        }
        for (name, data) in cases {
            assert!(fast::validate(&data).is_none(), "fast accepted {name}");
            assert!(
                validate_scaled(&data).is_err(),
                "fixture must be rejected: {name}"
            );
            assert!(validate_entropy(&data).is_err(), "combined accepted {name}");
        }
        // jpeg-decoder tolerates bytes after EOI; do not make the new path stricter.
        let mut trailing = sample.to_vec();
        trailing.extend_from_slice(b"trailing bytes");
        assert_eq!(
            outcome(validate_entropy(&trailing)),
            outcome(validate_full(&trailing))
        );
    }

    #[test]
    fn entropy_validation_keeps_scaled_fallback() {
        let sample = include_bytes!("../state/tiny.jpg");
        let mut unsupported = sample.to_vec();
        // The fast path defers MJPEG to jpeg-decoder, which accepts this AVI1 APP0
        // segment and retains the image's explicitly defined Huffman tables.
        unsupported.splice(2..2, [0xff, 0xe0, 0, 7, b'A', b'V', b'I', b'1', 0]);
        assert!(fast::validate(&unsupported).is_none());
        let expected = outcome(validate_scaled(&unsupported));
        assert!(
            expected.is_some(),
            "prove the fallback accepts a supported JPEG"
        );
        assert_eq!(outcome(validate_entropy(&unsupported)), expected);
    }

    #[test]
    fn entropy_validation_rejects_invalid_dc_category() {
        let mut broken = include_bytes!("../state/tiny.jpg").to_vec();
        let dht = broken.windows(2).position(|b| b == [0xff, 0xc4]).unwrap();
        assert_eq!(broken[dht + 4], 0, "first table is DC table zero");
        let symbols: usize = broken[dht + 5..dht + 21]
            .iter()
            .map(|&n| usize::from(n))
            .sum();
        // Keep the markers, lengths and Huffman code lengths intact. The table is
        // parsed successfully, but every decoded DC symbol has an invalid category.
        broken[dht + 21..dht + 21 + symbols].fill(12);
        let mut decoder = jpeg_decoder::Decoder::new(&broken[..]);
        decoder.read_info().unwrap();
        let error = decoder.decode().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("invalid DC difference magnitude category")
        );
        assert!(fast::validate(&broken).is_none());
        assert!(validate_scaled(&broken).is_err());
        assert!(validate_entropy(&broken).is_err());
    }

    #[test]
    fn entropy_validation_rejects_unsupported_color_transforms() {
        let sample = include_bytes!("../state/tiny.jpg");
        let sof = sample.windows(2).position(|b| b == [0xff, 0xc0]).unwrap();
        let sos = sample.windows(2).position(|b| b == [0xff, 0xda]).unwrap();
        for ids in [[1, 34, 35], [114, 103, 98]] {
            let mut broken = sample.to_vec();
            for (index, id) in ids.into_iter().enumerate() {
                broken[sof + 10 + 3 * index] = id;
                broken[sos + 5 + 2 * index] = id;
            }
            assert!(validate_full(&broken).is_err(), "unsupported color {ids:?}");
            assert!(validate_scaled(&broken).is_err());
            assert!(fast::validate(&broken).is_none());
            assert!(validate_entropy(&broken).is_err());
        }
    }

    fn outcome(result: Result<Image, Error>) -> Option<(u16, u16)> {
        result.ok().map(|image| (image.width, image.height))
    }

    fn samples() -> Vec<Vec<u8>> {
        let mut samples = vec![include_bytes!("../state/tiny.jpg").to_vec()];
        if let Ok(dir) = std::env::var("JPEG_SAMPLES_DIR") {
            for entry in std::fs::read_dir(dir).unwrap() {
                samples.push(std::fs::read(entry.unwrap().path()).unwrap());
            }
        }
        samples
    }

    // 受理・拒否と寸法が従来の全解像度の復号と一致する（切断・1バイトの破損・非 JPEG）
    #[test]
    fn scaled_validation_matches_full_decode() {
        let mut count = 0;
        let mut rejected = 0;
        let mut fast_accepted = 0;
        for sample in samples() {
            let mut cases = vec![sample.clone(), Vec::new(), b"not a jpeg".to_vec()];
            let step = (sample.len() / 300).max(1);
            for len in (0..sample.len()).step_by(step) {
                cases.push(sample[..len].to_vec());
            }
            for index in (0..sample.len()).step_by(step) {
                for value in [0x00, 0xff, sample[index] ^ 0x5a] {
                    let mut broken = sample.clone();
                    broken[index] = value;
                    cases.push(broken);
                }
            }
            for case in cases {
                let expected = outcome(validate_full(&case));
                assert_eq!(
                    outcome(validate_scaled(&case)),
                    expected,
                    "scaled len={}",
                    case.len()
                );
                assert_eq!(
                    outcome(validate_entropy(&case)),
                    expected,
                    "entropy len={}",
                    case.len()
                );
                for image in [
                    fast::validate_variant::<false>(&case),
                    fast::validate_variant::<true>(&case),
                ]
                .into_iter()
                .flatten()
                {
                    assert_eq!(
                        Some((image.width, image.height)),
                        expected,
                        "fast len={}",
                        case.len()
                    );
                    fast_accepted += 1;
                }
                count += 1;
                rejected += usize::from(expected.is_none());
            }
        }
        eprintln!(
            "jpeg cases: {count} (rejected {rejected}, fast accepted {fast_accepted} across two bit-reader variants)"
        );
        assert!(rejected > 0);
        assert!(fast_accepted > 0);
    }
    /// 案 8：受け手（asia2 のアプリの検証サービス）に、署名のまとまりの要求を 1 つ送って閉じる
    async fn send_prime_frame(accept_prime: bool, entries: &[crate::sign_prime::Entry]) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            super::remote::handle_with(&mut stream, accept_prime).await
        });
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(&crate::sign_prime::encode(entries))
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        server.await.unwrap().unwrap();
    }

    fn prime_entry(signature: [u8; 32]) -> crate::sign_prime::Entry {
        crate::sign_prime::Entry {
            key: vec![9u8; 32],
            image_id: uuid::Uuid::new_v4().to_string(),
            exp: 1_800_000_000,
            signature,
        }
    }

    // 案 8：接続元を限った受け手は、持ち主が送った署名をそのままキャッシュに入れ、以後は計算しない（わざと本物と違う値を
    // 送り、その値が返ることで確かめる）。接続元を限っていない受け手は受け入れず、従来どおり自前で計算する
    #[tokio::test]
    async fn prime_frames_fill_the_signature_cache_only_when_the_peer_is_restricted() {
        let primed = [prime_entry([7u8; 32]), prime_entry([8u8; 32])];
        send_prime_frame(true, &primed).await;
        for entry in &primed {
            assert_eq!(
                crate::image_signature::image_signature(&entry.key, &entry.image_id, entry.exp),
                entry.signature
            );
            // 画像 GET の検査は受け取った値を使わず、手元で計算した本物と比べる（偽の値で検査を通せない）
            assert_eq!(
                crate::image_signature::image_signature_for_verify(
                    &entry.key,
                    &entry.image_id,
                    entry.exp
                ),
                crate::image_signature::compute_image_signature(
                    &entry.key,
                    &entry.image_id,
                    entry.exp
                )
            );
        }
        let refused = prime_entry([7u8; 32]);
        send_prime_frame(false, std::slice::from_ref(&refused)).await;
        assert_eq!(
            crate::image_signature::image_signature(&refused.key, &refused.image_id, refused.exp),
            crate::image_signature::compute_image_signature(
                &refused.key,
                &refused.image_id,
                refused.exp
            )
        );
    }

    #[test]
    fn prime_frames_cap_the_batch_and_keep_old_requests_distinct() {
        let entries: Vec<_> = (0..300).map(|_| prime_entry([1u8; 32])).collect();
        let frame = crate::sign_prime::encode(&entries);
        let header = u32::from_be_bytes(frame[..4].try_into().unwrap());
        assert_eq!(
            header & crate::sign_prime::PRIME_FLAG,
            crate::sign_prime::PRIME_FLAG
        );
        assert_eq!(
            (header & !crate::sign_prime::PRIME_FLAG) as usize,
            crate::sign_prime::BATCH_LIMIT
        );
        // 1 件：鍵の長さ 1＋鍵 32＋ID の長さ 1＋ID 36＋exp 8＋署名 32
        assert_eq!(frame.len(), 4 + crate::sign_prime::BATCH_LIMIT * 110);
        // 本体の長さ（32MiB 未満）や署名の印とは重ならない
        const { assert!((32u32 << 20) < crate::sign_prime::PRIME_FLAG) };
        assert_eq!(crate::sign_prime::PRIME_FLAG & 0x8000_0000, 0);
    }

    // X6'：署名の材料を付けた要求では、送り先が検証と同時に署名を返す。頼まない要求は従来どおり
    #[tokio::test]
    async fn remote_validation_returns_the_signature_when_asked() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = super::remote::handle(&mut stream).await;
                });
            }
        });
        let data = Bytes::from(samples().into_iter().next().unwrap());
        let expect_ok = validate(&data).is_ok();
        let key = vec![7u8; 32];
        let id = uuid::Uuid::new_v4().to_string();
        let sign = SignRequest {
            key: key.clone(),
            image_id: id.clone(),
            exp: 1_800_000_000,
        };
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let len = data.len() as u32;
        let (result, signature) = super::remote::exchange(&mut stream, len, &data, Some(&sign))
            .await
            .unwrap();
        assert_eq!(result.is_ok(), expect_ok);
        if expect_ok {
            assert_eq!(
                signature.unwrap(),
                crate::image_signature::compute_image_signature(&key, &id, 1_800_000_000)
            );
        } else {
            assert!(signature.is_none());
        }
        let (result, signature) = super::remote::exchange(&mut stream, len, &data, None)
            .await
            .unwrap();
        assert_eq!(result.is_ok(), expect_ok);
        assert!(signature.is_none());
    }

    fn destination_at(addr: std::net::SocketAddr, inflight: usize) -> super::Destination {
        super::Destination {
            addr,
            inflight: tokio::sync::Semaphore::new(inflight),
            down_until_ms: std::sync::atomic::AtomicI64::new(0),
            pool: std::sync::Mutex::new(Vec::new()),
        }
    }

    // A2'（main の条件）：asia2 に頼んだ検査の署名で、正しい署名・改ざんした署名の判定が手元の計算と同じ。
    // 届かない・応答しない（上限超え）・同時数の上限では None（呼び出し側が手元で計算する）
    #[tokio::test]
    async fn verify_offload_matches_local_and_falls_back() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = super::remote::handle(&mut stream).await;
                });
            }
        });
        let key = vec![5u8; 32];
        let id = uuid::Uuid::new_v4().to_string();
        // ベンチが付ける秒単位の exp
        let exp = 1_794_210_507;
        let local = crate::image_signature::compute_image_signature(&key, &id, exp);
        let destinations = [destination_at(addr, 4)];
        let slow_enough = std::time::Duration::from_secs(5);
        let remote = super::verify_with(&destinations, slow_enough, &key, &id, exp)
            .await
            .expect("the validation service computes the signature");
        assert_eq!(remote, local);
        let mut tampered = local;
        tampered[0] ^= 1;
        for presented in [local, tampered] {
            assert_eq!(presented == remote, presented == local);
        }
        // 同じ接続で続けて頼める
        let other = super::verify_with(&destinations, slow_enough, &key, &id, exp + 1)
            .await
            .unwrap();
        assert_eq!(
            other,
            crate::image_signature::compute_image_signature(&key, &id, exp + 1)
        );

        // 同時数の上限（送信中の枠が 0）
        let full = [destination_at(addr, 0)];
        assert_eq!(
            super::verify_with(&full, slow_enough, &key, &id, exp).await,
            None
        );

        // 届かない（閉じた port）：None で、送り先をしばらく使わない
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let unreachable = [destination_at(closed, 4)];
        assert_eq!(
            super::verify_with(&unreachable, slow_enough, &key, &id, exp).await,
            None
        );
        assert!(!unreachable[0].available());

        // 応答しない：上限（20ms）で None
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        });
        let started = std::time::Instant::now();
        assert_eq!(
            super::verify_with(
                &[destination_at(silent_addr, 4)],
                *super::VERIFY_REMOTE_TIMEOUT,
                &key,
                &id,
                exp
            )
            .await,
            None
        );
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
    }

    // 延長戦 6：本体の無い署名だけの要求は、検証をせず手元と同じ署名を返し、同じ接続で続けて使える
    #[tokio::test]
    async fn signature_only_request_returns_the_local_signature() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = super::remote::handle(&mut stream).await;
                });
            }
        });
        let destination = super::Destination {
            addr,
            inflight: tokio::sync::Semaphore::new(4),
            down_until_ms: std::sync::atomic::AtomicI64::new(0),
            pool: std::sync::Mutex::new(Vec::new()),
        };
        for exp in [1_800_000_000, 1_800_003_600] {
            let sign = SignRequest {
                key: vec![9u8; 32],
                image_id: uuid::Uuid::new_v4().to_string(),
                exp,
            };
            let signature = super::remote::request_signature(&destination, &sign)
                .await
                .unwrap();
            assert_eq!(
                signature,
                crate::image_signature::compute_image_signature(&sign.key, &sign.image_id, exp)
            );
        }
        assert_eq!(destination.pool.lock().unwrap().len(), 1);
    }
