//! Host-directory storage behind the writable `fs:USER` archives.
//!
//! Save data, extdata, system save data and the SD card are each a directory
//! under one root chosen by the frontend. Guest paths are sanitised: only
//! plain relative components are accepted, so a guest cannot escape its archive
//! directory. This models *behaviour*, not the on-disk formats of the real
//! console (no DISA/DIFF images, no fixed-size save files, no quotas); the
//! result codes returned to the guest come from public tables and are not
//! verified on hardware.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Writable archive families (archive IDs from public 3dbrew tables).
///
/// Extdata archives carry the identity taken from their binary archive path,
/// so two titles' extdata never share a host directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArchiveKind {
    SaveData,
    /// ExtSaveData (archive 6, also reached as BOSS extdata 0x12345678),
    /// keyed by media type and the 64-bit extdata ID.
    ExtSaveData {
        media: u8,
        id: u64,
    },
    /// SharedExtSaveData (archive 7, NAND), keyed by the 64-bit extdata ID.
    SharedExtSaveData {
        id: u64,
    },
    SystemSaveData,
    Sdmc,
}

/// Archive ID of ExtSaveData.
pub const ARCHIVE_EXT_SAVE_DATA: u32 = 6;
/// Archive ID of SharedExtSaveData.
pub const ARCHIVE_SHARED_EXT_SAVE_DATA: u32 = 7;
/// Archive ID of BOSS extdata (the title's extdata seen by the BOSS module).
pub const ARCHIVE_BOSS_EXT_SAVE_DATA: u32 = 0x1234_5678;

impl ArchiveKind {
    /// Maps an archive ID that needs no archive path to a kind (`None` for
    /// unsupported IDs and for extdata, which needs [`Self::from_id_and_path`]).
    pub fn from_id(id: u32) -> Option<Self> {
        match id {
            4 => Some(Self::SaveData),
            8 | 0x8000_0008 => Some(Self::SystemSaveData),
            // 9 = SDMC, 0xA = SDMC write-only.
            9 | 0xA => Some(Self::Sdmc),
            _ => None,
        }
    }

    /// Whether this archive ID selects extdata (which needs a binary path).
    pub fn is_extdata_id(id: u32) -> bool {
        matches!(
            id,
            ARCHIVE_EXT_SAVE_DATA
                | 0x8000_0006
                | ARCHIVE_SHARED_EXT_SAVE_DATA
                | ARCHIVE_BOSS_EXT_SAVE_DATA
        )
    }

    /// Maps an archive ID plus its binary archive path to a kind.
    ///
    /// Extdata paths are 12 bytes: media type, extdata ID low word, extdata ID
    /// high word (all little-endian `u32`). Other archives ignore the path.
    pub fn from_id_and_path(id: u32, path: &[u8]) -> Option<Self> {
        if !Self::is_extdata_id(id) {
            return Self::from_id(id);
        }
        let word = |index: usize| -> Option<u32> {
            Some(u32::from_le_bytes(
                path.get(index * 4..index * 4 + 4)?.try_into().ok()?,
            ))
        };
        let media = word(0)?;
        let extdata_id = u64::from(word(1)?) | (u64::from(word(2)?) << 32);
        if id == ARCHIVE_SHARED_EXT_SAVE_DATA {
            Some(Self::SharedExtSaveData { id: extdata_id })
        } else {
            Some(Self::ExtSaveData {
                media: u8::try_from(media).ok()?,
                id: extdata_id,
            })
        }
    }

    /// Whether the archive must be formatted/created by the guest before it
    /// can be opened (save data and extdata), rather than existing implicitly.
    pub fn requires_creation(self) -> bool {
        matches!(
            self,
            Self::SaveData | Self::ExtSaveData { .. } | Self::SharedExtSaveData { .. }
        )
    }

    /// Host directory of the archive, relative to the storage root.
    fn relative_directory(self) -> PathBuf {
        match self {
            Self::SaveData => PathBuf::from("savedata"),
            Self::ExtSaveData { media, id } => PathBuf::from("extdata")
                .join(format!("{media:02x}"))
                .join(format!("{:08x}", (id >> 32) as u32))
                .join(format!("{:08x}", id as u32)),
            Self::SharedExtSaveData { id } => PathBuf::from("sharedextdata")
                .join(format!("{:08x}", (id >> 32) as u32))
                .join(format!("{:08x}", id as u32)),
            Self::SystemSaveData => PathBuf::from("systemsavedata"),
            Self::Sdmc => PathBuf::from("sdmc"),
        }
    }
}

