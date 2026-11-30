//! In-memory model of the console's configuration savegame (`cfg` services).
//!
//! A real console keeps these blocks in system save data `00010017`, file
//! `/config`. Aceris formats a fresh store with neutral development defaults
//! on every boot. The block IDs, sizes and meanings come from the public
//! 3dbrew "Config Savegame" page. Sizes marked *generous* are rounded up where
//! the documentation is unclear; reads may request any size up to the block
//! size, so a generous size never rejects a correct request. None of this has
//! been verified against a console's real savegame.

use std::collections::BTreeMap;

/// Who may read a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Readable through `cfg:u` as well as the system services.
    User,
    /// Only readable/writable through `cfg:s` and `cfg:i`.
    System,
}

/// Why a block access failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CfgError {
    /// The block does not exist in the savegame.
    NotFound,
    /// The block exists but the caller's service may not read it.
    AccessDenied,
    /// The request is larger than the block.
    InvalidSize,
}

/// Static description of one block.
#[derive(Clone, Copy, Debug)]
pub struct BlockSpec {
    pub id: u32,
    pub size: usize,
    pub access: Access,
}

const fn user(id: u32, size: usize) -> BlockSpec {
    BlockSpec {
        id,
        size,
        access: Access::User,
    }
}

const fn system(id: u32, size: usize) -> BlockSpec {
    BlockSpec {
        id,
        size,
        access: Access::System,
    }
}

pub const BLOCK_RTC_COMPENSATION: u32 = 0x0001_0000;
pub const BLOCK_AUDIO_CALIBRATION: u32 = 0x0002_0000;
pub const BLOCK_USER_TIME_OFFSET: u32 = 0x0003_0001;
pub const BLOCK_TOUCH_CALIBRATION: u32 = 0x0004_0000;
pub const BLOCK_CIRCLE_PAD_CALIBRATION: u32 = 0x0004_0001;
pub const BLOCK_BACKLIGHT: u32 = 0x0005_0001;
pub const BLOCK_STEREO_CAMERA: u32 = 0x0005_0005;
pub const BLOCK_SOUND_OUTPUT: u32 = 0x0007_0001;
pub const BLOCK_CONSOLE_UNIQUE_ID_1: u32 = 0x0009_0000;
pub const BLOCK_CONSOLE_UNIQUE_ID_2: u32 = 0x0009_0001;
pub const BLOCK_CONSOLE_UNIQUE_ID_3: u32 = 0x0009_0002;
pub const BLOCK_USERNAME: u32 = 0x000A_0000;
pub const BLOCK_BIRTHDAY: u32 = 0x000A_0001;
pub const BLOCK_LANGUAGE: u32 = 0x000A_0002;
pub const BLOCK_COUNTRY_INFO: u32 = 0x000B_0000;
pub const BLOCK_COUNTRY_NAME: u32 = 0x000B_0001;
pub const BLOCK_STATE_NAME: u32 = 0x000B_0002;
pub const BLOCK_LATITUDE_LONGITUDE: u32 = 0x000B_0003;
pub const BLOCK_PARENTAL_RESTRICTIONS: u32 = 0x000C_0000;
pub const BLOCK_COPPACS: u32 = 0x000C_0001;
pub const BLOCK_PARENTAL_EMAIL: u32 = 0x000C_0002;
pub const BLOCK_EULA_VERSION: u32 = 0x000D_0000;
pub const BLOCK_SYSTEM_MODEL: u32 = 0x000F_0004;
pub const BLOCK_NETWORK_UPDATES: u32 = 0x000F_0005;

