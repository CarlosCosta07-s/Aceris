//! Persistent per-title values for the options advertised by the native Azahar core.
//!
//! Only validated title IDs are used as settings namespaces. Homebrew without
//! a title identity can still change options for the current session, but those
//! values are not written to a guessed path or filename.

use crate::{game_identity::GameIdentity, system::System};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const MAGIC: &str = "ACERIS_AZAHAR_CORE_OPTIONS_V1";
const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_OPTION_COUNT: usize = 512;
const MAX_KEY_BYTES: usize = 256;
const MAX_VALUE_BYTES: usize = 4096;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AzaharCoreOptionsStore {
    values: BTreeMap<String, String>,
}

impl AzaharCoreOptionsStore {
    /// Loads options for a validated title ID. Missing or malformed data uses defaults.
    pub fn load(settings_directory: &Path, identity: GameIdentity) -> Self {
        let path = file_path(settings_directory, identity);
        let Ok(metadata) = fs::metadata(&path) else {
            return Self::default();
        };
        if metadata.len() > MAX_FILE_BYTES as u64 {
            return Self::default();
        }
        let Ok(contents) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&contents).unwrap_or_default()
    }

    /// Parses the versioned, hex-escaped key/value format.
    pub fn parse(contents: &str) -> Option<Self> {
        if contents.len() > MAX_FILE_BYTES {
            return None;
        }
        let mut lines = contents.lines();
        if lines.next()? != MAGIC {
            return None;
        }
        let mut values = BTreeMap::new();
        for line in lines {
            if values.len() >= MAX_OPTION_COUNT {
                return None;
            }
            let (encoded_key, encoded_value) = line.split_once('=')?;
            let key = decode_hex(encoded_key)?;
            let value = decode_hex(encoded_value)?;
            if !valid_text(&key, MAX_KEY_BYTES, false)
                || !valid_text(&value, MAX_VALUE_BYTES, true)
                || values.insert(key, value).is_some()
            {
                return None;
            }
        }
        Some(Self { values })
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// Returns saved key/value pairs for native-core initialization.
    pub fn entries(&self) -> Vec<(String, String)> {
        self.values
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    /// Remembers one valid upstream option key/value pair.
    pub fn set(&mut self, key: &str, value: &str) -> bool {
        if !valid_text(key, MAX_KEY_BYTES, false)
            || !valid_text(value, MAX_VALUE_BYTES, true)
            || (self.values.len() >= MAX_OPTION_COUNT && !self.values.contains_key(key))
        {
            return false;
        }
        self.values.insert(key.to_owned(), value.to_owned());
        true
    }

    /// Serializes entries deterministically, escaping every byte as hexadecimal.
    pub fn serialize(&self) -> String {
        let mut contents = String::with_capacity(64 + self.values.len() * 64);
        contents.push_str(MAGIC);
        contents.push('\n');
        for (key, value) in &self.values {
            contents.push_str(&encode_hex(key.as_bytes()));
            contents.push('=');
            contents.push_str(&encode_hex(value.as_bytes()));
            contents.push('\n');
        }
        contents
    }

    /// Applies only values still advertised by the active native core.
    pub fn apply_to_system(&self, system: &System) -> usize {
        let Some(options) = system.azahar_core_options() else {
            return 0;
        };
        let mut applied = 0;
        for (key, _, choices) in options {
            let Some(value) = self.values.get(&key) else {
                continue;
            };
            if choices.iter().any(|choice| choice == value)
                && system.set_azahar_core_option(&key, value).is_ok()
            {
                applied += 1;
            }
        }
        applied
    }

    pub fn save(&self, settings_directory: &Path, identity: GameIdentity) -> std::io::Result<()> {
        fs::create_dir_all(settings_directory)?;
        fs::write(file_path(settings_directory, identity), self.serialize())
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

fn file_path(settings_directory: &Path, identity: GameIdentity) -> std::path::PathBuf {
    settings_directory.join(format!(
        "azahar_core_options_{:016x}.txt",
        identity.title_id()
    ))
}

fn valid_text(value: &str, maximum_bytes: usize, allow_empty: bool) -> bool {
    (allow_empty || !value.is_empty())
        && value.len() <= maximum_bytes
        && !value.as_bytes().contains(&0)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0F) as usize] as char);
    }
    encoded
}

fn decode_hex(encoded: &str) -> Option<String> {
    if !encoded.len().is_multiple_of(2) {
        return None;
    }
    let mut decoded = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().chunks_exact(2) {
        decoded.push((hex_value(pair[0])? << 4) | hex_value(pair[1])?);
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn identity(title_id: u64) -> GameIdentity {
        GameIdentity::from_title_id(title_id).unwrap()
    }

    fn temporary_directory() -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "aceris-azahar-options-{}-{nonce}",
            std::process::id()
        ))
    }

    #[test]
    fn option_store_round_trips_arbitrary_line_safe_values() {
        let mut store = AzaharCoreOptionsStore::default();
        assert!(store.set("video_renderer", "Vulkan (native)"));
        assert!(store.set("key=with punctuation", "value=with; punctuation"));
        assert_eq!(
            AzaharCoreOptionsStore::parse(&store.serialize()),
            Some(store)
        );
    }

    #[test]
    fn store_is_scoped_to_the_validated_game_title_id() {
        let directory = temporary_directory();
        let first = identity(0x0004_0000_1234_5600);
        let second = identity(0x0004_0000_1234_5601);
        let mut store = AzaharCoreOptionsStore::default();
        assert!(store.set("resolution_factor", "2x"));
        store.save(&directory, first).unwrap();
        assert_eq!(
            AzaharCoreOptionsStore::load(&directory, first).get("resolution_factor"),
            Some("2x")
        );
        assert!(AzaharCoreOptionsStore::load(&directory, second).is_empty());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn malformed_and_duplicate_entries_are_rejected() {
        assert!(AzaharCoreOptionsStore::parse("WRONG_MAGIC\n").is_none());
        assert!(AzaharCoreOptionsStore::parse(&format!("{MAGIC}\n61=31\n61=32\n")).is_none());
        assert!(AzaharCoreOptionsStore::parse(&format!("{MAGIC}\n6z=31\n")).is_none());
    }

    #[test]
    fn empty_store_has_no_entries_and_apply_requires_an_active_native_core() {
        let store = AzaharCoreOptionsStore::default();
        assert!(store.is_empty());
        assert_eq!(store.apply_to_system(&System::new()), 0);
    }
}
