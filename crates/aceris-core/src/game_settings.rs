//! Per-game emulation settings and configurable hotkeys.
//!
//! Original Aceris design: small `key=value` text files with a strict
//! parser. Unknown keys and invalid values fall back to defaults so a
//! hand-edited file can never prevent a game from starting.

use std::collections::BTreeMap;

/// Texture sampling filter requested for guest textures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextureFilter {
    #[default]
    Nearest,
    Linear,
    Sharp,
}

impl TextureFilter {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Nearest => "nearest",
            Self::Linear => "linear",
            Self::Sharp => "sharp",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "nearest" => Self::Nearest,
            "linear" => Self::Linear,
            "sharp" => Self::Sharp,
            _ => return None,
        })
    }
}

/// Settings that can differ from game to game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameSettings {
    /// Frame limiter as a percentage of full speed; 0 means unlimited.
    pub frame_limit_percent: u16,
    /// Speed used while the turbo hotkey is held, in percent (0 = unlimited).
    pub turbo_percent: u16,
    /// Internal resolution multiplier, 1..=10.
    pub resolution_scale: u8,
    pub texture_filter: TextureFilter,
    /// Whether the game's cheats are applied.
    pub cheats_enabled: bool,
}

impl Default for GameSettings {
    fn default() -> Self {
        Self {
            frame_limit_percent: 100,
            turbo_percent: 300,
            resolution_scale: 1,
            texture_filter: TextureFilter::default(),
            cheats_enabled: true,
        }
    }
}

impl GameSettings {
    pub fn serialize(&self) -> String {
        format!(
            "frame_limit_percent={}\nturbo_percent={}\nresolution_scale={}\ntexture_filter={}\ncheats_enabled={}\n",
            self.frame_limit_percent,
            self.turbo_percent,
            self.resolution_scale,
            self.texture_filter.id(),
            self.cheats_enabled
        )
    }

    /// Parses settings, replacing anything unknown or out of range with the default.
    pub fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "frame_limit_percent" => {
                    if let Ok(v) = value.parse::<u16>().map(|v| v.min(1000)) {
                        settings.frame_limit_percent = v;
                    }
                }
                "turbo_percent" => {
                    if let Ok(v) = value.parse::<u16>().map(|v| v.min(1000)) {
                        settings.turbo_percent = v;
                    }
                }
                "resolution_scale" => {
                    if let Ok(v) = value.parse::<u8>() {
                        if (1..=10).contains(&v) {
                            settings.resolution_scale = v;
                        }
                    }
                }
                "texture_filter" => {
                    if let Some(v) = TextureFilter::parse(value) {
                        settings.texture_filter = v;
                    }
                }
                "cheats_enabled" => {
                    if let Ok(v) = value.parse::<bool>() {
                        settings.cheats_enabled = v;
                    }
                }
                _ => {}
            }
        }
        settings
    }

    /// Nanoseconds of wall-clock time one 60 Hz frame should take, or `None`
    /// when unlimited.
    pub fn frame_budget_nanos(&self, turbo_held: bool) -> Option<u64> {
        let percent = if turbo_held {
            self.turbo_percent
        } else {
            self.frame_limit_percent
        };
        (percent != 0).then(|| 16_666_667u64 * 100 / u64::from(percent))
    }
}

/// Actions that can be bound to a host key or button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hotkey {
    Turbo,
    SaveState,
    LoadState,
    Screenshot,
    ToggleCheats,
    CycleLayout,
    Pause,
    FrameAdvance,
    ToggleFullscreen,
}

impl Hotkey {
    pub const ALL: [Self; 9] = [
        Self::Turbo,
        Self::SaveState,
        Self::LoadState,
        Self::Screenshot,
        Self::ToggleCheats,
        Self::CycleLayout,
        Self::Pause,
        Self::FrameAdvance,
        Self::ToggleFullscreen,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Turbo => "turbo",
            Self::SaveState => "save_state",
            Self::LoadState => "load_state",
            Self::Screenshot => "screenshot",
            Self::ToggleCheats => "toggle_cheats",
            Self::CycleLayout => "cycle_layout",
            Self::Pause => "pause",
            Self::FrameAdvance => "frame_advance",
            Self::ToggleFullscreen => "toggle_fullscreen",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|hotkey| hotkey.id() == id)
    }
}

