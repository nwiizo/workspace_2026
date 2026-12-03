use super::*;

use hmac::{Hmac, Mac};

// Match the application's allocator, including the isolated maximum-RSS check.
#[global_allocator]
static TEST_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("sig-cache-test-{}", Uuid::new_v4())))
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn reference(key: &[u8], id: &str, exp: i64) -> [u8; 32] {
    let mut value = format!("{exp}:{id}").into_bytes();
    for _ in 0..1000 {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(&value);
        value = mac.finalize().into_bytes().to_vec();
    }
    value.try_into().unwrap()
}

fn sources() -> Vec<Source> {
    let mut sources = Vec::new();
    for image_id in [3, 2, 1] {
        for key in [[7; 32], [9; 32]] {
            sources.push(Source { image_id, key });
        }
    }
    sources
}

#[test]
fn precomputed_values_match_independent_hmac_and_bind_the_key() {
    let mut comparisons = 0;
    for exp in [1_800_000_000, 1_800_003_600] {
        let table = Table::build(
            exp,
            &sources(),
            crate::image_signature::compute_image_signature,
        );
        assert_eq!(table.records.len(), 6);
        for source in sources() {
            let id = Uuid::from_u128(source.image_id).to_string();
            assert_eq!(
                table.lookup(&source.key, &id),
                Some(reference(&source.key, &id, exp))
            );
            comparisons += 1;
        }
        assert_eq!(
            table.lookup(&[8; 32], &Uuid::from_u128(1).to_string()),
            None
        );
        assert_eq!(table.lookup(&[7; 32], "x"), None);
        assert_eq!(
            table.lookup(&[7; 32], &Uuid::from_u128(99).to_string()),
            None
        );
    }
    eprintln!("independent HMAC comparisons: {comparisons}");
}

#[test]
fn only_canonical_uuid_text_can_hit_the_table() {
    let id = "abcdef01-2345-6789-abcd-ef0123456789";
    assert!(canonical_uuid(id).is_some());
    assert_eq!(canonical_uuid(&id.to_uppercase()), None);
    assert_eq!(canonical_uuid(&id.replace('-', "")), None);
    assert_eq!(canonical_uuid("not-a-uuid"), None);
}

#[test]
fn signature_api_uses_loaded_tables_and_falls_back_for_other_keys_and_exp() {
    let exp = 9_000_000_000;
    let source = Source {
        image_id: 73_619,
        key: [19; 32],
    };
    let id = Uuid::from_u128(source.image_id).to_string();
    let expected = reference(&source.key, &id, exp);
    let table = Table::build(
        exp,
        &[source],
        crate::image_signature::compute_image_signature,
    );
    TABLES.write().unwrap().push(Arc::new(table));
    assert_eq!(lookup(&[19; 32], &id, exp), Some(expected));
    assert_eq!(
        crate::image_signature::image_signature(&[19; 32], &id, exp).to_vec(),
        expected
    );
    assert_eq!(
        crate::image_signature::image_signature(&[20; 32], &id, exp).to_vec(),
        reference(&[20; 32], &id, exp)
    );
    assert_eq!(
        crate::image_signature::image_signature(&[19; 32], &id, exp + 3600).to_vec(),
        reference(&[19; 32], &id, exp + 3600)
    );
    TABLES.write().unwrap().retain(|table| table.exp != exp);
}

