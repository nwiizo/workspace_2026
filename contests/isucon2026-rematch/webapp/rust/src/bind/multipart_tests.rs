use super::*;

// Keep the previous implementation as the input/output oracle for this parser optimization.
async fn previous(
    parts: &Parts,
    body: Bytes,
) -> Result<(Values, HashMap<String, Vec<FileHeader>>), multer::Error> {
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .unwrap_or_default();
    let boundary = multer::parse_boundary(content_type)?;
    let stream = futures_util::stream::once(async move { Ok::<_, Infallible>(body) });
    let mut multipart = multer::Multipart::new(stream, boundary);
    let mut values = Values::new();
    let mut files: HashMap<String, Vec<FileHeader>> = HashMap::new();
    while let Some(field) = multipart.next_field().await? {
        let Some(name) = field
            .name()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let filename = field.file_name().unwrap_or_default().to_owned();
        let data = field.bytes().await?;
        if filename.is_empty() {
            values
                .entry(name)
                .or_default()
                .push(String::from_utf8_lossy(&data).into_owned());
        } else {
            files
                .entry(name)
                .or_default()
                .push(FileHeader { filename, retained_bytes: data.len(), data });
        }
    }
    Ok((values, files))
}

fn parts() -> Parts {
    Request::builder()
        .method(Method::POST)
        .uri("/api/posts")
        .header(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=TestBoundary",
        )
        .body(Body::empty())
        .unwrap()
        .into_parts()
        .0
}

