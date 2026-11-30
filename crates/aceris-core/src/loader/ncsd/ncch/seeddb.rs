//! Parser for the documented 3DS system-save SEEDDB layout.
//!
//! The database contains title IDs and title-unique 16-byte content-lock
//! seeds. It is always supplied by the caller; Aceris does not download,
//! discover, embed or persist seed material.

use std::collections::BTreeMap;
use std::fmt;

/// Number of title entries addressable by the documented system SEEDDB.
pub const MAX_ENTRIES: usize = 2_000;
/// Size of the SEEDDB header.
pub const HEADER_SIZE: usize = 0x1000;
/// Offset of the title-ID array.
pub const TITLE_IDS_OFFSET: usize = HEADER_SIZE;
/// Offset of the 16-byte seed array.
pub const SEEDS_OFFSET: usize = 0x4E80;
/// Minimum size of a complete fixed-capacity system SEEDDB.
pub const MIN_FILE_SIZE: usize = SEEDS_OFFSET + MAX_ENTRIES * 16;

#[derive(Clone, PartialEq, Eq)]
pub struct SeedDatabase {
    entries: BTreeMap<u64, [u8; 16]>,
}

impl SeedDatabase {
    /// Parses the fixed-capacity SEEDDB structure documented for system save
    /// data 0x0001000F. This is not a parser for third-party/custom seed lists.
    pub fn parse(bytes: &[u8]) -> Result<Self, SeedDatabaseError> {
        if bytes.len() < MIN_FILE_SIZE {
            return Err(SeedDatabaseError::Truncated {
                required: MIN_FILE_SIZE,
                actual: bytes.len(),
            });
        }

        let version = bytes[0];
        if version != 0 {
            return Err(SeedDatabaseError::UnsupportedVersion(version));
        }

        let count = u32::from_le_bytes(
            bytes[4..8]
                .try_into()
                .expect("SEEDDB header length was checked"),
        );
        if count as usize > MAX_ENTRIES {
            return Err(SeedDatabaseError::EntryCountOutOfRange(count));
        }

        let mut entries = BTreeMap::new();
        for index in 0..count as usize {
            let title_offset = TITLE_IDS_OFFSET + index * 8;
            let title_id = u64::from_le_bytes(
                bytes[title_offset..title_offset + 8]
                    .try_into()
                    .expect("validated SEEDDB title-ID array"),
            );
            let seed_offset = SEEDS_OFFSET + index * 16;
            let seed = bytes[seed_offset..seed_offset + 16]
                .try_into()
                .expect("validated SEEDDB seed array");
            if entries.insert(title_id, seed).is_some() {
                return Err(SeedDatabaseError::DuplicateTitleId(title_id));
            }
        }

        Ok(Self { entries })
    }

    /// Looks up a title's seed by its NCCH Program ID/Title ID.
    pub fn get(&self, title_id: u64) -> Option<&[u8; 16]> {
        self.entries.get(&title_id)
    }

    /// Number of unique seeds parsed from the database.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the database contains no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl fmt::Debug for SeedDatabase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SeedDatabase")
            .field("entry_count", &self.entries.len())
            .field("seed_bytes", &"[REDACTED]")
            .finish()
    }
}

/// Errors while parsing a caller-provided system SEEDDB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedDatabaseError {
    Truncated { required: usize, actual: usize },
    UnsupportedVersion(u8),
    EntryCountOutOfRange(u32),
    DuplicateTitleId(u64),
}

impl fmt::Display for SeedDatabaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { required, actual } => write!(
                formatter,
                "SEEDDB is truncated: {actual} bytes available, {required} required"
            ),
            Self::UnsupportedVersion(version) => {
                write!(formatter, "unsupported SEEDDB version {version}")
            }
            Self::EntryCountOutOfRange(count) => {
                write!(
                    formatter,
                    "SEEDDB entry count {count} exceeds {MAX_ENTRIES}"
                )
            }
            Self::DuplicateTitleId(title_id) => {
                write!(
                    formatter,
                    "SEEDDB contains duplicate title ID {title_id:#018x}"
                )
            }
        }
    }
}

impl std::error::Error for SeedDatabaseError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(entries: &[(u64, [u8; 16])]) -> Vec<u8> {
        let mut bytes = vec![0; MIN_FILE_SIZE];
        bytes[0] = 0;
        bytes[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (index, (title_id, seed)) in entries.iter().enumerate() {
            let title_offset = TITLE_IDS_OFFSET + index * 8;
            bytes[title_offset..title_offset + 8].copy_from_slice(&title_id.to_le_bytes());
            let seed_offset = SEEDS_OFFSET + index * 16;
            bytes[seed_offset..seed_offset + 16].copy_from_slice(seed);
        }
        bytes
    }

    #[test]
    fn parses_title_seed_pairs_and_hides_seed_values_from_debug() {
        let first_seed = [0x11; 16];
        let second_seed = [0x22; 16];
        let first_title = 0x0004_0000_1234_0000;
        let second_title = 0x0004_0000_5678_0000;
        let bytes = fixture(&[(first_title, first_seed), (second_title, second_seed)]);

        let database = SeedDatabase::parse(&bytes).unwrap();
        assert_eq!(database.len(), 2);
        assert_eq!(database.get(first_title), Some(&first_seed));
        assert_eq!(database.get(second_title), Some(&second_seed));
        assert_eq!(database.get(0xDEAD_BEEF), None);
        assert!(!format!("{database:?}").contains("1111111111111111"));
        assert!(format!("{database:?}").contains("[REDACTED]"));
    }

    #[test]
    fn accepts_an_empty_database() {
        let bytes = fixture(&[]);
        let database = SeedDatabase::parse(&bytes).unwrap();
        assert!(database.is_empty());
        assert_eq!(database.len(), 0);
    }

    #[test]
    fn rejects_truncated_seed_database() {
        let bytes = vec![0; MIN_FILE_SIZE - 1];
        assert_eq!(
            SeedDatabase::parse(&bytes),
            Err(SeedDatabaseError::Truncated {
                required: MIN_FILE_SIZE,
                actual: MIN_FILE_SIZE - 1,
            })
        );
    }

    #[test]
    fn rejects_unknown_versions_and_excessive_entry_counts() {
        let mut bytes = fixture(&[]);
        bytes[0] = 1;
        assert_eq!(
            SeedDatabase::parse(&bytes),
            Err(SeedDatabaseError::UnsupportedVersion(1))
        );

        bytes[0] = 0;
        bytes[4..8].copy_from_slice(&((MAX_ENTRIES as u32) + 1).to_le_bytes());
        assert_eq!(
            SeedDatabase::parse(&bytes),
            Err(SeedDatabaseError::EntryCountOutOfRange(
                (MAX_ENTRIES as u32) + 1
            ))
        );
    }

    #[test]
    fn rejects_duplicate_title_ids_instead_of_overwriting_a_seed() {
        let title_id = 0x0004_0000_1234_0000;
        let bytes = fixture(&[(title_id, [0x11; 16]), (title_id, [0x22; 16])]);
        assert_eq!(
            SeedDatabase::parse(&bytes),
            Err(SeedDatabaseError::DuplicateTitleId(title_id))
        );
    }
}