/// Format parameters recorded when save data or extdata is created, returned
/// by `GetFormatInfo`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FormatInfo {
    pub total_size: u32,
    pub directories: u32,
    pub files: u32,
    pub duplicate_data: bool,
}

impl FormatInfo {
    fn encode(self) -> [u8; 13] {
        let mut bytes = [0u8; 13];
        bytes[0..4].copy_from_slice(&self.total_size.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.directories.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.files.to_le_bytes());
        bytes[12] = u8::from(self.duplicate_data);
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let word = |i: usize| Some(u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().ok()?));
        Some(Self {
            total_size: word(0)?,
            directories: word(4)?,
            files: word(8)?,
            duplicate_data: *bytes.get(12)? != 0,
        })
    }
}

/// Storage failures, mapped to 3DS result codes by the service layer.
#[derive(Debug)]
pub enum StorageError {
    NotFound,
    AlreadyExists,
    InvalidPath,
    NotEmpty,
    Io(io::Error),
}

impl From<io::Error> for StorageError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            _ => Self::Io(error),
        }
    }
}

/// One directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_directory: bool,
    pub size: u64,
}

/// Directory-backed storage rooted at a frontend-chosen path.
#[derive(Clone, Debug)]
pub struct Storage {
    root: PathBuf,
    /// Optional host directory mounted as the guest-visible SDMC root.
    sdmc_root: Option<PathBuf>,
}