/// Every block the formatted savegame contains.
pub const BLOCKS: &[BlockSpec] = &[
    system(BLOCK_RTC_COMPENSATION, 0x2),
    system(BLOCK_AUDIO_CALIBRATION, 0x88), // generous
    system(0x0003_0000, 0x8),
    system(BLOCK_USER_TIME_OFFSET, 0x8),
    system(0x0003_0002, 0x8),
    system(BLOCK_TOUCH_CALIBRATION, 0x10),
    system(BLOCK_CIRCLE_PAD_CALIBRATION, 0x1C),
    system(0x0004_0002, 0x20), // accelerometer/gyro, generous
    system(0x0004_0003, 0x20), // generous
    system(0x0004_0004, 0x20), // C-stick (New 3DS), generous
    system(0x0005_0000, 0x20), // screen flicker, generous
    system(BLOCK_BACKLIGHT, 0x2),
    system(0x0005_0002, 0x40), // backlight PWM, generous
    system(0x0005_0003, 0x20), // generous
    system(0x0005_0004, 0x20), // generous
    user(BLOCK_STEREO_CAMERA, 0x20),
    system(0x0005_0006, 0x20),  // generous
    system(0x0005_0007, 0x4),   // generous
    system(0x0005_0008, 0x110), // generous
    user(0x0005_0009, 0x8),
    system(0x0006_0000, 0x4),   // generous
    system(0x0007_0000, 0x110), // generous
    user(BLOCK_SOUND_OUTPUT, 0x1),
    user(0x0007_0002, 0x1),
    system(0x0008_0000, 0xC00), // Wi-Fi slot 1
    system(0x0008_0001, 0xC00), // Wi-Fi slot 2
    system(0x0008_0002, 0xC00), // Wi-Fi slot 3
    system(BLOCK_CONSOLE_UNIQUE_ID_1, 0x8),
    system(BLOCK_CONSOLE_UNIQUE_ID_2, 0x8),
    system(BLOCK_CONSOLE_UNIQUE_ID_3, 0x4),
    user(BLOCK_USERNAME, 0x1C),
    user(BLOCK_BIRTHDAY, 0x2),
    user(BLOCK_LANGUAGE, 0x1),
    user(BLOCK_COUNTRY_INFO, 0x4),
    user(BLOCK_COUNTRY_NAME, 0x800),
    user(BLOCK_STATE_NAME, 0x800),
    user(BLOCK_LATITUDE_LONGITUDE, 0x4),
    user(BLOCK_PARENTAL_RESTRICTIONS, 0xC0),
    user(BLOCK_COPPACS, 0x14),
    system(BLOCK_PARENTAL_EMAIL, 0x200),
    user(BLOCK_EULA_VERSION, 0x4),
    system(0x000E_0000, 0xC0), // generous
    user(0x000F_0001, 0x8),
    user(BLOCK_SYSTEM_MODEL, 0x4),
    user(BLOCK_NETWORK_UPDATES, 0x4), // generous
];

/// System languages (`BLOCK_LANGUAGE` values).
pub const LANGUAGE_JAPANESE: u8 = 0;
pub const LANGUAGE_ENGLISH: u8 = 1;
pub const LANGUAGE_PORTUGUESE: u8 = 9;

/// Country code for the United States (3dbrew country list).
pub const COUNTRY_USA: u8 = 49;

/// Console models (`BLOCK_SYSTEM_MODEL` byte 0 and `GetSystemModel`).
pub const MODEL_3DS: u8 = 0;
pub const MODEL_3DS_XL: u8 = 1;
pub const MODEL_NEW_3DS: u8 = 2;
pub const MODEL_2DS: u8 = 3;
pub const MODEL_NEW_3DS_XL: u8 = 4;
pub const MODEL_NEW_2DS_XL: u8 = 5;

/// Default user name shown by games that greet the player.
pub const DEFAULT_USERNAME: &str = "Aceris";

/// Stereo camera calibration: eight little-endian floats describing the
/// outer cameras and the parallax used by 3D titles.
const DEFAULT_STEREO_CAMERA: [f32; 8] = [
    62.0, 289.0, 76.806_45, 46.083_87, 10.0, 5.0, 55.581_49, 21.567_62,
];

/// The configuration savegame: block id -> bytes.
#[derive(Clone, Debug)]
pub struct ConfigSavegame {
    blocks: BTreeMap<u32, Vec<u8>>,
}

impl Default for ConfigSavegame {
    fn default() -> Self {
        Self::formatted()
    }
}