#[test]
fn binary_roundtrip_permissions_and_record_size() {
    let directory = TestDirectory::new();
    let table = Table::build(
        3600,
        &sources(),
        crate::image_signature::compute_image_signature,
    );
    assert_eq!(
        read_table(&directory.0, table.exp).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    write_table(&directory.0, &table).unwrap();
    assert_eq!(read_table(&directory.0, table.exp).unwrap(), table);
    assert_eq!(std::mem::size_of::<Record>(), 52);
    assert_eq!(
        fs::metadata(table_path(&directory.0, table.exp))
            .unwrap()
            .len(),
        32 + 2 * 32 + 6 * 52 + 32
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&directory.0).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(table_path(&directory.0, table.exp))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let empty = Table {
        exp: 7200,
        keys: Vec::new(),
        records: Vec::new(),
        legacy: false,
        index: LookupIndex::new(&[], &[]),
    };
    write_table(&directory.0, &empty).unwrap();
    assert_eq!(read_table(&directory.0, 7200).unwrap(), empty);
}

#[test]
fn corrupt_truncated_and_wrong_exp_files_are_rejected() {
    let directory = TestDirectory::new();
    let table = Table::build(
        3600,
        &sources()[..1],
        crate::image_signature::compute_image_signature,
    );
    write_table(&directory.0, &table).unwrap();
    let path = table_path(&directory.0, 3600);
    let original = fs::read(&path).unwrap();
    for length in 0..original.len() {
        fs::write(&path, &original[..length]).unwrap();
        assert!(
            read_table(&directory.0, 3600).is_err(),
            "truncated length={length}"
        );
    }
    for index in [0, 8, 16, HEADER_SIZE, original.len() - 1] {
        let mut bytes = original.clone();
        bytes[index] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert!(read_table(&directory.0, 3600).is_err());
    }
    let mut bytes = original.clone();
    bytes.push(0);
    fs::write(&path, bytes).unwrap();
    assert!(read_table(&directory.0, 3600).is_err());
    fs::write(&path, &original).unwrap();
    fs::rename(&path, table_path(&directory.0, 7200)).unwrap();
    assert_eq!(
        read_table(&directory.0, 7200).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn unordered_tables_are_rejected_without_replacing_the_previous_file() {
    let directory = TestDirectory::new();
    let mut table = Table::build(
        3600,
        &sources(),
        crate::image_signature::compute_image_signature,
    );
    write_table(&directory.0, &table).unwrap();
    let original = fs::read(table_path(&directory.0, 3600)).unwrap();
    table.records.reverse();
    assert!(write_table(&directory.0, &table).is_err());
    assert_eq!(fs::read(table_path(&directory.0, 3600)).unwrap(), original);
    let mut invalid = original;
    let offset = HEADER_SIZE + table.keys.len() * 32;
    let first = invalid[offset..offset + RECORD_SIZE].to_vec();
    let second = invalid[offset + RECORD_SIZE..offset + 2 * RECORD_SIZE].to_vec();
    invalid[offset..offset + RECORD_SIZE].copy_from_slice(&second);
    invalid[offset + RECORD_SIZE..offset + 2 * RECORD_SIZE].copy_from_slice(&first);
    let end = invalid.len() - CHECKSUM_SIZE;
    let checksum: [u8; 32] = Sha256::digest(&invalid[..end]).into();
    invalid[end..].copy_from_slice(&checksum);
    fs::write(table_path(&directory.0, 3600), invalid).unwrap();
    assert!(read_table(&directory.0, 3600).is_err());
}

#[test]
fn readers_observe_complete_tables_during_atomic_replacement() {
    let directory = TestDirectory::new();
    let first = Table::build(
        3600,
        &sources()[..1],
        crate::image_signature::compute_image_signature,
    );
    let second = Table::build(
        3600,
        &sources(),
        crate::image_signature::compute_image_signature,
    );
    write_table(&directory.0, &first).unwrap();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            for _ in 0..100 {
                let table = read_table(&directory.0, 3600).unwrap();
                assert!(table == first || table == second);
                std::thread::yield_now();
            }
        });
        for index in 0..16 {
            write_table(&directory.0, if index % 2 == 0 { &second } else { &first }).unwrap();
        }
        reader.join().unwrap();
    });
}

#[cfg(target_os = "linux")]
#[test]
fn lowering_priority_is_local_to_the_worker_thread() {
    fn priority() -> i32 {
        unsafe extern "C" {
            fn getpriority(which: std::ffi::c_int, who: u32) -> std::ffi::c_int;
        }
        // SAFETY: no pointers; PRIO_PROCESS=0 and who=0 query the calling thread.
        unsafe { getpriority(0, 0) }
    }
    let original = priority();
    let worker = std::thread::spawn(|| {
        lower_priority();
        priority()
    })
    .join()
    .unwrap();
    assert_eq!(worker, 19);
    assert_eq!(priority(), original);
}

