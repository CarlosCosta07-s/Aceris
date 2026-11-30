//! Caller-owned 3DS decryption material loaded from the Aceris user directory.
//!
//! Aceris never bundles or downloads console keys. The optional files are
//! supplied by the user and read from `<user-directory>/sysdata`:
//! `aes_keys.txt` and `seeddb.bin`. Key bytes remain in process memory and
//! are redacted from Debug output by the underlying stores.

use std::{
    collections::BTreeSet,
    fmt,
    fs::File,
    io::{self, Read},
    path::Path,
};

use crate::loader::{
    cia::TicketCommonKeyStore,
    ncsd::ncch::{
        key_store::NcchKeyStore,
        seeddb::{SeedDatabase, SeedDatabaseError},
    },
};

const AES_KEYS_FILE: &str = "aes_keys.txt";
const SEED_DATABASE_FILE: &str = "seeddb.bin";
const MAX_AES_KEYS_FILE_BYTES: usize = 64 * 1024;
const MAX_SEED_DATABASE_FILE_BYTES: usize = 2 * 1024 * 1024;

/// User-provided key stores for CIA ticket and NCCH decryption.
pub struct UserCryptoConfig {
    ticket_keys: TicketCommonKeyStore,
    ncch_keys: NcchKeyStore,
}

impl Default for UserCryptoConfig {
    fn default() -> Self {
        Self {
            ticket_keys: TicketCommonKeyStore::default(),
            ncch_keys: NcchKeyStore::default(),
        }
    }
}

impl UserCryptoConfig {
    /// Loads optional `sysdata/aes_keys.txt` and `sysdata/seeddb.bin` files.
    ///
    /// Missing files are allowed so NoCrypto images and homebrew continue to
    /// launch. An unreadable or malformed file is reported instead of silently
    /// falling back to an incomplete key configuration.
    pub fn load_from_user_directory(directory: &Path) -> Result<Self, UserCryptoConfigError> {
        let sysdata = directory.join("sysdata");
        let aes_keys = read_optional_file(
            &sysdata.join(AES_KEYS_FILE),
            AES_KEYS_FILE,
            MAX_AES_KEYS_FILE_BYTES,
        )?;
        let seed_database = read_optional_file(
            &sysdata.join(SEED_DATABASE_FILE),
            SEED_DATABASE_FILE,
            MAX_SEED_DATABASE_FILE_BYTES,
        )?;
        Self::parse(aes_keys.as_deref(), seed_database.as_deref())
    }

    /// Builds key stores from optional file contents.
    ///
    /// Supported text entries are `slot0xNNKeyX=...` for NCCH keyslots and
    /// `common0=...` through `common5=...` for ticket KeyY values. The
    /// `slot0x3DKeyX` entry is also used by the ticket common-key store.
    /// Unrelated AES entries from a full console dump are ignored; their values
    /// are never copied into diagnostics.
    pub fn parse(
        aes_keys: Option<&[u8]>,
        seed_database: Option<&[u8]>,
    ) -> Result<Self, UserCryptoConfigError> {
        let mut config = Self::default();

        if let Some(bytes) = aes_keys {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| UserCryptoConfigError::InvalidUtf8(AES_KEYS_FILE))?;
            config.parse_aes_keys_text(text)?;
        }

        if let Some(bytes) = seed_database {
            let database =
                SeedDatabase::parse(bytes).map_err(UserCryptoConfigError::SeedDatabase)?;
            config.ncch_keys.set_seed_database(database);
        }

