//! Per-title local persistence for user-supplied cheat definitions.
//!
//! Files are keyed by the validated 64-bit Title ID, never by a game name or
//! user-controlled path. The payload uses the independently implemented
//! community text syntax after an Aceris-owned version and identity header.

use crate::cheats::{self, Cheat, ParseError};
use crate::game_identity::GameIdentity;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const FILE_PREFIX: &str = "cheats_";
const FILE_SUFFIX: &str = "_v1.txt";
const FILE_MAGIC: &str = "ACERIS_CHEATS_V1";
const MAX_STORE_BYTES: usize = 1024 * 1024;
const MAX_CHEATS: usize = 256;
const MAX_CODE_LINES: usize = 16 * 1024;

/// Errors returned while reading or writing a per-title cheat file.
#[derive(Debug)]
pub enum CheatStoreError {
    Io(std::io::Error),
    InvalidHeader,
    WrongTitleIdentity,
    InvalidEncoding,
    FileTooLarge,
    TooManyCheats,
    TooManyCodeLines,
    InvalidCheatMetadata,
    Parse(ParseError),
    TitleIdentityUnavailable,
}

impl fmt::Display for CheatStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "cheat store I/O error: {error}"),
            Self::InvalidHeader => formatter.write_str("invalid Aceris cheat file header"),
            Self::WrongTitleIdentity => {
                formatter.write_str("cheat file Title ID does not match the requested game")
            }
            Self::InvalidEncoding => formatter.write_str("cheat file is not valid UTF-8"),
            Self::FileTooLarge => {
                write!(
                    formatter,
                    "cheat file exceeds the {MAX_STORE_BYTES}-byte limit"
                )
            }
            Self::TooManyCheats => {
                write!(formatter, "cheat file exceeds the {MAX_CHEATS}-entry limit")
            }
            Self::TooManyCodeLines => write!(
                formatter,
                "cheat file exceeds the {MAX_CODE_LINES}-instruction limit"
            ),
            Self::InvalidCheatMetadata => {
                formatter.write_str("cheat names and comments must be non-empty/line-safe")
            }
            Self::Parse(error) => write!(formatter, "invalid cheat code data: {error}"),
            Self::TitleIdentityUnavailable => {
                formatter.write_str("the active game has no validated Title ID")
            }
        }
    }
}