impl Storage {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            sdmc_root: None,
        }
    }

    /// Mounts a host directory as the guest-visible SDMC archive root.
    ///
    /// The directory itself represents the SD card root; guest path
    /// `/3ds/example.bin` resolves below it, not below a nested `sdmc`
    /// directory. Save data and extdata remain under the primary root.
    pub fn set_sdmc_root(&mut self, root: impl Into<PathBuf>) {
        self.sdmc_root = Some(root.into());
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn archive_directory(&self, kind: ArchiveKind) -> PathBuf {
        if kind == ArchiveKind::Sdmc {
            if let Some(root) = self.sdmc_root.as_ref() {
                return root.clone();
            }
        }
        self.root.join(kind.relative_directory())
    }

    /// Host file holding the archive's [`FormatInfo`], kept beside (not
    /// inside) the archive directory so the guest never sees it.
    fn format_info_path(&self, kind: ArchiveKind) -> PathBuf {
        let mut path = self.archive_directory(kind).into_os_string();
        path.push(".format");
        PathBuf::from(path)
    }

    /// Whether the archive's directory exists (it was formatted or created).
    pub fn archive_exists(&self, kind: ArchiveKind) -> bool {
        self.archive_directory(kind).is_dir()
    }

    /// Creates the archive directory if needed.
    pub fn ensure_archive(&self, kind: ArchiveKind) -> Result<(), StorageError> {
        fs::create_dir_all(self.archive_directory(kind))?;
        Ok(())
    }

    /// Formats the archive: any previous contents are erased, the directory is
    /// recreated empty and `info` is recorded for `GetFormatInfo`.
    pub fn format_archive(&self, kind: ArchiveKind, info: FormatInfo) -> Result<(), StorageError> {
        let directory = self.archive_directory(kind);
        if directory.exists() {
            fs::remove_dir_all(&directory)?;
        }
        fs::create_dir_all(&directory)?;
        fs::write(self.format_info_path(kind), info.encode())?;
        Ok(())
    }

    /// Creates the archive (like [`Self::format_archive`]) but fails with
    /// [`StorageError::AlreadyExists`] if it already exists.
    pub fn create_archive(&self, kind: ArchiveKind, info: FormatInfo) -> Result<(), StorageError> {
        if self.archive_exists(kind) {
            return Err(StorageError::AlreadyExists);
        }
        self.format_archive(kind, info)
    }

    /// Deletes the archive and its format record.
    pub fn delete_archive(&self, kind: ArchiveKind) -> Result<(), StorageError> {
        let directory = self.archive_directory(kind);
        if !directory.is_dir() {
            return Err(StorageError::NotFound);
        }
        fs::remove_dir_all(directory)?;
        let _ = fs::remove_file(self.format_info_path(kind));
        Ok(())
    }

    /// The recorded format parameters (`NotFound` if the archive does not
    /// exist; defaults if it exists without a record, e.g. an older layout).
    pub fn format_info(&self, kind: ArchiveKind) -> Result<FormatInfo, StorageError> {
        if !self.archive_exists(kind) {
            return Err(StorageError::NotFound);
        }
        Ok(fs::read(self.format_info_path(kind))
            .ok()
            .and_then(|bytes| FormatInfo::decode(&bytes))
            .unwrap_or_default())
    }

    // DERIVED FROM AZAHAR
    // Upstream: https://github.com/azahar-emu/azahar/blob/56bf53da3cc991018243fbb22be0dc356333c708/src/core/file_sys/path_parser.cpp
    // Upstream commit: 56bf53da3cc991018243fbb22be0dc356333c708
    // Upstream file license: GPL-2.0-or-later
    // Ported on: 2026-12-09
    // Aceris changes: normalize guest path components in Rust and reject root escape.
    // See docs/AZAHAR_PROVENANCE.md for details.
    fn resolve(&self, kind: ArchiveKind, path: &str) -> Result<PathBuf, StorageError> {
        if !path.starts_with('/') {
            return Err(StorageError::InvalidPath);
        }

        let mut depth = 0usize;
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    depth = depth.checked_sub(1).ok_or(StorageError::InvalidPath)?;
                }
                _ if part.contains(['<', '>', '\\', '|', ':', '"', '*', '?', '\0']) => {
                    return Err(StorageError::InvalidPath);
                }
                _ => {
                    depth = depth.checked_add(1).ok_or(StorageError::InvalidPath)?;
                }
            }
        }

        let archive_root = self.archive_directory(kind);
        let mut components = Vec::new();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if components.is_empty() {
                        return Err(StorageError::InvalidPath);
                    }
                    let mut current_directory = archive_root.clone();
                    for component in &components {
                        current_directory.push(component);
                    }
                    if !current_directory.is_dir() {
                        return Err(StorageError::NotFound);
                    }
                    components.pop();
                }
                _ if part.contains(['<', '>', '\\', '|', ':', '"', '*', '?', '\0']) => {
                    return Err(StorageError::InvalidPath);
                }
                _ => components.push(part),
            }
        }

        let mut resolved = archive_root;
        for component in components {
            resolved.push(component);
        }
        Ok(resolved)
    }

    /// Opens a file. `read`/`write`/`create` follow the FS open-flag bits 0/1/2.
    pub fn open_file(
        &self,
        kind: ArchiveKind,
        path: &str,
        read: bool,
        write: bool,
        create: bool,
    ) -> Result<File, StorageError> {
        let resolved = self.resolve(kind, path)?;
        if resolved.is_dir() {
            return Err(StorageError::InvalidPath);
        }
        Ok(OpenOptions::new()
            .read(read || !write)
            .write(write)
            .create(create && write)
            .truncate(false)
            .open(resolved)?)
    }

    /// Creates a file of `size` zero bytes; fails if it already exists.
    pub fn create_file(
        &self,
        kind: ArchiveKind,
        path: &str,
        size: u64,
    ) -> Result<(), StorageError> {
        let resolved = self.resolve(kind, path)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(resolved)?;
        file.set_len(size)?;
        Ok(())
    }

    pub fn delete_file(&self, kind: ArchiveKind, path: &str) -> Result<(), StorageError> {
        let resolved = self.resolve(kind, path)?;
        if resolved.is_dir() {
            return Err(StorageError::InvalidPath);
        }
        Ok(fs::remove_file(resolved)?)
    }

    pub fn create_directory(&self, kind: ArchiveKind, path: &str) -> Result<(), StorageError> {
        Ok(fs::create_dir(self.resolve(kind, path)?)?)
    }

    pub fn delete_directory(
        &self,
        kind: ArchiveKind,
        path: &str,
        recursive: bool,
    ) -> Result<(), StorageError> {
        let resolved = self.resolve(kind, path)?;
        if recursive {
            return Ok(fs::remove_dir_all(resolved)?);
        }
        fs::remove_dir(&resolved).map_err(|error| {
            if fs::read_dir(&resolved).is_ok_and(|mut entries| entries.next().is_some()) {
                StorageError::NotEmpty
            } else {
                error.into()
            }
        })
    }

    pub fn rename(&self, kind: ArchiveKind, from: &str, to: &str) -> Result<(), StorageError> {
        let (from, to) = (self.resolve(kind, from)?, self.resolve(kind, to)?);
        if to.exists() {
            return Err(StorageError::AlreadyExists);
        }
        Ok(fs::rename(from, to)?)
    }

    /// Lists a directory, directories first then files, each sorted by name.
    pub fn read_directory(
        &self,
        kind: ArchiveKind,
        path: &str,
    ) -> Result<Vec<DirEntry>, StorageError> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.resolve(kind, path)?)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            entries.push(DirEntry {
                name,
                is_directory: metadata.is_dir(),
                size: if metadata.is_dir() { 0 } else { metadata.len() },
            });
        }
        entries.sort_by(|a, b| {
            b.is_directory
                .cmp(&a.is_directory)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};

    fn temp_storage(name: &str) -> Storage {
        let root =
            std::env::temp_dir().join(format!("aceris-storage-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let storage = Storage::new(root);
        storage.ensure_archive(ArchiveKind::SaveData).unwrap();
        storage
    }

    #[test]
    fn archive_ids_map_to_kinds() {
        assert_eq!(ArchiveKind::from_id(4), Some(ArchiveKind::SaveData));
        assert_eq!(ArchiveKind::from_id(9), Some(ArchiveKind::Sdmc));
        assert_eq!(ArchiveKind::from_id(3), None, "RomFS is not host storage");
        assert_eq!(ArchiveKind::from_id(0x1234_567B), None, "not SDMC");
        assert_eq!(ArchiveKind::from_id(6), None, "extdata needs its path");
        let mut path = Vec::new();
        for word in [1u32, 0x0000_1234, 0x0000_0000] {
            path.extend_from_slice(&word.to_le_bytes());
        }
        assert_eq!(
            ArchiveKind::from_id_and_path(6, &path),
            Some(ArchiveKind::ExtSaveData {
                media: 1,
                id: 0x1234
            })
        );
        assert_eq!(
            ArchiveKind::from_id_and_path(7, &path),
            Some(ArchiveKind::SharedExtSaveData { id: 0x1234 })
        );
        assert_eq!(ArchiveKind::from_id_and_path(6, &path[..8]), None);
        assert_eq!(
            ArchiveKind::from_id_and_path(4, &[]),
            Some(ArchiveKind::SaveData)
        );
    }

    #[test]
    fn extdata_ids_do_not_collide_and_format_info_round_trips() {
        let storage = temp_storage("extdata");
        let a = ArchiveKind::ExtSaveData {
            media: 1,
            id: 0x1111,
        };
        let b = ArchiveKind::ExtSaveData {
            media: 1,
            id: 0x2222,
        };
        assert!(!storage.archive_exists(a));
        assert!(matches!(
            storage.format_info(a),
            Err(StorageError::NotFound)
        ));
        let info = FormatInfo {
            total_size: 0x1000,
            directories: 3,
            files: 7,
            duplicate_data: true,
        };
        storage.create_archive(a, info).unwrap();
        assert!(matches!(
            storage.create_archive(a, info),
            Err(StorageError::AlreadyExists)
        ));
        assert!(!storage.archive_exists(b));
        storage.create_file(a, "/only-in-a", 1).unwrap();
        storage.create_archive(b, FormatInfo::default()).unwrap();
        assert!(storage.read_directory(b, "/").unwrap().is_empty());
        assert_eq!(storage.format_info(a).unwrap(), info);
        // Formatting erases the previous contents.
        storage.format_archive(a, FormatInfo::default()).unwrap();
        assert!(storage.read_directory(a, "/").unwrap().is_empty());
        storage.delete_archive(a).unwrap();
        assert!(!storage.archive_exists(a));
        assert!(matches!(
            storage.delete_archive(a),
            Err(StorageError::NotFound)
        ));
    }

    #[test]
    fn files_round_trip_and_create_is_exclusive() {
        let storage = temp_storage("files");
        let kind = ArchiveKind::SaveData;
        storage.create_file(kind, "/slot0.bin", 16).unwrap();
        assert!(matches!(
            storage.create_file(kind, "/slot0.bin", 16),
            Err(StorageError::AlreadyExists)
        ));
        let mut file = storage
            .open_file(kind, "/slot0.bin", true, true, false)
            .unwrap();
        file.seek(SeekFrom::Start(4)).unwrap();
        file.write_all(b"data").unwrap();
        drop(file);
        let mut file = storage
            .open_file(kind, "/slot0.bin", true, false, false)
            .unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(&bytes[4..8], b"data");
        assert!(matches!(
            storage.open_file(kind, "/missing", true, false, false),
            Err(StorageError::NotFound)
        ));
        storage.open_file(kind, "/made", true, true, true).unwrap();
        storage.delete_file(kind, "/made").unwrap();
    }

    #[test]
    fn sdmc_can_be_mounted_outside_the_per_game_storage_root() {
        let root = std::env::temp_dir().join(format!(
            "aceris-storage-sdmc-mount-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let per_game = root.join("per-game");
        let shared_sdmc = root.join("shared-sdmc");
        fs::create_dir_all(shared_sdmc.join("3ds")).unwrap();

        let mut storage = Storage::new(&per_game);
        storage.set_sdmc_root(&shared_sdmc);
        storage
            .create_file(ArchiveKind::Sdmc, "/3ds/dspfirm.cdc", 4)
            .unwrap();

        assert!(shared_sdmc.join("3ds/dspfirm.cdc").is_file());
        assert!(!per_game.join("sdmc").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn path_parser_requires_rooted_paths_and_rejects_invalid_host_characters() {
        let storage = temp_storage("paths");
        for path in [
            "relative.bin",
            "/../escape",
            "/a/../../b",
            "/a\\b",
            "C:/x",
            "/a:stream",
            "/a<b",
            "/a>b",
            "/a|b",
            "/a\"b",
            "/a*b",
            "/a?b",
        ] {
            assert!(
                matches!(
                    storage.open_file(ArchiveKind::SaveData, path, true, true, true),
                    Err(StorageError::InvalidPath)
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn guest_paths_normalize_dot_and_in_root_parent_components() {
        let storage = temp_storage("normalize-paths");
        let kind = ArchiveKind::SaveData;
        storage.create_directory(kind, "/folder").unwrap();
        storage.create_file(kind, "/target.bin", 4).unwrap();

        let normalized = storage
            .open_file(kind, "/folder/../target.bin", true, false, false)
            .unwrap();
        assert_eq!(normalized.metadata().unwrap().len(), 4);

        assert!(matches!(
            storage.open_file(kind, "/missing/../target.bin", true, false, false),
            Err(StorageError::NotFound)
        ));
        assert!(matches!(
            storage.open_file(kind, "/../../target.bin", true, false, false),
            Err(StorageError::InvalidPath)
        ));
    }

    #[test]
    fn directories_list_sorted_and_delete_rules_apply() {
        let storage = temp_storage("dirs");
        let kind = ArchiveKind::SaveData;
        storage.create_directory(kind, "/b").unwrap();
        storage.create_directory(kind, "/a").unwrap();
        storage.create_file(kind, "/z.bin", 3).unwrap();
        storage.create_file(kind, "/b/inner", 1).unwrap();
        let names: Vec<_> = storage
            .read_directory(kind, "/")
            .unwrap()
            .into_iter()
            .map(|entry| (entry.name, entry.is_directory, entry.size))
            .collect();
        assert_eq!(
            names,
            vec![
                ("a".to_string(), true, 0),
                ("b".to_string(), true, 0),
                ("z.bin".to_string(), false, 3)
            ]
        );
        assert!(matches!(
            storage.delete_directory(kind, "/b", false),
            Err(StorageError::NotEmpty)
        ));
        storage.delete_directory(kind, "/b", true).unwrap();
        storage.delete_directory(kind, "/a", false).unwrap();
        storage.rename(kind, "/z.bin", "/y.bin").unwrap();
        assert!(matches!(
            storage.rename(kind, "/missing", "/q"),
            Err(StorageError::NotFound)
        ));
    }
}