#[tokio::test]
#[ignore = "requires SIG_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn sources_include_deleted_posts_and_profiles_without_duplicate_keys() -> anyhow::Result<()> {
    let url = std::env::var("SIG_TEST_DATABASE_URL")?;
    let mut connection = PgConnection::connect(&url).await?;
    let schema = format!("sig_source_test_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&mut connection)
        .await?;
    sqlx::query(&format!("SET search_path TO {schema}"))
        .execute(&mut connection)
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&mut connection)
    .await?;
    let ids: Vec<_> = (1..=7).map(|id| Uuid::from_u128(id).to_string()).collect();
    sqlx::query("INSERT INTO users(id, username, secret_key_hash, display_name, region, profile_image_id) VALUES ('a','a',$1,'a','asia',$2), ('b','b',$3,'b','asia',$4)")
        .bind(hex::encode([7; 32])).bind(&ids[0]).bind(hex::encode([9; 32])).bind(&ids[3])
        .execute(&mut connection).await?;
    sqlx::query("INSERT INTO posting_windows(id,region,local_date,starts_at,on_time_deadline) VALUES ('w','asia','2026-11-07',now(),now())")
        .execute(&mut connection).await?;
    for (index, image_id) in ids.iter().enumerate().take(3) {
        sqlx::query("INSERT INTO posts(id,author_id,posting_window_id,image_id,visibility,location_kind,posted_at,deleted_at) VALUES ($1,$2,'w',$3,'friends','none',now(),CASE WHEN $4 THEN now() ELSE NULL END)")
            .bind(format!("post-{index}")).bind(if index == 2 { "b" } else { "a" })
            .bind(image_id).bind(index == 1).execute(&mut connection).await?;
    }
    for (index, image_id) in ids.iter().enumerate().skip(4) {
        sqlx::query("INSERT INTO realmojis(id,post_id,reactor_id,image_id,reaction_type,created_at,replaced_at,deleted_at) VALUES ($1,'post-0',$2,$3,'smile',now(),CASE WHEN $4 THEN now() ELSE NULL END,CASE WHEN $5 THEN now() ELSE NULL END)")
            .bind(format!("reaction-{index}")).bind(if index == 5 { "a" } else { "b" })
            .bind(image_id).bind(index == 5).bind(index == 6).execute(&mut connection).await?;
    }
    let found = fetch_sources(&mut connection).await?;
    assert_eq!(found.len(), 7);
    for (index, source) in found.iter().enumerate() {
        assert_eq!(source.image_id, u128::try_from(index + 1)?);
        assert_eq!(
            source.key,
            if index < 2 || index == 5 {
                [7; 32]
            } else {
                [9; 32]
            }
        );
    }
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut connection)
        .await?;
    connection.close().await?;
    Ok(())
}

// Encode the previous format independently of the new writer.
fn legacy_bytes(table: &Table) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"ISUSIG01");
    bytes.extend_from_slice(&table.exp.to_be_bytes());
    bytes.extend_from_slice(&(table.records.len() as u64).to_be_bytes());
    for record in &table.records {
        bytes.extend_from_slice(&record.image_id);
        bytes.extend_from_slice(&table.keys[record.key_index as usize]);
        bytes.extend_from_slice(&record.signature);
    }
    append_checksum(&mut bytes);
    bytes
}

fn append_checksum(bytes: &mut Vec<u8>) {
    let checksum = Sha256::digest(&*bytes);
    bytes.extend_from_slice(&checksum);
}

#[test]
fn legacy_table_is_verified_and_reuses_only_matching_exp_signatures() {
    use std::sync::atomic::AtomicUsize;
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn compute(key: &[u8], id: &str, exp: i64) -> [u8; 32] {
        CALLS.fetch_add(1, AtomicOrdering::Relaxed);
        reference(key, id, exp)
    }
    let directory = TestDirectory::new();
    fs::create_dir_all(&directory.0).unwrap();
    let (low, high) = if Sha256::digest([7; 32]) < Sha256::digest([9; 32]) {
        ([7; 32], [9; 32])
    } else {
        ([9; 32], [7; 32])
    };
    // Legacy records encounter the high dictionary key first, so the decoder
    // must remap indices after sorting the full fingerprints.
    let old_sources = [
        Source {
            image_id: 1,
            key: high,
        },
        Source {
            image_id: 2,
            key: low,
        },
    ];
    let original = Table::build(3600, &old_sources, reference);
    let bytes = legacy_bytes(&original);
    let path = directory.0.join("3600.bin");
    fs::write(&path, &bytes).unwrap();
    let old = read_table(&directory.0, 3600).unwrap();
    assert!(old.legacy);
    assert_eq!(old.records, original.records);
    assert_eq!(old.keys, original.keys);
    CALLS.store(0, AtomicOrdering::Relaxed);
    let expanded = Table::build_with_previous(3600, &sources(), compute, Some(&old)).unwrap();
    assert_eq!(CALLS.load(AtomicOrdering::Relaxed), 4);
    assert_eq!(expanded, Table::build(3600, &sources(), reference));
    CALLS.store(0, AtomicOrdering::Relaxed);
    let later = Table::build_with_previous(7200, &sources(), compute, Some(&old)).unwrap();
    assert_eq!(CALLS.load(AtomicOrdering::Relaxed), 6);
    assert_eq!(later, Table::build(7200, &sources(), reference));
    for length in 0..bytes.len() {
        fs::write(&path, &bytes[..length]).unwrap();
        assert!(read_table(&directory.0, 3600).is_err());
    }
    let mut corrupt = bytes.clone();
    corrupt[LEGACY_HEADER_SIZE + 48] ^= 1;
    fs::write(&path, corrupt).unwrap();
    assert!(read_table(&directory.0, 3600).is_err());
    let mut unordered = bytes;
    let offset = LEGACY_HEADER_SIZE;
    let first = unordered[offset..offset + LEGACY_RECORD_SIZE].to_vec();
    let second = unordered[offset + LEGACY_RECORD_SIZE..offset + 2 * LEGACY_RECORD_SIZE].to_vec();
    unordered[offset..offset + LEGACY_RECORD_SIZE].copy_from_slice(&second);
    unordered[offset + LEGACY_RECORD_SIZE..offset + 2 * LEGACY_RECORD_SIZE].copy_from_slice(&first);
    unordered.truncate(unordered.len() - CHECKSUM_SIZE);
    append_checksum(&mut unordered);
    fs::write(&path, unordered).unwrap();
    assert!(read_table(&directory.0, 3600).is_err());
}

