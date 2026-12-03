    use super::*;

    // E506：作成の 201 の応答から、写しへ入れる画像 ID を読む（読めなければ入れない）
    #[test]
    fn created_image_id_reads_the_image_url_of_the_created_post() {
        let id = "01a1bf90-f3f5-758d-b7fc-776b93ee437e";
        let json =
            format!(r#"{{"id":"p","imageUrl":"/api/images/{id}?exp=1&sig=abc","caption":"x"}}"#);
        assert_eq!(created_image_id(json.as_bytes()), Some(id));
        assert_eq!(created_image_id(br#"{"imageUrl":"/api/other/x"}"#), None);
        assert_eq!(
            created_image_id(br#"{"imageUrl":"/api/images/not-a-uuid?exp=1"}"#),
            None
        );
        assert_eq!(created_image_id(b"not json"), None);
    }

    #[test]
    fn sign_mark_round_trips_the_signature_only_for_the_same_token_user_image_and_exp() {
        let id = "0198f2a0-0000-7000-8000-000000000001";
        let signature = crate::image_signature::compute_image_signature(&[7u8; 32], id, 7200);
        let value = sign_value("tok", "user-1", id, 7200, &signature).unwrap();
        let text = value.to_str().unwrap();
        assert_eq!(parse_sign(text, "tok", "user-1", id, 7200), Some(signature));
        assert!(parse_sign(text, "other", "user-1", id, 7200).is_none());
        assert!(parse_sign(text, "tok", "user-2", id, 7200).is_none());
        assert!(parse_sign(text, "tok", "user-1", "other-id", 7200).is_none());
        assert!(parse_sign(text, "tok", "user-1", id, 10800).is_none());
        assert!(parse_sign(&format!("{text};x"), "tok", "user-1", id, 7200).is_none());
        assert!(parse_sign("tok;user-1;id;7200;short", "tok", "user-1", "id", 7200).is_none());
    }

    #[test]
    fn mark_round_trips_only_with_the_same_token_and_length() {
        let value = mark(
            "tok",
            10,
            &Image {
                width: 640,
                height: 480,
            },
        )
        .unwrap();
        let text = value.to_str().unwrap();
        let image = parse_mark(text, "tok", 10).unwrap();
        assert_eq!((image.width, image.height), (640, 480));
        assert!(parse_mark(text, "other", 10).is_none());
        assert!(parse_mark(text, "tok", 11).is_none());
        assert!(parse_mark("tok;10;640", "tok", 10).is_none());
        assert!(parse_mark("tok;10;640;480;1", "tok", 10).is_none());
    }

    #[tokio::test]
    async fn first_image_follows_bind_selection() {
        let boundary = "XyZ";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\nhi\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"image\"\r\n\r\nnot-a-file\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\n\r\nFIRST\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"b.jpg\"\r\n\r\nSECOND\r\n\
             --{boundary}--\r\n"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}")).unwrap(),
        );
        let image = first_image(&headers, Bytes::from(body)).await.unwrap();
        assert_eq!(&image[..], b"FIRST");
    }
