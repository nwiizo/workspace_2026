/// The database supplies one complete quantity field per record.
pub fn read_legacy(field: &[u8]) -> Option<u16> {
    match field {
        [count] => Some(u16::from(*count)),
        _ => None,
    }
}

pub fn read_current(field: &[u8]) -> Option<u16> {
    match field {
        [low, high] => Some(u16::from_le_bytes([*low, *high])),
        _ => read_legacy(field),
    }
}

/// Keep the previous reader available as a rollback target.
pub fn write_compatible(count: u16) -> Option<[u8; 1]> {
    u8::try_from(count).ok().map(|value| [value])
}

pub fn write_extended(count: u16) -> [u8; 2] {
    count.to_le_bytes()
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReaderVersion {
    Legacy,
    Current,
}

/// Supply the oldest reader still in use and the oldest supported rollback target.
pub fn encode_for_rollout(
    count: u16,
    oldest_active: ReaderVersion,
    oldest_recovery: ReaderVersion,
) -> Option<Vec<u8>> {
    if oldest_active == ReaderVersion::Current && oldest_recovery == ReaderVersion::Current {
        Some(write_extended(count).to_vec())
    } else {
        write_compatible(count).map(Vec::from)
    }
}

#[cfg(any(kani, test))]
fn read_with_missing_high_byte(field: &[u8]) -> Option<u16> {
    match field {
        [low, _] => Some(u16::from(*low)),
        _ => read_legacy(field),
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn rollout_supports_active_and_recovery_readers() {
        use ReaderVersion::{Current, Legacy};
        let active: ReaderVersion = kani::any();
        let recovery: ReaderVersion = kani::any();
        let count: u16 = kani::any();
        let field = encode_for_rollout(count, active, recovery);
        let legacy_needed = active == Legacy || recovery == Legacy;
        assert_eq!(field.is_some(), !legacy_needed || count <= 255);
        if let Some(field) = field {
            assert_eq!(field.len(), if legacy_needed { 1 } else { 2 });
            for reader in [active, recovery] {
                let decoded = match reader {
                    Legacy => read_legacy(&field),
                    Current => read_current(&field),
                };
                assert_eq!(decoded, Some(count));
            }
        }
    }

    #[kani::proof]
    fn current_reads_both_generations() {
        let old: u8 = kani::any();
        assert_eq!(read_current(&[old]), Some(u16::from(old)));
        let new: u16 = kani::any();
        assert_eq!(read_current(&write_extended(new)), Some(new));
    }

    #[kani::proof]
    fn mixed_fleet_preserves_every_accepted_count() {
        let count: u16 = kani::any();
        let record = write_compatible(count);
        assert_eq!(record.is_some(), count <= 255);
        if let Some(field) = record {
            assert_eq!(read_legacy(&field), Some(count));
            assert_eq!(read_current(&field), Some(count));
        }
    }

    #[kani::proof]
    fn can_a_legacy_reader_recover_an_extended_count() {
        let count: u16 = kani::any();
        kani::cover!(
            read_legacy(&write_extended(count)) == Some(count),
            "legacy reader recovers the extended record"
        );
    }

    #[kani::proof]
    fn when_can_a_reader_lose_the_high_byte_unnoticed() {
        let count: u16 = kani::any();
        let field = write_extended(count);
        let same = read_current(&field) == read_with_missing_high_byte(&field);
        assert_eq!(same, count <= 255);
        kani::cover!(
            count <= 255 && !same,
            "small extended count exposes the lost byte"
        );
        kani::cover!(
            count == 256 && !same,
            "first large count exposes the lost byte"
        );
        if let Some(legacy_field) = write_compatible(count) {
            assert_eq!(read_with_missing_high_byte(&legacy_field), Some(count));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrading_the_fleet_keeps_the_rollback_reader_until_it_is_replaced() {
        use ReaderVersion::{Current, Legacy};
        let saved = encode_for_rollout(12, Current, Legacy).unwrap();
        assert_eq!(read_legacy(&saved), Some(12));
        assert_eq!(encode_for_rollout(256, Current, Legacy), None);
        assert_eq!(encode_for_rollout(256, Legacy, Current), None);

        let extended = encode_for_rollout(256, Current, Current).unwrap();
        assert_eq!(read_current(&saved), Some(12));
        assert_eq!(read_current(&extended), Some(256));
        assert_eq!(read_legacy(&extended), None);
    }

    #[test]
    fn first_large_count_exposes_a_reader_that_discards_the_high_byte() {
        let field = write_extended(256);
        assert_eq!(read_current(&field), Some(256));
        assert_eq!(read_with_missing_high_byte(&field), Some(0));
    }

    #[test]
    fn rollback_reads_the_saved_field_only_during_the_compatible_phase() {
        assert_eq!(write_compatible(12), Some([12]));
        assert_eq!(write_compatible(256), None);
        for count in [12, 256] {
            let saved = write_extended(count);
            assert_eq!(read_current(&saved), Some(count));
            assert_eq!(read_legacy(&saved), None);
        }
        assert_eq!(write_extended(256), [0, 1]);
    }
}