        Ok(config)
    }

    /// Provides the ticket common-key store without exposing its key bytes.
    pub fn ticket_keys(&self) -> &TicketCommonKeyStore {
        &self.ticket_keys
    }

    /// Provides the NCCH key store without exposing its key bytes.
    pub fn ncch_keys(&self) -> &NcchKeyStore {
        &self.ncch_keys
    }

    fn parse_aes_keys_text(&mut self, text: &str) -> Result<(), UserCryptoConfigError> {
        let mut seen = BTreeSet::new();

        for (index, raw_line) in text.lines().enumerate() {
            let line_number = index + 1;
            let raw_line = raw_line.trim_start_matches('\u{FEFF}');
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() || line == ":AES" {
                continue;
            }

            let Some((field, raw_value)) = line.split_once('=') else {
                if line.to_ascii_lowercase().starts_with("slot0x")
                    || line.to_ascii_lowercase().starts_with("common")
                {
                    return Err(UserCryptoConfigError::MalformedLine { line: line_number });
                }
                continue;
            };

            let field = field.trim();
            let value = raw_value.trim();
            let normalized = field.to_ascii_lowercase();

            if let Some(slot_text) = normalized
                .strip_prefix("slot0x")
                .and_then(|rest| rest.strip_suffix("keyx"))
            {
                if slot_text.is_empty() || slot_text.len() > 2 {
                    return Err(UserCryptoConfigError::InvalidKeySlot { line: line_number });
                }
                let slot = u8::from_str_radix(slot_text, 16)
                    .map_err(|_| UserCryptoConfigError::InvalidKeySlot { line: line_number })?;
                let key = parse_key(value).ok_or_else(|| UserCryptoConfigError::InvalidKey {
                    line: line_number,
                    field: field.to_owned(),
                })?;
                if !seen.insert(normalized) {
                    return Err(UserCryptoConfigError::DuplicateField {
                        line: line_number,
                        field: field.to_owned(),
                    });
                }
                self.ncch_keys
                    .set_key_x(slot, key)
                    .map_err(|_| UserCryptoConfigError::InvalidKeySlot { line: line_number })?;
                if slot == 0x3D {
                    self.ticket_keys.set_key_x(key);
                }
                continue;
            }

            if let Some(index_text) = normalized.strip_prefix("common") {
                if index_text.is_empty() || !index_text.bytes().all(|byte| byte.is_ascii_digit()) {
                    continue;
                }
                let common_index = index_text.parse::<u8>().map_err(|_| {
                    UserCryptoConfigError::InvalidCommonKeyIndex {
                        line: line_number,
                        field: field.to_owned(),
                    }
                })?;
                let key = parse_key(value).ok_or_else(|| UserCryptoConfigError::InvalidKey {
                    line: line_number,
                    field: field.to_owned(),
                })?;
                if !seen.insert(normalized) {
                    return Err(UserCryptoConfigError::DuplicateField {
                        line: line_number,
                        field: field.to_owned(),
                    });
                }
                self.ticket_keys.set_key_y(common_index, key).map_err(|_| {
                    UserCryptoConfigError::InvalidCommonKeyIndex {
                        line: line_number,
                        field: field.to_owned(),
                    }
                })?;
            }
        }

        Ok(())
    }
}

impl fmt::Debug for UserCryptoConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UserCryptoConfig")
            .field("ticket_keys", &self.ticket_keys)
            .field("ncch_keys", &self.ncch_keys)
            .field("key_bytes", &"[REDACTED]")
            .finish()
    }
}

fn read_optional_file(
    path: &Path,
    name: &'static str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, UserCryptoConfigError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(UserCryptoConfigError::ReadFile {
                file: name,
                kind: error.kind(),
            });
        }
    };

    let mut bytes = Vec::new();
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| UserCryptoConfigError::ReadFile {
            file: name,
            kind: error.kind(),
        })?;
    if bytes.len() > max_bytes {
        return Err(UserCryptoConfigError::FileTooLarge {
            file: name,
            maximum: max_bytes,
        });
    }
    Ok(Some(bytes))
}

fn parse_key(value: &str) -> Option<[u8; 16]> {
    if value.len() != 32 || !value.is_ascii() {
        return None;
    }

    let mut key = [0u8; 16];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(key)
}

