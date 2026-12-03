use super::*;

fn buckets<const BITS: u32>(records: &[Record]) -> Vec<u32> {
    let mut buckets = vec![0; (1 << BITS) + 1];
    for record in records {
        buckets[(u128::from_be_bytes(record.image_id) >> (128 - BITS)) as usize + 1] += 1;
    }
    for i in 1..buckets.len() {
        buckets[i] += buckets[i - 1];
    }
    buckets
}

// Same lookup operation and record layout, varying only the prefix width.
fn lookup<const BITS: u32>(
    table: &Table,
    buckets: &[u32],
    key: &[u8],
    id: &str,
) -> Option<[u8; 32]> {
    let image_id = canonical_uuid(id)?;
    let key_index = *table.index.key_index.get(&key_hash(key))?;
    let bucket = (image_id >> (128 - BITS)) as usize;
    let records = table
        .records
        .get(*buckets.get(bucket)? as usize..*buckets.get(bucket + 1)? as usize)?;
    let index = records
        .binary_search_by(|record| {
            u128::from_be_bytes(record.image_id)
                .cmp(&image_id)
                .then_with(|| record.key_index.cmp(&key_index))
        })
        .ok()?;
    Some(records[index].signature)
}

fn fixture(images: usize, key_count: u32) -> (Table, Vec<[u8; 32]>) {
    let raw_keys: Vec<_> = (0..key_count)
        .map(|n| {
            let mut key = [19; 32];
            key[..4].copy_from_slice(&n.to_le_bytes());
            key
        })
        .collect();
    let keys: Vec<[u8; 32]> = raw_keys
        .iter()
        .map(|key| Sha256::digest(key).into())
        .collect();
    let record = |id: u128, key_index: u32| {
        let mut signature = [23; 32];
        signature[..16].copy_from_slice(&id.to_be_bytes());
        signature[16..20].copy_from_slice(&key_index.to_le_bytes());
        Record {
            image_id: id.to_be_bytes(),
            key_index,
            signature,
        }
    };
    let mut records = Vec::with_capacity(images + images / 64 + 16);
    for n in 0..images {
        let id = (n as u128 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835);
        let key = (n % raw_keys.len()) as u32;
        records.push(record(id, key));
        if n % 64 == 0 {
            records.push(record(id, (key + 1) % raw_keys.len() as u32));
        }
    }
    for id in [
        0,
        u128::MAX,
        1u128 << 110,
        (1u128 << 110) - 1,
        1u128 << 108,
        (1u128 << 108) - 1,
    ] {
        records.push(record(id, 0));
        records.push(record(id, 1));
    }
    records.sort_unstable_by(record_order);
    let index = LookupIndex::new(&keys, &records);
    (
        Table {
            exp: 9,
            keys,
            records,
            legacy: false,
            index,
        },
        raw_keys,
    )
}

#[test]
fn prefix_widths_preserve_hits_misses_and_duplicate_image_keys() {
    let (table, keys) = fixture(4000, 1024);
    let narrow = buckets::<16>(&table.records);
    let medium = buckets::<18>(&table.records);
    let wide = buckets::<20>(&table.records);
    assert_eq!(buckets::<BUCKET_BITS>(&table.records), table.index.buckets);
    for record in &table.records {
        let id = Uuid::from_u128(u128::from_be_bytes(record.image_id)).to_string();
        for key in [
            &keys[record.key_index as usize],
            &keys[(record.key_index as usize + 17) % keys.len()],
            &[0; 32],
        ] {
            let expected = table.lookup(key, &id);
            assert_eq!(lookup::<16>(&table, &narrow, key, &id), expected);
            assert_eq!(lookup::<18>(&table, &medium, key, &id), expected);
            assert_eq!(lookup::<20>(&table, &wide, key, &id), expected);
        }
    }
    for id in [
        "bad",
        "00000000000000000000000000000000",
        "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
    ] {
        assert_eq!(lookup::<20>(&table, &wide, &keys[0], id), None);
    }
}

#[test]
#[ignore = "isolated 1.83M-record signature index comparison; no real keys or HMAC work"]
fn compare_real_scale_prefix_widths() {
    let (table, keys) = fixture(1_800_000, MAX_KEYS as u32);
    let narrow = buckets::<16>(&table.records);
    let medium = buckets::<18>(&table.records);
    let wide = buckets::<20>(&table.records);
    let queries: Vec<_> = (0..500_000usize)
        .map(|n| {
            let record = &table.records[(n * 104729) % table.records.len()];
            let id = Uuid::from_u128(u128::from_be_bytes(record.image_id)).to_string();
            let key_index = if n % 20 == 0 {
                (record.key_index as usize + 17) % keys.len()
            } else {
                record.key_index as usize
            };
            (id, keys[key_index])
        })
        .collect();
    for (id, key) in &queries {
        let expected = table.lookup(key, id);
        assert_eq!(lookup::<16>(&table, &narrow, key, id), expected);
        assert_eq!(lookup::<18>(&table, &medium, key, id), expected);
        assert_eq!(lookup::<20>(&table, &wide, key, id), expected);
    }
    eprintln!(
        "bucket_fixture records={} keys={} record_bytes={} index_bytes=16:{},18:{},20:{}",
        table.records.len(),
        keys.len(),
        table.records.len() * std::mem::size_of::<Record>(),
        narrow.len() * 4,
        medium.len() * 4,
        wide.len() * 4
    );
    for count in [50_000, queries.len()] {
        for sample in 0..9 {
            for bits in [[16, 18, 20], [18, 20, 16], [20, 16, 18]][sample % 3] {
                let started = Instant::now();
                for (id, key) in &queries[..count] {
                    let found = match bits {
                        16 => lookup::<16>(&table, &narrow, key, id),
                        18 => lookup::<18>(&table, &medium, key, id),
                        20 => lookup::<20>(&table, &wide, key, id),
                        _ => unreachable!(),
                    };
                    std::hint::black_box(found);
                }
                eprintln!(
                    "bucket_width queries={count} bits={bits} sample={sample} ns={:.2}",
                    started.elapsed().as_nanos() as f64 / count as f64
                );
            }
        }
    }
}
