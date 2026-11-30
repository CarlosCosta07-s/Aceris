//! User-provided KeyX and SEEDDB material for NCCH decryption.
//!
//! No retail keys or title seeds are bundled. Callers explicitly populate
//! KeyX values by AES keyslot and may attach a parsed system SEEDDB.

use std::fmt;

use super::{NcchHeader, crypto, seeddb::SeedDatabase};

/// Caller-owned NCCH key material, indexed by AES keyslot.
#[derive(Clone)]
pub struct NcchKeyStore {
    key_x_by_slot: [Option<[u8; 16]>; 0x40],
    seed_database: Option<SeedDatabase>,
}

impl Default for NcchKeyStore {
    fn default() -> Self {
        Self {
            key_x_by_slot: std::array::from_fn(|_| None),
            seed_database: None,
        }
    }
}

impl NcchKeyStore {
    /// Adds or replaces a KeyX value for one AES keyslot.
    pub fn set_key_x(&mut self, slot: u8, key_x: [u8; 16]) -> Result<(), NcchKeyStoreError> {
        let entry = self
            .key_x_by_slot
            .get_mut(usize::from(slot))
            .ok_or(NcchKeyStoreError::InvalidKeySlot(slot))?;
        *entry = Some(key_x);
        Ok(())
    }

    /// Removes a configured KeyX value from one AES keyslot.
    pub fn clear_key_x(&mut self, slot: u8) -> Result<bool, NcchKeyStoreError> {
        let entry = self
            .key_x_by_slot
            .get_mut(usize::from(slot))
            .ok_or(NcchKeyStoreError::InvalidKeySlot(slot))?;
        Ok(entry.take().is_some())
    }

    /// Returns whether KeyX material is available for a slot.
    pub fn has_key_x(&self, slot: u8) -> Result<bool, NcchKeyStoreError> {
        let entry = self
            .key_x_by_slot
            .get(usize::from(slot))
            .ok_or(NcchKeyStoreError::InvalidKeySlot(slot))?;
        Ok(entry.is_some())
    }

    /// Replaces the caller-provided title seed database.
    pub fn set_seed_database(&mut self, database: SeedDatabase) {
        self.seed_database = Some(database);
    }

    /// Removes the currently configured title seed database.
    pub fn clear_seed_database(&mut self) {
        self.seed_database = None;
    }

    /// Derives the two normal keys required by this NCCH header.
    ///
    /// The menu-info group always uses KeyX from slot 0x2C. The content group
    /// uses the slot selected by NCCH flag byte 3. Seed Crypto titles must
    /// have a matching entry in the attached user-provided SEEDDB.
    pub fn derive_keys(&self, header: &NcchHeader) -> Result<crypto::NcchKeys, NcchKeyStoreError> {
        if header.flags[7] & 0x01 != 0 {
            return Err(NcchKeyStoreError::Crypto(
                crypto::NcchCryptoError::FixedCryptoKeyUnsupported,
            ));
        }

        const MENU_INFO_SLOT: u8 = 0x2C;
        let menu_info_key_x = self.key_x_for_slot(MENU_INFO_SLOT)?;
        let content_slot = header
            .content_keyslot()
            .map_err(NcchKeyStoreError::Crypto)?;
        let content_key_x = if content_slot == MENU_INFO_SLOT {
            menu_info_key_x
        } else {
            self.key_x_for_slot(content_slot)?
        };

        let seed = if header.requires_content_lock_seed() {
            let database = self
                .seed_database
                .as_ref()
                .ok_or(NcchKeyStoreError::MissingSeedDatabase)?;
            Some(
                *database
                    .get(header.program_id)
                    .ok_or(NcchKeyStoreError::MissingSeed {
                        title_id: header.program_id,
                    })?,
            )
        } else {
            None
        };

        header
            .derive_ncch_keys(menu_info_key_x, content_key_x, seed)
            .map_err(NcchKeyStoreError::Crypto)
    }