/// Errors while reading caller-owned key material.
#[derive(Debug)]
pub enum UserCryptoConfigError {
    ReadFile {
        file: &'static str,
        kind: io::ErrorKind,
    },
    FileTooLarge {
        file: &'static str,
        maximum: usize,
    },
    InvalidUtf8(&'static str),
    MalformedLine {
        line: usize,
    },
    InvalidKeySlot {
        line: usize,
    },
    InvalidCommonKeyIndex {
        line: usize,
        field: String,
    },
    InvalidKey {
        line: usize,
        field: String,
    },
    DuplicateField {
        line: usize,
        field: String,
    },
    SeedDatabase(SeedDatabaseError),
}

impl fmt::Display for UserCryptoConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadFile { file, kind } => {
                write!(formatter, "could not read user {file}: {kind:?}")
            }
            Self::FileTooLarge { file, maximum } => {
                write!(formatter, "user {file} exceeds the {maximum}-byte limit")
            }
            Self::InvalidUtf8(file) => write!(formatter, "user {file} is not valid UTF-8"),
            Self::MalformedLine { line } => {
                write!(formatter, "malformed key entry on line {line}")
            }
            Self::InvalidKeySlot { line } => {
                write!(
                    formatter,
                    "invalid or unsupported NCCH keyslot on line {line}"
                )
            }
            Self::InvalidCommonKeyIndex { line, field } => {
                write!(
                    formatter,
                    "unsupported common-key entry {field} on line {line}"
                )
            }
            Self::InvalidKey { line, field } => {
                write!(
                    formatter,
                    "key entry {field} on line {line} must contain 32 hexadecimal digits"
                )
            }
            Self::DuplicateField { line, field } => {
                write!(formatter, "duplicate key entry {field} on line {line}")
            }
            Self::SeedDatabase(error) => write!(formatter, "could not parse user SEEDDB: {error}"),
        }
    }
}