#[test]
fn dictionary_bounds_order_and_declared_limits_are_rejected() {
    let directory = TestDirectory::new();
    let table = Table::build(3600, &sources(), reference);
    write_table(&directory.0, &table).unwrap();
    let path = table_path(&directory.0, 3600);
    let original = fs::read(&path).unwrap();
    let offset = HEADER_SIZE + table.keys.len() * 32;
    let mut cases = Vec::new();
    let mut bytes = original.clone();
    bytes[offset + 16..offset + 20].copy_from_slice(&(table.keys.len() as u32).to_be_bytes());
    cases.push(bytes);
    let mut bytes = original.clone();
    bytes[HEADER_SIZE..HEADER_SIZE + 32].copy_from_slice(&table.keys[1]);
    cases.push(bytes);
    let mut bytes = original.clone();
    bytes[24..32].copy_from_slice(&((MAX_KEYS + 1) as u64).to_be_bytes());
    cases.push(bytes);
    let mut bytes = original.clone();
    bytes[16..24].copy_from_slice(&((MAX_RECORDS + 1) as u64).to_be_bytes());
    cases.push(bytes);
    let mut bytes = original;
    bytes[..8].copy_from_slice(b"ISUSIG03");
    cases.push(bytes);
    for mut bytes in cases {
        bytes.truncate(bytes.len() - CHECKSUM_SIZE);
        append_checksum(&mut bytes);
        fs::write(&path, bytes).unwrap();
        assert!(read_table(&directory.0, 3600).is_err());
    }
}

#[test]
fn loader_keeps_current_only_reloads_legacy_and_drops_expired_before_failure() {
    let directory = TestDirectory::new();
    let old = Table::build(3600, &sources()[..2], reference);
    let full = Table::build(3600, &sources(), reference);
    let next = Table::build(7200, &sources(), reference);
    write_table(&directory.0, &old).unwrap();
    fs::remove_file(table_path(&directory.0, 3600)).unwrap();
    fs::write(directory.0.join("3600.bin"), legacy_bytes(&old)).unwrap();
    write_table(&directory.0, &next).unwrap();
    let tables = RwLock::new(Vec::new());
    refresh_current(&tables, &directory.0, 3600, 3600).unwrap();
    assert_eq!(tables.read().unwrap().len(), 1);
    assert!(tables.read().unwrap()[0].legacy);
    write_table(&directory.0, &full).unwrap();
    assert!(directory.0.join("3600.bin").exists());
    refresh_current(&tables, &directory.0, 3600, 3600).unwrap();
    assert_eq!(*tables.read().unwrap()[0], full);
    // A loaded V2 file needs no repeated file IO.
    fs::remove_file(table_path(&directory.0, 3600)).unwrap();
    refresh_current(&tables, &directory.0, 3600, 3600).unwrap();
    refresh_current(&tables, &directory.0, 7200, 3600).unwrap();
    assert_eq!(tables.read().unwrap().len(), 1);
    assert_eq!(*tables.read().unwrap()[0], next);
    assert!(refresh_current(&tables, &directory.0, 10800, 3600).is_err());
    assert!(tables.read().unwrap().is_empty());
    // Corrupt replacement must not expose a partial table.
    fs::write(table_path(&directory.0, 3600), legacy_bytes(&old)).unwrap();
    refresh_current(&tables, &directory.0, 3600, 3600).unwrap();
    let mut corrupt = legacy_bytes(&old);
    corrupt[..8].copy_from_slice(MAGIC);
    fs::write(table_path(&directory.0, 3600), corrupt).unwrap();
    assert!(refresh_current(&tables, &directory.0, 3600, 3600).is_err());
    assert!(tables.read().unwrap().is_empty());
}