impl std::error::Error for CheatStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Parse(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for CheatStoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ParseError> for CheatStoreError {
    fn from(error: ParseError) -> Self {
        Self::Parse(error)
    }
}

/// Local store rooted in the frontend's private `.aceris` settings directory.
#[derive(Clone, Debug)]
pub struct CheatStore {
    settings_directory: PathBuf,
}

impl CheatStore {
    pub fn new(settings_directory: impl Into<PathBuf>) -> Self {
        Self {
            settings_directory: settings_directory.into(),
        }
    }

    /// Returns the deterministic path for one validated title.
    ///
    /// The filename contains only hexadecimal digits and fixed separators so
    /// it remains portable to Windows, Android and Unix filesystems.
    pub fn path_for(&self, identity: GameIdentity) -> PathBuf {
        self.settings_directory.join(format!(
            "{FILE_PREFIX}{:016x}{FILE_SUFFIX}",
            identity.title_id()
        ))
    }

    /// Loads one title's codes. A missing file is an empty configuration.
    pub fn load(&self, identity: GameIdentity) -> Result<Vec<Cheat>, CheatStoreError> {
        let path = self.path_for(identity);
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error.into()),
        };

        let mut bytes = Vec::new();
        std::io::Read::by_ref(&mut file)
            .take((MAX_STORE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STORE_BYTES {
            return Err(CheatStoreError::FileTooLarge);
        }
        let contents = String::from_utf8(bytes).map_err(|_| CheatStoreError::InvalidEncoding)?;
        let mut lines = contents.splitn(3, '\n');
        if lines.next() != Some(FILE_MAGIC) {
            return Err(CheatStoreError::InvalidHeader);
        }
        let saved_identity = lines.next().ok_or(CheatStoreError::InvalidHeader)?;
        if saved_identity != identity.stable_key() {
            return Err(CheatStoreError::WrongTitleIdentity);
        }
        let payload = lines.next().unwrap_or_default();
        let cheats = cheats::parse(payload)?;
        Self::validate_collection(&cheats)?;
        Ok(cheats)
    }

    /// Saves one title's codes using a versioned header and same-directory temp file.
    pub fn save(&self, identity: GameIdentity, entries: &[Cheat]) -> Result<(), CheatStoreError> {
        Self::validate_collection(entries)?;
        let payload = cheats::serialize(entries);
        let mut contents = format!("{FILE_MAGIC}\n{}\n{payload}", identity.stable_key());
        if contents.len() > MAX_STORE_BYTES {
            return Err(CheatStoreError::FileTooLarge);
        }

        fs::create_dir_all(&self.settings_directory)?;
        let destination = self.path_for(identity);
        let file_name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(CheatStoreError::InvalidHeader)?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temporary = self
            .settings_directory
            .join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));

        let result = (|| -> Result<(), CheatStoreError> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &destination)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        contents.clear();
        result
    }

    /// Deletes the stored file; returns false when no file existed.
    pub fn delete(&self, identity: GameIdentity) -> Result<bool, CheatStoreError> {
        match fs::remove_file(self.path_for(identity)) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn validate_collection(entries: &[Cheat]) -> Result<(), CheatStoreError> {
        if entries.len() > MAX_CHEATS {
            return Err(CheatStoreError::TooManyCheats);
        }
        let mut line_count = 0usize;
        for entry in entries {
            if entry.name.trim().is_empty()
                || entry.name.contains(['\n', '\r'])
                || entry.comment.contains(['\n', '\r'])
            {
                return Err(CheatStoreError::InvalidCheatMetadata);
            }
            line_count = line_count.saturating_add(entry.lines.len());
            if line_count > MAX_CODE_LINES {
                return Err(CheatStoreError::TooManyCodeLines);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cheats;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_DIRECTORY_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temporary_directory() -> PathBuf {
        loop {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let sequence = TEMP_DIRECTORY_COUNTER.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir().join(format!(
                "aceris-cheat-store-{}-{nonce}-{sequence}",
                std::process::id()
            ));
            match fs::create_dir(&directory) {
                Ok(()) => return directory,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("failed to create cheat-store test directory: {error}"),
            }
        }
    }

    fn identity(title_id: u64) -> GameIdentity {
        GameIdentity::from_title_id(title_id).unwrap()
    }

    #[test]
    fn missing_files_load_as_empty_and_paths_are_title_scoped() {
        let directory = temporary_directory();
        let store = CheatStore::new(&directory);
        let first = identity(0x0004_0000_1234_5600);
        let second = identity(0x0004_0000_1234_5601);

        assert_eq!(store.load(first).unwrap(), Vec::<Cheat>::new());
        assert_ne!(store.path_for(first), store.path_for(second));
        assert!(
            store
                .path_for(first)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .chars()
                .all(|character| character.is_ascii_alphanumeric()
                    || character == '_'
                    || character == '.')
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn saves_and_reloads_codes_without_sharing_them_between_titles() {
        let directory = temporary_directory();
        let store = CheatStore::new(&directory);
        let first = identity(0x0004_0000_1234_5600);
        let second = identity(0x0004_0000_1234_5601);
        let entries = cheats::parse(
            "[*Infinite HP]\n# supplied by the player\n00102000 000003E7\n[Speed]\n10102004 00000002\n",
        )
        .unwrap();

        store.save(first, &entries).unwrap();
        assert_eq!(store.load(first).unwrap(), entries);
        assert!(store.load(second).unwrap().is_empty());
        assert!(store.path_for(first).is_file());

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn replacement_is_persistent_and_delete_is_idempotent() {
        let directory = temporary_directory();
        let store = CheatStore::new(&directory);
        let game = identity(0x0004_0000_1234_5600);
        let first = cheats::parse("[*First]\n00102000 1\n").unwrap();
        let second = cheats::parse("[*Second]\n00102004 2\n").unwrap();

        store.save(game, &first).unwrap();
        store.save(game, &second).unwrap();
        assert_eq!(store.load(game).unwrap(), second);
        assert!(store.delete(game).unwrap());
        assert!(!store.delete(game).unwrap());
        assert!(store.load(game).unwrap().is_empty());

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn rejects_malformed_headers_payloads_and_cross_title_file_contents() {
        let directory = temporary_directory();
        let store = CheatStore::new(&directory);
        let first = identity(0x0004_0000_1234_5600);
        let second = identity(0x0004_0000_1234_5601);
        fs::create_dir_all(&directory).unwrap();

        fs::write(store.path_for(first), "NOT_ACERIS\n").unwrap();
        assert!(matches!(
            store.load(first),
            Err(CheatStoreError::InvalidHeader)
        ));

        fs::write(
            store.path_for(first),
            format!("{FILE_MAGIC}\n{}\n[*x]\nZZZZ 1\n", first.stable_key()),
        )
        .unwrap();
        assert!(matches!(store.load(first), Err(CheatStoreError::Parse(_))));

        fs::write(
            store.path_for(first),
            format!("{FILE_MAGIC}\n{}\n", second.stable_key()),
        )
        .unwrap();
        assert!(matches!(
            store.load(first),
            Err(CheatStoreError::WrongTitleIdentity)
        ));

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn rejects_unbounded_or_ambiguous_metadata_before_writing() {
        let directory = temporary_directory();
        let store = CheatStore::new(&directory);
        let game = identity(0x0004_0000_1234_5600);
        let invalid = Cheat {
            name: "two lines\nsecond name".to_string(),
            comment: String::new(),
            enabled: true,
            lines: Vec::new(),
        };
        assert!(matches!(
            store.save(game, &[invalid]),
            Err(CheatStoreError::InvalidCheatMetadata)
        ));
        assert!(!store.path_for(game).exists());

        let oversized = Cheat {
            name: "too many".to_string(),
            comment: String::new(),
            enabled: true,
            lines: vec![cheats::Line { a: 0, b: 0 }; MAX_CODE_LINES + 1],
        };
        assert!(matches!(
            store.save(game, &[oversized]),
            Err(CheatStoreError::TooManyCodeLines)
        ));
        fs::remove_dir_all(directory).ok();
    }
}
