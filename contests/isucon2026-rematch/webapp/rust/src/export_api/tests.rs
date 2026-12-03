    use std::io::Read;

    use super::*;

    fn build(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut zip = StoredZip::with_entries(entries.len());
        for (name, data) in entries {
            zip.add(name, Bytes::from(data.clone())).unwrap();
        }
        let (parts, len) = zip.finish().unwrap();
        let body: Vec<u8> = parts.concat();
        assert_eq!(body.len() as u64, len);
        body
    }

    #[test]
    fn stored_zip_reads_back_with_names_contents_and_order() {
        let image: Vec<u8> = (0..70_000).map(|i| (i % 251) as u8).collect();
        let entries = [
            ("images/000001.jpg", image.clone()),
            ("images/000002.jpg", Vec::new()),
            ("images/000003.jpg", b"\xff\xd8tiny".to_vec()),
            ("posts.json", b"[{\"id\":\"x\"}]\n".to_vec()),
        ];
        let body = build(&entries);
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
        assert_eq!(archive.len(), entries.len());
        for (i, (name, data)) in entries.iter().enumerate() {
            let mut file = archive.by_index(i).unwrap();
            assert_eq!(file.name().unwrap(), *name);
            assert_eq!(file.compression(), zip::CompressionMethod::Stored);
            assert_eq!(file.unix_mode(), Some(0o100_644));
            let mut read = Vec::new();
            // 読み終わりで CRC32 が照合される
            file.read_to_end(&mut read).unwrap();
            assert_eq!(&read, data);
        }
        let mut file = archive.by_name("posts.json").unwrap();
        let mut read = String::new();
        file.read_to_string(&mut read).unwrap();
        assert_eq!(read, "[{\"id\":\"x\"}]\n");
    }

    #[test]
    fn stored_zip_with_only_the_manifest_is_valid() {
        let body = build(&[("posts.json", b"[]\n".to_vec())]);
        let archive = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
        assert_eq!(archive.len(), 1);
    }

    #[test]
    fn stored_zip_keeps_the_image_bytes_without_copying() {
        let image = Bytes::from(vec![7_u8; 4096]);
        let mut zip = StoredZip::with_entries(1);
        zip.add("images/000001.jpg", image.clone()).unwrap();
        let (parts, _) = zip.finish().unwrap();
        assert_eq!(parts[1].as_ptr(), image.as_ptr());
    }