impl ConfigSavegame {
    /// A freshly formatted savegame with Aceris' neutral defaults.
    pub fn formatted() -> Self {
        let mut blocks: BTreeMap<u32, Vec<u8>> = BLOCKS
            .iter()
            .map(|spec| (spec.id, vec![0; spec.size]))
            .collect();
        let mut set = |id: u32, offset: usize, bytes: &[u8]| {
            let block = blocks.get_mut(&id).expect("default targets a known block");
            block[offset..offset + bytes.len()].copy_from_slice(bytes);
        };

        let camera: Vec<u8> = DEFAULT_STEREO_CAMERA
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        set(BLOCK_STEREO_CAMERA, 0, &camera);
        set(BLOCK_SOUND_OUTPUT, 0, &[1]); // stereo
        set(BLOCK_BACKLIGHT, 0, &[0, 2]);
        set(BLOCK_BIRTHDAY, 0, &[1, 1]); // month, day
        set(BLOCK_LANGUAGE, 0, &[LANGUAGE_ENGLISH]);
        // Bytes 2 and 3 hold the state/province and the country codes.
        set(BLOCK_COUNTRY_INFO, 0, &[0, 0, 2, COUNTRY_USA]);
        // The EULA version the user agreed to; 0x7F7F accepts every version.
        set(BLOCK_EULA_VERSION, 0, &[0x7F, 0x7F, 0, 0]);
        set(BLOCK_SYSTEM_MODEL, 0, &[MODEL_3DS, 0, 0, 0]);
        set(BLOCK_NETWORK_UPDATES, 0, &[1, 0, 0, 0]);
        set(
            BLOCK_CONSOLE_UNIQUE_ID_1,
            0,
            &0x0000_ACE1_5000_0001u64.to_le_bytes(),
        );
        set(
            BLOCK_CONSOLE_UNIQUE_ID_2,
            0,
            &0x0000_ACE1_5000_0001u64.to_le_bytes(),
        );
        set(BLOCK_CONSOLE_UNIQUE_ID_3, 0, &0x0000_0001u32.to_le_bytes());

        let mut savegame = Self { blocks };
        savegame.set_username(DEFAULT_USERNAME);
        // The country name is stored once per system language (16 x 0x40 bytes).
        let name = utf16_padded("United States", 0x40);
        let block = savegame.blocks.get_mut(&BLOCK_COUNTRY_NAME).unwrap();
        for slot in block.chunks_exact_mut(0x40) {
            slot.copy_from_slice(&name);
        }
        savegame
    }