    fn key_x_for_slot(&self, slot: u8) -> Result<[u8; 16], NcchKeyStoreError> {
        self.key_x_by_slot
            .get(usize::from(slot))
            .copied()
            .flatten()
            .ok_or(NcchKeyStoreError::MissingKeyX(slot))
    }
}

impl fmt::Debug for NcchKeyStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NcchKeyStore")
            .field(
                "configured_key_slots",
                &self.key_x_by_slot.map(|entry| entry.is_some()),
            )
            .field(
                "seed_database_entries",
                &self.seed_database.as_ref().map(SeedDatabase::len),
            )
            .field("key_bytes", &"[REDACTED]")
            .finish()
    }
}

/// Missing or invalid caller-provided NCCH key material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NcchKeyStoreError {
    InvalidKeySlot(u8),
    MissingKeyX(u8),
    MissingSeedDatabase,
    MissingSeed { title_id: u64 },
    Crypto(crypto::NcchCryptoError),
}

impl fmt::Display for NcchKeyStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKeySlot(slot) => {
                write!(formatter, "AES keyslot {slot:#04x} is outside 0x00..0x3F")
            }
            Self::MissingKeyX(slot) => {
                write!(
                    formatter,
                    "caller-supplied KeyX for AES keyslot {slot:#04x} is missing"
                )
            }
            Self::MissingSeedDatabase => {
                formatter.write_str("Seed Crypto requires a caller-provided SEEDDB")
            }
            Self::MissingSeed { title_id } => {
                write!(formatter, "SEEDDB has no seed for title {title_id:#018x}")
            }
            Self::Crypto(error) => write!(formatter, "NCCH key derivation failed: {error}"),
        }
    }
}