#[test]
#[ignore = "allocates the maximum 2.2M-record table; run in its own process to measure RSS"]
fn maximum_table_streaming_load_and_bucket_switch() {
    let directory = TestDirectory::new();
    let mut keys = Vec::with_capacity(MAX_KEYS);
    for index in 0..MAX_KEYS {
        let mut key = [0; 32];
        key[..4].copy_from_slice(&(index as u32).to_be_bytes());
        keys.push(key);
    }
    let mut records = Vec::with_capacity(MAX_RECORDS);
    for index in 0..MAX_RECORDS {
        records.push(Record {
            image_id: (index as u128).to_be_bytes(),
            key_index: (index % MAX_KEYS) as u32,
            signature: [3; 32],
        });
    }
    let index = LookupIndex::new(&keys, &records);
    let mut table = Table {
        exp: 3600,
        keys,
        records,
        legacy: false,
        index,
    };
    write_table(&directory.0, &table).unwrap();
    table.exp = 7200;
    write_table(&directory.0, &table).unwrap();
    drop(table);
    let tables = RwLock::new(Vec::new());
    for exp in [3600, 7200, 3600] {
        refresh_current(&tables, &directory.0, exp, 3600).unwrap();
        let loaded = tables.read().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].exp, exp);
        assert_eq!(loaded[0].records.len(), MAX_RECORDS);
        assert_eq!(loaded[0].records.capacity(), MAX_RECORDS);
        assert_eq!(loaded[0].keys.len(), MAX_KEYS);
        assert_eq!(loaded[0].keys.capacity(), MAX_KEYS);
    }
    eprintln!(
        "maximum table payload bytes: {}",
        MAX_RECORDS * std::mem::size_of::<Record>() + MAX_KEYS * 32
    );
}

#[test]
fn worker_wakes_at_the_bucket_boundary_and_immediately_if_loading_crossed_it() {
    let expire_at = crate::image_signature::image_exp_at;
    for (timestamp, expected) in [
        (0, 30),
        (3550, 30),
        (3595, 5),
        (3599, 1),
        (3600, 30),
        (-1, 1),
    ] {
        assert_eq!(
            poll_delay(timestamp, expire_at(timestamp), expire_at),
            Duration::from_secs(expected)
        );
    }
    assert_eq!(poll_delay(3601, expire_at(3599), expire_at), Duration::ZERO);
}

// E574：区画と HashMap の索引で引いた結果は、全レコードで計算した署名と同じ（区画の両端・同じ画像の複数の鍵・無い組を含む）
#[test]
fn indexed_lookup_matches_every_record_and_misses_unknown_pairs() {
    fn fake(key: &[u8], id: &str, exp: i64) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[0] = key[0];
        out[1..17].copy_from_slice(&canonical_uuid(id).unwrap().to_be_bytes());
        out[17] = exp as u8;
        out
    }
    let mut sources = Vec::new();
    for i in 0..4000u128 {
        let image_id = i.wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835);
        sources.push(Source { image_id, key: [(i % 13) as u8 + 1; 32] });
        if i % 5 == 0 {
            sources.push(Source { image_id, key: [(i % 11) as u8 + 20; 32] });
        }
    }
    for image_id in [0, u128::MAX, 1u128 << 112, (1u128 << 112) - 1] {
        sources.push(Source { image_id, key: [7; 32] });
    }
    let table = Table::build(9, &sources, fake);
    for source in &sources {
        let id = Uuid::from_u128(source.image_id).to_string();
        assert_eq!(table.lookup(&source.key, &id), Some(fake(&source.key, &id, 9)));
    }
    let known = Uuid::from_u128(sources[0].image_id).to_string();
    assert_eq!(table.lookup(&[200; 32], &known), None);
    assert_eq!(table.lookup(&sources[0].key, &Uuid::from_u128(3).to_string()), None);
    assert_eq!(table.index.buckets.len(), (1 << BUCKET_BITS) + 1);
    assert_eq!(*table.index.buckets.last().unwrap() as usize, table.records.len());
}
