//! Reopenable sources for game images.
//!
//! A source is intentionally distinct from a single reader: some loaders need
//! independent passes over one image (for example, executable loading and
//! later RomFS access). Platform front-ends can implement this contract for
//! local files, Android document providers, or other seekable storage backends.

use std::{
    fs::File,
    io::{self, Read, Seek},
    path::{Path, PathBuf},
};

/// A reader that supports both sequential reads and random access.
pub trait ReadSeek: Read + Seek {}

impl<T: Read + Seek + ?Sized> ReadSeek for T {}

/// Reopens a game image whenever the core needs another independent pass.
///
/// Implementations must return an independently owned reader positioned at
/// byte zero. The reader must not borrow from `self`, because the core may keep
/// it alive after the source object is dropped (for example, while serving RomFS).
pub trait GameImageSource {
    fn open_reader(&self) -> io::Result<Box<dyn ReadSeek>>;
}

/// Desktop/local-filesystem source backed by a path.
///
/// This is an adapter, not a universal game identity: non-filesystem
/// providers should implement GameImageSource directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathImageSource {
    path: PathBuf,
}

impl PathImageSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl GameImageSource for PathImageSource {
    fn open_reader(&self) -> io::Result<Box<dyn ReadSeek>> {
        Ok(Box::new(File::open(&self.path)?))
    }
}