impl std::error::Error for NcchKeyStoreError {}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM_ID: u64 = 0x0004_0000_1234_5678;
    const SIGNATURE_KEY_Y: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
        0x0F,
    ];

    fn make_header(crypto_method: u8, flags_7: u8, seed: Option<[u8; 16]>) -> NcchHeader {
        let mut bytes = vec![0; super::super::HEADER_SIZE];
        bytes[..16].copy_from_slice(&SIGNATURE_KEY_Y);
        bytes[0x100..0x104].copy_from_slice(b"NCCH");
        bytes[0x104..0x108].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x112..0x114].copy_from_slice(&2u16.to_le_bytes());
        bytes[0x118..0x120].copy_from_slice(&PROGRAM_ID.to_le_bytes());
        bytes[0x18B] = crypto_method;
        bytes[0x18F] = flags_7;
        if let Some(seed) = seed {
            let verification = crypto::content_lock_seed_verification_hash(seed, PROGRAM_ID);
            bytes[0x114..0x118].copy_from_slice(&verification.to_le_bytes());
        }
        NcchHeader::parse(&bytes, 0x1_0000).unwrap()
    }

    fn one_seed_database(title_id: u64, seed: [u8; 16]) -> SeedDatabase {
        let mut bytes = vec![0; super::super::seeddb::MIN_FILE_SIZE];
        bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        bytes[super::super::seeddb::TITLE_IDS_OFFSET..super::super::seeddb::TITLE_IDS_OFFSET + 8]
            .copy_from_slice(&title_id.to_le_bytes());
        bytes[super::super::seeddb::SEEDS_OFFSET..super::super::seeddb::SEEDS_OFFSET + 16]
            .copy_from_slice(&seed);
        SeedDatabase::parse(&bytes).unwrap()
    }

    #[test]
    fn selects_content_key_x_slot_and_reuses_slot_2c_for_legacy_crypto() {
        let header = make_header(0x01, 0, None);
        let mut keys = NcchKeyStore::default();
        let menu_key_x = [0x11; 16];
        let content_key_x = [0x22; 16];
        keys.set_key_x(0x2C, menu_key_x).unwrap();
        keys.set_key_x(0x25, content_key_x).unwrap();

        let derived = keys.derive_keys(&header).unwrap();
        assert_eq!(
            derived.menu_info,
            crypto::derive_normal_key(menu_key_x, SIGNATURE_KEY_Y)
        );
        assert_eq!(
            derived.content,
            crypto::derive_normal_key(content_key_x, SIGNATURE_KEY_Y)
        );

        let legacy_header = make_header(0x00, 0, None);
        let mut legacy_keys = NcchKeyStore::default();
        legacy_keys.set_key_x(0x2C, menu_key_x).unwrap();
        let legacy = legacy_keys.derive_keys(&legacy_header).unwrap();
        assert_eq!(
            legacy.menu_info,
            crypto::derive_normal_key(menu_key_x, SIGNATURE_KEY_Y)
        );
        assert_eq!(legacy.content, legacy.menu_info);
    }

    #[test]
    fn reports_missing_key_x_for_the_selected_content_slot() {
        let header = make_header(0x0A, 0, None);
        let mut keys = NcchKeyStore::default();
        keys.set_key_x(0x2C, [0x11; 16]).unwrap();
        assert_eq!(
            keys.derive_keys(&header),
            Err(NcchKeyStoreError::MissingKeyX(0x18))
        );
    }

    #[test]
    fn seed_database_is_required_and_seed_is_selected_by_program_id() {
        let seed = [0x33; 16];
        let header = make_header(0x01, 0x20, Some(seed));
        let mut keys = NcchKeyStore::default();
        keys.set_key_x(0x2C, [0x11; 16]).unwrap();
        keys.set_key_x(0x25, [0x22; 16]).unwrap();
        assert_eq!(
            keys.derive_keys(&header),
            Err(NcchKeyStoreError::MissingSeedDatabase)
        );

        keys.set_seed_database(one_seed_database(PROGRAM_ID, seed));
        let derived = keys.derive_keys(&header).unwrap();
        let seeded_key_y = crypto::derive_seeded_key_y(SIGNATURE_KEY_Y, seed);
        assert_eq!(
            derived.content,
            crypto::derive_normal_key([0x22; 16], seeded_key_y)
        );
        assert_eq!(
            derived.menu_info,
            crypto::derive_normal_key([0x11; 16], SIGNATURE_KEY_Y)
        );
    }

    #[test]
    fn rejects_missing_title_seed_and_seed_verification_mismatch() {
        let expected_seed = [0x33; 16];
        let header = make_header(0x01, 0x20, Some(expected_seed));
        let mut keys = NcchKeyStore::default();
        keys.set_key_x(0x2C, [0x11; 16]).unwrap();
        keys.set_key_x(0x25, [0x22; 16]).unwrap();
        keys.set_seed_database(one_seed_database(PROGRAM_ID + 1, expected_seed));
        assert_eq!(
            keys.derive_keys(&header),
            Err(NcchKeyStoreError::MissingSeed {
                title_id: PROGRAM_ID
            })
        );

        keys.set_seed_database(one_seed_database(PROGRAM_ID, [0x44; 16]));
        assert!(matches!(
            keys.derive_keys(&header),
            Err(NcchKeyStoreError::Crypto(
                crypto::NcchCryptoError::ContentLockSeedMismatch { .. }
            ))
        ));
    }

    #[test]
    fn rejects_invalid_slots_and_redacts_debug_output() {
        let mut keys = NcchKeyStore::default();
        assert_eq!(
            keys.set_key_x(0x40, [0x11; 16]),
            Err(NcchKeyStoreError::InvalidKeySlot(0x40))
        );
        keys.set_key_x(0x2C, [0x11; 16]).unwrap();
        assert!(!format!("{keys:?}").contains("1111111111111111"));
        assert!(format!("{keys:?}").contains("[REDACTED]"));
    }
}