fn fixture(fields: &[(&str, &[u8])]) -> Bytes {
    let mut body = Vec::new();
    for (headers, data) in fields {
        body.extend_from_slice(b"--TestBoundary\r\n");
        body.extend_from_slice(headers.as_bytes());
        body.extend_from_slice(b"\r\n\r\n");
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--TestBoundary--\r\n");
    body.into()
}

type ComparedForm = (Values, HashMap<String, Vec<(String, Bytes)>>);

fn normalize(
    result: Result<(Values, HashMap<String, Vec<FileHeader>>), multer::Error>,
) -> Result<ComparedForm, String> {
    result
        .map(|(values, files)| {
            (
                values,
                files
                    .into_iter()
                    .map(|(name, files)| {
                        (
                            name,
                            files.into_iter().map(|f| (f.filename, f.data)).collect(),
                        )
                    })
                    .collect(),
            )
        })
        .map_err(|err| err.to_string())
}

async fn equivalent(body: Bytes) {
    let parts = parts();
    assert_eq!(
        normalize(multipart_form(&parts, body.clone()).await),
        normalize(previous(&parts, body.clone()).await),
        "body={body:?}"
    );
}

struct TrackedBody {
    bytes: Bytes,
    dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl AsRef<[u8]> for TrackedBody {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for TrackedBody {
    fn drop(&mut self) {
        self.dropped.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tokio::test]
async fn uploaded_slice_does_not_hide_an_oversized_multipart_body_in_recent_cache() {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    let dropped = Arc::new(AtomicBool::new(false));
    let body = Bytes::from_owner(TrackedBody {
        bytes: fixture(&[
            ("Content-Disposition: form-data; name=\"image\"; filename=\"small.jpg\"", b"small-image"),
            ("Content-Disposition: form-data; name=\"unused\"; filename=\"large.bin\"", &[b'x'; 16 * 1024]),
        ]),
        dropped: dropped.clone(),
    });
    let (_, files) = multipart_form(&parts(), body).await.unwrap();
    let image = &files["image"][0];
    let mut recent = crate::image_cache::RecentBodies::new(8 * 1024);
    recent.insert_retained("image", image.open(), image.retained_bytes());
    drop(files);
    assert!(dropped.load(Ordering::SeqCst), "cache retained the oversized original body");
    assert!(recent.get("image").is_none());
    assert_eq!(recent.bytes(), 0);
}

#[tokio::test]
async fn multipart_file_data_shares_received_body() {
    let body = fixture(&[
        ("Content-Disposition: form-data; name=\"caption\"", b"hello"),
        (
            "Content-Disposition: form-data; name=\"image\"; filename=\"front.jpg\"\r\nContent-Type: image/jpeg",
            b"JPEG-front-data",
        ),
        (
            "Content-Disposition: form-data; name=\"image\"; filename=\"back.jpg\"",
            b"JPEG-back-data",
        ),
    ]);
    equivalent(body.clone()).await;
    let (values, files) = multipart_form(&parts(), body.clone()).await.unwrap();
    assert_eq!(values["caption"], ["hello"]);
    assert_eq!(files["image"].len(), 2);
    for file in &files["image"] {
        let data = file.open();
        let offset = body
            .windows(data.len())
            .position(|bytes| bytes == data)
            .unwrap();
        assert_eq!(
            data.as_ptr(),
            body[offset..].as_ptr(),
            "file bytes must share the received allocation"
        );
        assert_eq!(file.retained_bytes(), body.len());
    }
}

#[tokio::test]
async fn cached_slice_is_shared_and_original_body_is_released_on_clear() {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    let dropped = Arc::new(AtomicBool::new(false));
    let body = Bytes::from_owner(TrackedBody {
        bytes: fixture(&[(
            "Content-Disposition: form-data; name=\"image\"; filename=\"small.jpg\"",
            b"small-image",
        )]),
        dropped: dropped.clone(),
    });
    let body_len = body.len();
    let (_, files) = multipart_form(&parts(), body).await.unwrap();
    let image = files["image"][0].clone();
    drop(files);
    let mut recent = crate::image_cache::RecentBodies::new(body_len);
    recent.insert_retained("image", image.open(), image.retained_bytes());
    assert_eq!(recent.get("image").unwrap().as_ptr(), image.open().as_ptr());
    drop(image);
    assert!(!dropped.load(Ordering::SeqCst));
    assert_eq!(recent.bytes(), body_len);
    recent.clear();
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn fallback_file_accounts_its_owned_payload() {
    // Preamble bypasses the slice parser; multer owns each extracted payload.
    let mut body = b"ignored preamble\r\n".to_vec();
    body.extend_from_slice(&fixture(&[(
        "Content-Disposition: form-data; name=\"image\"; filename=\"small.jpg\"",
        b"small-image",
    )]));
    let body = Bytes::from(body);
    assert!(multipart_body::split(&body, "TestBoundary").is_none());
    let (_, files) = multipart_form(&parts(), body).await.unwrap();
    let image = &files["image"][0];
    assert_eq!(image.retained_bytes(), image.open().len());
}

#[tokio::test]
async fn multipart_matches_previous_for_headers_boundaries_and_truncation() {
    for fields in [
        vec![(
            "Content-Disposition: form-data; name=\"image\"; filename=\"empty.jpg\"",
            b"".as_slice(),
        )],
        vec![
            (
                "Content-Disposition: form-data; name=\"x\"",
                b"one".as_slice(),
            ),
            (
                "Content-Disposition: form-data; name=\"x\"",
                b"two".as_slice(),
            ),
            (
                "Content-Disposition: form-data; name=\"x\"; filename=\"\"",
                b"\xff\x00\xfe".as_slice(),
            ),
        ],
        vec![
            (
                "Content-Disposition: form-data; name=\"\"; filename=\"skip.jpg\"",
                b"ignored".as_slice(),
            ),
            ("Content-Type: image/jpeg", b"ignored".as_slice()),
            (
                "Content-Disposition: form-data; name=\"image\"; filename=\"x.jpg\"",
                b"last".as_slice(),
            ),
        ],
        vec![(
            "content-disposition: form-data; name=unquoted; filename=plain.jpg\r\nX-Extra: present",
            b"\r\n--TestBoundar\r\n--testboundary".as_slice(),
        )],
        vec![(
            "Content-Disposition: form-data; name=\"a; b\"; filename=\"x\\\"y.jpg\"",
            b"data\r\n".as_slice(),
        )],
        vec![(
            "Content-Disposition: form-data; name=\"x\"\r\nContent-Disposition: form-data; name=\"y\"; filename=\"x.jpg\"",
            b"data".as_slice(),
        )],
        vec![(
            "Content-Disposition: form-data; name=\"image\"; filename=\"x.jpg\"",
            b"embedded\r\n--TestBoundaryX\r\nmore".as_slice(),
        )],
        vec![(
            "Content-Disposition: form-data; name=\"image\"; filename=\"x.jpg\"",
            b"embedded\r\n--TestBoundary--suffix".as_slice(),
        )],
    ] {
        equivalent(fixture(&fields)).await;
    }
    let body = fixture(&[(
        "Content-Disposition: form-data; name=\"image\"; filename=\"x.jpg\"",
        b"JPEG\0data\r\n",
    )]);
    for end in 0..=body.len() {
        equivalent(body.slice(..end)).await;
    }
    for index in 0..body.len() {
        for replacement in [0, b'\r', b'\n', b'-', b' ', b'\t', b':', 0xff] {
            let mut changed = body.to_vec();
            changed[index] = replacement;
            equivalent(changed.into()).await;
        }
    }
    let mut preamble = b"ignored preamble\r\n".to_vec();
    preamble.extend_from_slice(&body);
    equivalent(preamble.into()).await;
    let mut epilogue = body.to_vec();
    epilogue.extend_from_slice(b"ignored epilogue\0");
    equivalent(epilogue.into()).await;
    equivalent(Bytes::from_static(b"--TestBoundary--\r\n")).await;
}

#[tokio::test]
async fn multipart_large_body_and_unusual_framing_keep_previous_results() {
    let image = vec![0x55; 32 * 1024 * 1024];
    let body = fixture(&[(
        "Content-Disposition: form-data; name=\"image\"; filename=\"large.jpg\"",
        &image,
    )]);
    drop(image);
    equivalent(body.clone()).await;
    let (_, files) = multipart_form(&parts(), body.clone()).await.unwrap();
    let file = files["image"][0].open();
    let start = body.as_ptr() as usize;
    assert!((start..start + body.len()).contains(&(file.as_ptr() as usize)));
    assert_eq!(file.len(), 32 * 1024 * 1024);

    // The optimization's metadata limits must fall back, never reject requests.
    let long_header = format!(
        "Content-Disposition: form-data; name=\"x\"\r\nX-Large: {}",
        "x".repeat(64 * 1024)
    );
    let body = fixture(&[(&long_header, b"kept")]);
    assert!(multipart_body::split(&body, "TestBoundary").is_none());
    equivalent(body).await;
    let fields = vec![
        (
            "Content-Disposition: form-data; name=\"x\"",
            b"value".as_slice()
        );
        1025
    ];
    let body = fixture(&fields);
    assert!(multipart_body::split(&body, "TestBoundary").is_none());
    equivalent(body).await;
    equivalent(Bytes::from_static(b"--TestBoundary \t\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\nvalue\r\n--TestBoundary-- \t\r\n")).await;
}

#[tokio::test]
#[ignore = "local performance comparison, no database or network"]
async fn compare_multipart_body_copy_cost() {
    let parts = parts();
    for size in [48 * 1024, 256 * 1024, 2 * 1024 * 1024] {
        let image = vec![0x55; size];
        let body = fixture(&[
            (
                "Content-Disposition: form-data; name=\"image\"; filename=\"front.jpg\"\r\nContent-Type: image/jpeg",
                &image,
            ),
            (
                "Content-Disposition: form-data; name=\"latitude\"",
                b"35.123456",
            ),
        ]);
        for sample in 0..10 {
            let order = if sample % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            };
            for optimized in order {
                let started = std::time::Instant::now();
                for _ in 0..100 {
                    let parsed = if optimized {
                        multipart_form(&parts, body.clone()).await
                    } else {
                        previous(&parts, body.clone()).await
                    }
                    .unwrap();
                    assert_eq!(parsed.1["image"][0].data.len(), size);
                    std::hint::black_box(parsed);
                }
                eprintln!(
                    "multipart size={size} optimized={optimized} sample={sample} ns={:.2}",
                    started.elapsed().as_nanos() as f64 / 100.0
                );
            }
        }
    }
}