/// Host-key names (frontend-defined strings such as `F5` or `Pad:Select+R`)
/// bound to each hotkey.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeyMap {
    bindings: BTreeMap<Hotkey, String>,
}

impl Default for HotkeyMap {
    fn default() -> Self {
        let defaults = [
            (Hotkey::Turbo, "Tab"),
            (Hotkey::SaveState, "F5"),
            (Hotkey::LoadState, "F7"),
            (Hotkey::Screenshot, "F12"),
            (Hotkey::ToggleCheats, "F9"),
            (Hotkey::CycleLayout, "F10"),
            (Hotkey::Pause, "Pause"),
            (Hotkey::FrameAdvance, "F6"),
            (Hotkey::ToggleFullscreen, "F11"),
        ];
        Self {
            bindings: defaults
                .into_iter()
                .map(|(hotkey, key)| (hotkey, key.to_string()))
                .collect(),
        }
    }
}

impl HotkeyMap {
    pub fn binding(&self, hotkey: Hotkey) -> Option<&str> {
        self.bindings.get(&hotkey).map(String::as_str)
    }

    /// Returns the hotkey bound to `key`, if any.
    pub fn lookup(&self, key: &str) -> Option<Hotkey> {
        self.bindings
            .iter()
            .find(|(_, bound)| bound.eq_ignore_ascii_case(key))
            .map(|(hotkey, _)| *hotkey)
    }

    /// Binds `key`, unbinding it from any other action first so one key never
    /// triggers two actions. An empty key clears the binding.
    pub fn bind(&mut self, hotkey: Hotkey, key: &str) {
        let key = key.trim();
        if key.is_empty() {
            self.bindings.remove(&hotkey);
            return;
        }
        self.bindings
            .retain(|other, bound| *other == hotkey || !bound.eq_ignore_ascii_case(key));
        self.bindings.insert(hotkey, key.to_string());
    }

    pub fn serialize(&self) -> String {
        Hotkey::ALL
            .into_iter()
            .map(|hotkey| format!("{}={}\n", hotkey.id(), self.binding(hotkey).unwrap_or("")))
            .collect()
    }

    pub fn parse(text: &str) -> Self {
        let mut map = Self::default();
        for line in text.lines() {
            if let Some((id, key)) = line.split_once('=') {
                if let Some(hotkey) = Hotkey::from_id(id.trim()) {
                    map.bind(hotkey, key);
                }
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_reject_bad_values() {
        let settings = GameSettings {
            frame_limit_percent: 150,
            turbo_percent: 0,
            resolution_scale: 4,
            texture_filter: TextureFilter::Sharp,
            cheats_enabled: false,
        };
        assert_eq!(GameSettings::parse(&settings.serialize()), settings);
        let parsed = GameSettings::parse(
            "resolution_scale=99\ntexture_filter=bogus\nfrobnicate=1\nframe_limit_percent=5000\ncheats_enabled=maybe\n",
        );
        assert_eq!(parsed.resolution_scale, 1);
        assert_eq!(parsed.texture_filter, TextureFilter::Nearest);
        assert_eq!(parsed.frame_limit_percent, 1000);
        assert!(parsed.cheats_enabled);
    }

    #[test]
    fn frame_budget_follows_limit_and_turbo() {
        let settings = GameSettings::default();
        assert_eq!(settings.frame_budget_nanos(false), Some(16_666_667));
        assert_eq!(settings.frame_budget_nanos(true), Some(5_555_555));
        let unlimited = GameSettings {
            frame_limit_percent: 0,
            ..settings
        };
        assert_eq!(unlimited.frame_budget_nanos(false), None);
    }

    #[test]
    fn hotkeys_are_unique_persisted_and_clearable() {
        let mut map = HotkeyMap::default();
        assert_eq!(map.lookup("f5"), Some(Hotkey::SaveState));
        map.bind(Hotkey::LoadState, "F5");
        assert_eq!(map.lookup("F5"), Some(Hotkey::LoadState));
        assert_eq!(map.binding(Hotkey::SaveState), None);
        map.bind(Hotkey::Turbo, "");
        assert_eq!(map.binding(Hotkey::Turbo), None);
        assert_eq!(HotkeyMap::parse(&map.serialize()), map);
        assert_eq!(
            HotkeyMap::parse("nonsense\nunknown=Q\n"),
            HotkeyMap::default()
        );
    }
}