    /// Looks up a block's description.
    pub fn spec(id: u32) -> Option<&'static BlockSpec> {
        BLOCKS.iter().find(|spec| spec.id == id)
    }

    /// Reads the first `size` bytes of a block.
    pub fn read(&self, id: u32, size: usize, system_access: bool) -> Result<&[u8], CfgError> {
        let spec = Self::spec(id).ok_or(CfgError::NotFound)?;
        if spec.access == Access::System && !system_access {
            return Err(CfgError::AccessDenied);
        }
        if size > spec.size {
            return Err(CfgError::InvalidSize);
        }
        Ok(&self.blocks[&id][..size])
    }

    /// Overwrites the first `data.len()` bytes of a block (system services only).
    pub fn write(&mut self, id: u32, data: &[u8]) -> Result<(), CfgError> {
        let spec = Self::spec(id).ok_or(CfgError::NotFound)?;
        if data.len() > spec.size {
            return Err(CfgError::InvalidSize);
        }
        self.blocks.get_mut(&id).unwrap()[..data.len()].copy_from_slice(data);
        Ok(())
    }

    /// The configured system language.
    pub fn language(&self) -> u8 {
        self.blocks[&BLOCK_LANGUAGE][0]
    }

    /// Changes the system language reported to games.
    pub fn set_language(&mut self, language: u8) {
        self.blocks.get_mut(&BLOCK_LANGUAGE).unwrap()[0] = language;
    }

    /// The configured console model.
    pub fn system_model(&self) -> u8 {
        self.blocks[&BLOCK_SYSTEM_MODEL][0]
    }

    /// The configured country code.
    pub fn country(&self) -> u8 {
        self.blocks[&BLOCK_COUNTRY_INFO][3]
    }

    /// Stores a user name (at most 10 UTF-16 units; longer names are cut).
    pub fn set_username(&mut self, name: &str) {
        let block = self.blocks.get_mut(&BLOCK_USERNAME).unwrap();
        block.fill(0);
        let units: Vec<u16> = name.encode_utf16().take(10).collect();
        for (index, unit) in units.iter().enumerate() {
            block[index * 2..index * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
    }

    /// The stored user name.
    pub fn username(&self) -> String {
        let block = &self.blocks[&BLOCK_USERNAME];
        let units: Vec<u16> = block[..0x16]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16_lossy(&units)
    }

    /// A stable per-console hash used by `GenHashConsoleUnique`.
    pub fn console_unique_hash(&self, salt: u32) -> u64 {
        let id = u64::from_le_bytes(
            self.blocks[&BLOCK_CONSOLE_UNIQUE_ID_1][..8]
                .try_into()
                .unwrap(),
        );
        // FNV-1a over the id and the 20-bit salt.
        let mut hash = 0xCBF2_9CE4_8422_2325u64;
        for byte in id
            .to_le_bytes()
            .into_iter()
            .chain((salt & 0xF_FFFF).to_le_bytes())
        {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        hash
    }
}

fn utf16_padded(text: &str, size: usize) -> Vec<u8> {
    let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    bytes.resize(size, 0);
    bytes
}

/// 3dbrew country codes with their ISO 3166 two-letter strings.
const COUNTRY_CODES: &[(u16, [u8; 2])] = &[
    (1, *b"JP"),
    (8, *b"AI"),
    (9, *b"AG"),
    (10, *b"AR"),
    (11, *b"AW"),
    (12, *b"BS"),
    (13, *b"BB"),
    (14, *b"BZ"),
    (15, *b"BO"),
    (16, *b"BR"),
    (17, *b"VG"),
    (18, *b"CA"),
    (19, *b"KY"),
    (20, *b"CL"),
    (21, *b"CO"),
    (22, *b"CR"),
    (23, *b"DM"),
    (24, *b"DO"),
    (25, *b"EC"),
    (26, *b"SV"),
    (27, *b"GF"),
    (28, *b"GD"),
    (29, *b"GP"),
    (30, *b"GT"),
    (31, *b"GY"),
    (32, *b"HT"),
    (33, *b"HN"),
    (34, *b"JM"),
    (35, *b"MQ"),
    (36, *b"MX"),
    (37, *b"MS"),
    (38, *b"AN"),
    (39, *b"NI"),
    (40, *b"PA"),
    (41, *b"PY"),
    (42, *b"PE"),
    (43, *b"KN"),
    (44, *b"LC"),
    (45, *b"VC"),
    (46, *b"SR"),
    (47, *b"TT"),
    (48, *b"TC"),
    (49, *b"US"),
    (50, *b"UY"),
    (51, *b"VI"),
    (52, *b"VE"),
    (64, *b"AL"),
    (65, *b"AU"),
    (66, *b"AT"),
    (67, *b"BE"),
    (68, *b"BA"),
    (69, *b"BW"),
    (70, *b"BG"),
    (71, *b"HR"),
    (72, *b"CY"),
    (73, *b"CZ"),
    (74, *b"DK"),
    (75, *b"EE"),
    (76, *b"FI"),
    (77, *b"FR"),
    (78, *b"DE"),
    (79, *b"GR"),
    (80, *b"HU"),
    (81, *b"IS"),
    (82, *b"IE"),
    (83, *b"IT"),
    (84, *b"LV"),
    (85, *b"LS"),
    (86, *b"LI"),
    (87, *b"LT"),
    (88, *b"LU"),
    (89, *b"MK"),
    (90, *b"MT"),
    (91, *b"ME"),
    (92, *b"MZ"),
    (93, *b"NA"),
    (94, *b"NL"),
    (95, *b"NZ"),
    (96, *b"NO"),
    (97, *b"PL"),
    (98, *b"PT"),
    (99, *b"RO"),
    (100, *b"RU"),
    (101, *b"RS"),
    (102, *b"SK"),
    (103, *b"SI"),
    (104, *b"ZA"),
    (105, *b"ES"),
    (106, *b"SZ"),
    (107, *b"SE"),
    (108, *b"CH"),
    (109, *b"TR"),
    (110, *b"GB"),
    (111, *b"ZM"),
    (112, *b"ZW"),
    (113, *b"AZ"),
    (114, *b"MR"),
    (115, *b"ML"),
    (116, *b"NE"),
    (117, *b"TD"),
    (118, *b"SD"),
    (119, *b"ER"),
    (120, *b"DJ"),
    (121, *b"SO"),
    (128, *b"TW"),
    (136, *b"KR"),
    (144, *b"HK"),
    (145, *b"MO"),
    (152, *b"ID"),
    (153, *b"SG"),
    (154, *b"TH"),
    (155, *b"PH"),
    (156, *b"MY"),
    (160, *b"CN"),
    (168, *b"AE"),
    (169, *b"IN"),
    (170, *b"EG"),
    (171, *b"OM"),
    (172, *b"QA"),
    (173, *b"KW"),
    (174, *b"SA"),
    (175, *b"SY"),
    (176, *b"BH"),
    (177, *b"JO"),
    (184, *b"SM"),
    (185, *b"VA"),
    (186, *b"BM"),
];

/// `GetCountryCodeString`: country id -> two ASCII letters packed little-endian.
pub fn country_code_string(id: u16) -> Option<u32> {
    COUNTRY_CODES
        .iter()
        .find(|(code, _)| *code == id)
        .map(|(_, letters)| u32::from(u16::from_le_bytes(*letters)))
}

/// `GetCountryCodeID`: packed two-letter string -> country id.
pub fn country_code_id(string: u16) -> Option<u16> {
    let letters = string.to_le_bytes();
    COUNTRY_CODES
        .iter()
        .find(|(_, code)| *code == letters)
        .map(|(id, _)| *id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_documented_block_is_formatted_with_its_size() {
        let savegame = ConfigSavegame::formatted();
        let mut ids = std::collections::BTreeSet::new();
        for spec in BLOCKS {
            assert!(ids.insert(spec.id), "duplicate block {:#010X}", spec.id);
            assert_eq!(
                savegame.read(spec.id, spec.size, true).unwrap().len(),
                spec.size
            );
        }
        assert_eq!(savegame.read(0xDEAD_BEEF, 1, true), Err(CfgError::NotFound));
    }

    #[test]
    fn defaults_cover_the_blocks_games_read_at_boot() {
        let savegame = ConfigSavegame::formatted();
        assert_eq!(savegame.language(), LANGUAGE_ENGLISH);
        assert_eq!(savegame.country(), COUNTRY_USA);
        assert_eq!(savegame.username(), DEFAULT_USERNAME);
        assert_eq!(
            savegame.read(BLOCK_EULA_VERSION, 2, false).unwrap(),
            &[0x7F, 0x7F]
        );
        let camera = savegame.read(BLOCK_STEREO_CAMERA, 0x20, false).unwrap();
        assert_eq!(f32::from_le_bytes(camera[0..4].try_into().unwrap()), 62.0);
        let name = savegame.read(BLOCK_COUNTRY_NAME, 0x800, false).unwrap();
        assert_eq!(&name[0x40..0x42], &[b'U', 0]);
    }

    #[test]
    fn access_flags_and_sizes_are_enforced() {
        let mut savegame = ConfigSavegame::formatted();
        assert_eq!(
            savegame.read(BLOCK_CONSOLE_UNIQUE_ID_1, 8, false),
            Err(CfgError::AccessDenied)
        );
        assert!(savegame.read(BLOCK_CONSOLE_UNIQUE_ID_1, 8, true).is_ok());
        assert_eq!(
            savegame.read(BLOCK_LANGUAGE, 2, false),
            Err(CfgError::InvalidSize)
        );
        // Shorter reads return a prefix.
        assert_eq!(savegame.read(BLOCK_USERNAME, 2, false).unwrap(), &[b'A', 0]);
        savegame
            .write(BLOCK_LANGUAGE, &[LANGUAGE_PORTUGUESE])
            .unwrap();
        assert_eq!(savegame.language(), LANGUAGE_PORTUGUESE);
        assert_eq!(
            savegame.write(BLOCK_LANGUAGE, &[1, 2]),
            Err(CfgError::InvalidSize)
        );
        savegame.set_username("ABCDEFGHIJKLMN");
        assert_eq!(savegame.username(), "ABCDEFGHIJ");
    }

    #[test]
    fn country_codes_round_trip() {
        let us = country_code_string(49).unwrap();
        assert_eq!(us, u32::from(u16::from_le_bytes(*b"US")));
        assert_eq!(country_code_id(us as u16), Some(49));
        assert_eq!(country_code_id(u16::from_le_bytes(*b"BR")), Some(16));
        assert_eq!(country_code_string(2), None);
        assert_eq!(country_code_id(u16::from_le_bytes(*b"ZZ")), None);
    }

    #[test]
    fn console_hash_depends_on_salt_only_through_its_low_twenty_bits() {
        let savegame = ConfigSavegame::formatted();
        assert_eq!(
            savegame.console_unique_hash(0x12345),
            savegame.console_unique_hash(0xFFF1_2345)
        );
        assert_ne!(
            savegame.console_unique_hash(1),
            savegame.console_unique_hash(2)
        );
    }
}