impl std::error::Error for UserCryptoConfigError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::ncsd::ncch::seeddb::{MIN_FILE_SIZE, SEEDS_OFFSET, TITLE_IDS_OFFSET};

    fn key(byte: u8) -> String {
        format!("{byte:02X}").repeat(16)
    }

    fn aes_keys_text() -> String {
        [
            ":AES",
            "# Synthetic test material; never use these values with real titles.",
            &format!("slot0x18KeyX={}", key(0x18)),
            &format!("slot0x1BKeyX={}", key(0x1B)),
            &format!("slot0x25KeyX={}", key(0x25)),
            &format!("slot0x2CKeyX={}", key(0x2C)),
            &format!("slot0x3DKeyX={}", key(0x3D)),
            &format!("common0={}", key(0xA0)),
            &format!("common5={}", key(0xA5)),
            "generatorConstant=ignored",
            "slot0x2DKeyY=ignored",
        ]
        .join("\n")
    }

    fn seed_database(title_id: u64, seed: [u8; 16]) -> Vec<u8> {
        let mut bytes = vec![0; MIN_FILE_SIZE];
        bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        bytes[TITLE_IDS_OFFSET..TITLE_IDS_OFFSET + 8].copy_from_slice(&title_id.to_le_bytes());
        bytes[SEEDS_OFFSET..SEEDS_OFFSET + 16].copy_from_slice(&seed);
        bytes
    }

    #[test]
    fn parses_ncch_slots_ticket_common_keys_and_ignores_unrelated_entries() {
        let text = aes_keys_text();
        let config = UserCryptoConfig::parse(Some(text.as_bytes()), None).unwrap();

        for slot in [0x18, 0x1B, 0x25, 0x2C, 0x3D] {
            assert!(config.ncch_keys.has_key_x(slot).unwrap());
        }
        assert!(config.ticket_keys.has_key_x());
        assert!(config.ticket_keys.has_key(0).unwrap());
        assert!(config.ticket_keys.has_key(5).unwrap());
        assert!(!config.ticket_keys.has_key(1).unwrap());

        let debug = format!("{config:?}");
        assert!(!debug.contains(&key(0x18)));
        assert!(!debug.contains(&key(0xA0)));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn parses_optional_seed_database_without_printing_seed_bytes() {
        let database = seed_database(0x0004_0000_1234_5600, [0xA6; 16]);
        let config = UserCryptoConfig::parse(None, Some(&database)).unwrap();
        let debug = format!("{config:?}");

        assert!(debug.contains("seed_database_entries"));
        assert!(!debug.contains(&key(0xA6)));
    }

    #[test]
    fn missing_optional_files_produce_empty_configuration() {
        let config = UserCryptoConfig::parse(None, None).unwrap();
        assert!(!config.ticket_keys.has_key_x());
        assert!(!config.ncch_keys.has_key_x(0x2C).unwrap());
    }

    #[test]
    fn malformed_or_duplicate_required_key_entries_are_rejected() {
        let malformed = b"slot0x25KeyX=1234";
        assert!(matches!(
            UserCryptoConfig::parse(Some(malformed), None),
            Err(UserCryptoConfigError::InvalidKey { .. })
        ));

        let duplicate = format!("slot0x25KeyX={}\nslot0x25keyx={}", key(1), key(2));
        assert!(matches!(
            UserCryptoConfig::parse(Some(duplicate.as_bytes()), None),
            Err(UserCryptoConfigError::DuplicateField { .. })
        ));
    }

    #[test]
    fn rejects_out_of_range_slots_and_common_key_indices() {
        let invalid_slot = format!("slot0x40KeyX={}", key(1));
        assert!(matches!(
            UserCryptoConfig::parse(Some(invalid_slot.as_bytes()), None),
            Err(UserCryptoConfigError::InvalidKeySlot { .. })
        ));

        let invalid_common = format!("common6={}", key(1));
        assert!(matches!(
            UserCryptoConfig::parse(Some(invalid_common.as_bytes()), None),
            Err(UserCryptoConfigError::InvalidCommonKeyIndex { .. })
        ));
    }

    #[test]
    fn aes_text_with_invalid_encoding_is_rejected() {
        assert!(matches!(
            UserCryptoConfig::parse(Some(&[0xFF, 0xFE]), None),
            Err(UserCryptoConfigError::InvalidUtf8(_))
        ));
    }

    #[test]
    fn seed_database_parser_rejects_truncated_user_file() {
        let truncated = vec![0; SEEDS_OFFSET + 15];
        assert!(matches!(
            UserCryptoConfig::parse(None, Some(&truncated)),
            Err(UserCryptoConfigError::SeedDatabase(
                SeedDatabaseError::Truncated { .. }
            ))
        ));
    }

    fn temporary_user_directory() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "aceris-user-crypto-config-{}-{sequence}",
            std::process::id()
        ))
    }

    #[test]
    fn filesystem_loader_reads_aes_keys_and_seeddb_from_sysdata() {
        let root = temporary_user_directory();
        let sysdata = root.join("sysdata");
        std::fs::create_dir_all(&sysdata).unwrap();
        std::fs::write(sysdata.join(AES_KEYS_FILE), aes_keys_text()).unwrap();
        std::fs::write(
            sysdata.join(SEED_DATABASE_FILE),
            seed_database(0x0004_0000_1234_5600, [0xA6; 16]),
        )
        .unwrap();

        let config = UserCryptoConfig::load_from_user_directory(&root).unwrap();
        assert!(config.ncch_keys.has_key_x(0x25).unwrap());
        assert!(config.ticket_keys.has_key_x());
        assert!(config.ticket_keys.has_key(0).unwrap());
        assert!(format!("{config:?}").contains("seed_database_entries"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn filesystem_loader_treats_absent_sysdata_files_as_optional() {
        let root = temporary_user_directory();
        std::fs::create_dir_all(&root).unwrap();

        let config = UserCryptoConfig::load_from_user_directory(&root).unwrap();
        assert!(!config.ticket_keys.has_key_x());
        assert!(!config.ncch_keys.has_key_x(0x2C).unwrap());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn filesystem_loader_rejects_oversized_key_file() {
        let root = temporary_user_directory();
        let sysdata = root.join("sysdata");
        std::fs::create_dir_all(&sysdata).unwrap();
        std::fs::write(
            sysdata.join(AES_KEYS_FILE),
            vec![b'A'; MAX_AES_KEYS_FILE_BYTES + 1],
        )
        .unwrap();

        assert!(matches!(
            UserCryptoConfig::load_from_user_directory(&root),
            Err(UserCryptoConfigError::FileTooLarge {
                file: AES_KEYS_FILE,
                maximum: MAX_AES_KEYS_FILE_BYTES
            })
        ));

        std::fs::remove_dir_all(root).unwrap();
    }
}
