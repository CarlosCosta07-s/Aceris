//! Cross-platform physical gamepad input for the desktop host.
//!
//! GilRs supplies OS-specific device enumeration and hotplug events. Aceris
//! owns the mapping from the standardized controller layout to 3DS controls.

use aceris_core::{
    GameIdentity,
    input::InputState,
    input_mapping::{GamepadAxisSettings, GamepadControl, GamepadMapping},
};
use gilrs::{Axis, Button, EventType, GamepadId, Gilrs};
use std::path::{Path, PathBuf};

use crate::window::KeyboardInput;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GamepadAxisProfileScope {
    Global,
    Device,
    Game,
}

fn default_axis_profile_scope_for_context(
    has_device: bool,
    has_game: bool,
) -> GamepadAxisProfileScope {
    if has_game {
        GamepadAxisProfileScope::Game
    } else if has_device {
        GamepadAxisProfileScope::Device
    } else {
        GamepadAxisProfileScope::Global
    }
}

fn next_axis_profile_scope_for_context(
    scope: GamepadAxisProfileScope,
    has_device: bool,
    has_game: bool,
) -> GamepadAxisProfileScope {
    match scope {
        GamepadAxisProfileScope::Global if has_device => GamepadAxisProfileScope::Device,
        GamepadAxisProfileScope::Global if has_game => GamepadAxisProfileScope::Game,
        GamepadAxisProfileScope::Global => GamepadAxisProfileScope::Global,
        GamepadAxisProfileScope::Device if has_game => GamepadAxisProfileScope::Game,
        GamepadAxisProfileScope::Device => GamepadAxisProfileScope::Global,
        GamepadAxisProfileScope::Game => GamepadAxisProfileScope::Global,
    }
}

pub(crate) struct GamepadManager {
    gilrs: Option<Gilrs>,
    active_gamepad: Option<GamepadId>,
    active_device_uuid: Option<[u8; 16]>,
    previous_library_navigation: u8,
    direction_repeat: DirectionRepeat,
    navigation_clock: std::time::Instant,
    settings_directory: PathBuf,
    game_identity: Option<GameIdentity>,
    mapping: GamepadMapping,
    axis_settings: GamepadAxisSettings,
    mapping_capture_active: bool,
}

pub(crate) const LIBRARY_NAV_UP: u8 = 1 << 0;
pub(crate) const LIBRARY_NAV_DOWN: u8 = 1 << 1;
pub(crate) const LIBRARY_NAV_LEFT: u8 = 1 << 2;
pub(crate) const LIBRARY_NAV_RIGHT: u8 = 1 << 3;
pub(crate) const LIBRARY_NAV_CONFIRM: u8 = 1 << 4;
pub(crate) const LIBRARY_NAV_CANCEL: u8 = 1 << 5;

impl GamepadManager {
    pub(crate) fn new(settings_directory: &Path, game_identity: Option<GameIdentity>) -> Self {
        let gilrs = match Gilrs::new() {
            Ok(gilrs) => Some(gilrs),
            Err(error) => {
                eprintln!("Aceris: gamepad backend unavailable: {error:?}");
                None
            }
        };
        Self {
            gilrs,
            active_gamepad: None,
            active_device_uuid: None,
            previous_library_navigation: 0,
            direction_repeat: DirectionRepeat::default(),
            navigation_clock: std::time::Instant::now(),
            settings_directory: settings_directory.to_path_buf(),
            game_identity,
            mapping: GamepadMapping::load_for_context(settings_directory, None, game_identity),
            axis_settings: GamepadAxisSettings::load_for_context(
                settings_directory,
                None,
                game_identity,
            ),
            mapping_capture_active: false,
        }
    }

    /// Returns newly pressed launcher buttons using the standard gamepad layout.
    ///
    /// The edge-triggered result prevents a held D-pad or confirm button from
    /// repeating navigation every frame.
    pub(crate) fn poll_library_navigation(&mut self) -> u8 {
        let _ = self.poll_mapping_capture();
        let (active, current) = {
            let Some(gilrs) = self.gilrs.as_mut() else {
                self.active_gamepad = None;
                self.previous_library_navigation = 0;
                return 0;
            };
            let active = self
                .active_gamepad
                .filter(|id| gilrs.gamepad(*id).is_connected())
                .or_else(|| {
                    gilrs
                        .gamepads()
                        .find(|(_, gamepad)| gamepad.is_connected())
                        .map(|(id, _)| id)
                });
            let current = active
                .map(|id| {
                    let gamepad = gilrs.gamepad(id);
                    let buttons = library_navigation_mask(|button| gamepad.is_pressed(button));
                    let stick = library_stick_navigation_mask(
                        gamepad.value(Axis::LeftStickX),
                        -gamepad.value(Axis::LeftStickY),
                    );
                    buttons | stick
                })
                .unwrap_or(0);
            (active, current)
        };

        if active != self.active_gamepad {
            self.previous_library_navigation = 0;
        }
        self.active_gamepad = active;
        let newly_pressed = self.direction_repeat.update(
            current,
            self.previous_library_navigation,
            self.navigation_clock.elapsed(),
        );
        self.previous_library_navigation = current;
        newly_pressed
    }

    /// Combines the keyboard and the active physical controller without one
    /// device releasing a button that is still held by the other.
    pub(crate) fn apply(
        &mut self,
        keyboard: &KeyboardInput,
        input: &mut InputState,
        deadzone_percent: u8,
    ) {
        let _ = self.poll_mapping_capture();
        let (gamepad_buttons, gamepad_axes) = self.read_active_gamepad(deadzone_percent);
        input.set_buttons(keyboard.button_mask() | gamepad_buttons);

        let keyboard_axes = keyboard.circle_pad();
        let x = if gamepad_axes.0 != 0 {
            gamepad_axes.0
        } else {
            keyboard_axes.0
        };
        let y = if gamepad_axes.1 != 0 {
            gamepad_axes.1
        } else {
            keyboard_axes.1
        };
        input.set_circle_pad(i32::from(x), i32::from(y));
    }

    pub(crate) fn mapping(&self) -> &GamepadMapping {
        &self.mapping
    }

    pub(crate) fn start_mapping_capture(&mut self) {
        self.mapping_capture_active = true;
    }

    pub(crate) fn cancel_mapping_capture(&mut self) {
        self.mapping_capture_active = false;
    }

    pub(crate) fn mapping_capture_active(&self) -> bool {
        self.mapping_capture_active
    }

    /// Drains GilRs events and returns the first supported button pressed while capture is armed.
    pub(crate) fn poll_mapping_capture(&mut self) -> Option<GamepadControl> {
        let capture_active = self.mapping_capture_active;
        let active_gamepad = self.active_gamepad;
        let gilrs = self.gilrs.as_mut()?;
        let mut captured = None;
        while let Some(event) = gilrs.next_event() {
            if !capture_active || active_gamepad.is_some_and(|active| event.id != active) {
                continue;
            }
            if let EventType::ButtonPressed(button, _) = event.event {
                if let Some(control) = gamepad_control_from_gilrs_button(button) {
                    captured = Some(control);
                    break;
                }
            }
        }
        if captured.is_some() {
            self.mapping_capture_active = false;
        }
        captured
    }

    pub(crate) fn set_mapping_for_editor(&mut self, mapping: GamepadMapping) {
        self.mapping = mapping;
    }

    pub(crate) fn load_global_mapping_for_editor(&self) -> GamepadMapping {
        GamepadMapping::load_global(&self.settings_directory)
    }

    pub(crate) fn load_game_mapping_for_editor(&self) -> GamepadMapping {
        self.game_identity
            .map(|identity| {
                GamepadMapping::load_for_game_or_global(&self.settings_directory, identity)
            })
            .unwrap_or_else(|| self.load_global_mapping_for_editor())
    }

    pub(crate) fn save_mapping_for_editor(
        &mut self,
        mapping: GamepadMapping,
        game_scope: bool,
    ) -> std::io::Result<()> {
        if game_scope {
            if let Some(identity) = self.game_identity {
                mapping.save_for_game(&self.settings_directory, identity)?;
            } else {
                mapping.save_global(&self.settings_directory)?;
            }
        } else {
            mapping.save_global(&self.settings_directory)?;
        }
        self.mapping = mapping;
        Ok(())
    }

    pub(crate) fn axis_settings(&self) -> &GamepadAxisSettings {
        &self.axis_settings
    }

    pub(crate) fn set_axis_settings_for_editor(&mut self, settings: GamepadAxisSettings) {
        self.axis_settings = settings;
    }

    pub(crate) fn default_axis_profile_scope(&self) -> GamepadAxisProfileScope {
        default_axis_profile_scope_for_context(
            self.active_device_uuid.is_some(),
            self.game_identity.is_some(),
        )
    }

    pub(crate) fn next_axis_profile_scope(
        &self,
        scope: GamepadAxisProfileScope,
    ) -> GamepadAxisProfileScope {
        next_axis_profile_scope_for_context(
            scope,
            self.active_device_uuid.is_some(),
            self.game_identity.is_some(),
        )
    }

    pub(crate) fn load_axis_settings_for_editor_scope(
        &self,
        scope: GamepadAxisProfileScope,
    ) -> GamepadAxisSettings {
        match scope {
            GamepadAxisProfileScope::Global => {
                GamepadAxisSettings::load_global(&self.settings_directory)
            }
            GamepadAxisProfileScope::Device => self
                .active_device_uuid
                .map(|uuid| {
                    GamepadAxisSettings::load_for_context(
                        &self.settings_directory,
                        Some(uuid),
                        None,
                    )
                })
                .unwrap_or_else(|| GamepadAxisSettings::load_global(&self.settings_directory)),
            GamepadAxisProfileScope::Game => self
                .game_identity
                .map(|identity| {
                    GamepadAxisSettings::load_for_context(
                        &self.settings_directory,
                        self.active_device_uuid,
                        Some(identity),
                    )
                })
                .unwrap_or_else(|| GamepadAxisSettings::load_global(&self.settings_directory)),
        }
    }

    pub(crate) fn save_axis_settings_for_editor_scope(
        &mut self,
        settings: GamepadAxisSettings,
        scope: GamepadAxisProfileScope,
    ) -> std::io::Result<()> {
        match scope {
            GamepadAxisProfileScope::Global => {
                settings.save_global(&self.settings_directory)?;
            }
            GamepadAxisProfileScope::Device => {
                let Some(uuid) = self.active_device_uuid else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotConnected,
                        "no active controller model is available",
                    ));
                };
                settings.save_for_device(&self.settings_directory, uuid)?;
            }
            GamepadAxisProfileScope::Game => {
                if let Some(identity) = self.game_identity {
                    settings.save_for_game(&self.settings_directory, identity)?;
                } else {
                    settings.save_global(&self.settings_directory)?;
                }
            }
        }
        self.axis_settings = settings;
        Ok(())
    }

    pub(crate) fn reload_effective_axis_settings(&mut self) {
        self.axis_settings = GamepadAxisSettings::load_for_context(
            &self.settings_directory,
            self.active_device_uuid,
            self.game_identity,
        );
    }

    pub(crate) fn reload_effective_mapping(&mut self) {
        self.mapping = GamepadMapping::load_for_context(
            &self.settings_directory,
            self.active_device_uuid,
            self.game_identity,
        );
    }

    fn read_active_gamepad(&mut self, deadzone_percent: u8) -> (u32, (i16, i16)) {
        let Some(gilrs) = self.gilrs.as_mut() else {
            self.active_gamepad = None;
            return (0, (0, 0));
        };

        let active = self
            .active_gamepad
            .filter(|id| gilrs.gamepad(*id).is_connected())
            .or_else(|| {
                gilrs
                    .gamepads()
                    .find(|(_, gamepad)| gamepad.is_connected())
                    .map(|(id, _)| id)
            });
        self.active_gamepad = active;

        let Some(id) = active else {
            self.active_device_uuid = None;
            self.mapping = GamepadMapping::load_for_context(
                &self.settings_directory,
                None,
                self.game_identity,
            );
            self.axis_settings = GamepadAxisSettings::load_for_context(
                &self.settings_directory,
                None,
                self.game_identity,
            );
            return (0, (0, 0));
        };
        let gamepad = gilrs.gamepad(id);
        let reported_uuid = gamepad.uuid();
        let device_uuid = (!reported_uuid.iter().all(|byte| *byte == 0)).then_some(reported_uuid);
        if device_uuid != self.active_device_uuid {
            self.active_device_uuid = device_uuid;
            self.mapping = GamepadMapping::load_for_context(
                &self.settings_directory,
                device_uuid,
                self.game_identity,
            );
            self.axis_settings = GamepadAxisSettings::load_for_context(
                &self.settings_directory,
                device_uuid,
                self.game_identity,
            );
        }
        let buttons = button_mask(&gamepad, &self.mapping);
        let axes = self.axis_settings.apply_to_circle_pad(
            gamepad.value(Axis::LeftStickX),
            -gamepad.value(Axis::LeftStickY),
            deadzone_percent,
        );
        (buttons, axes)
    }
}

fn newly_pressed_navigation(current: u8, previous: u8) -> u8 {
    current & !previous
}

const LIBRARY_NAV_DIRECTIONS: u8 =
    LIBRARY_NAV_UP | LIBRARY_NAV_DOWN | LIBRARY_NAV_LEFT | LIBRARY_NAV_RIGHT;
/// Delay before a held direction starts repeating, then the repeat interval.
const NAV_REPEAT_DELAY: std::time::Duration = std::time::Duration::from_millis(420);
const NAV_REPEAT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(110);

/// Auto-repeat for held directions so long lists scroll without mashing.
/// Confirm and cancel stay edge-triggered. `now` is any monotonic clock.
#[derive(Clone, Copy, Debug, Default)]
struct DirectionRepeat {
    next_repeat: Option<std::time::Duration>,
}

impl DirectionRepeat {
    fn update(&mut self, current: u8, previous: u8, now: std::time::Duration) -> u8 {
        let held = current & LIBRARY_NAV_DIRECTIONS;
        let mut result = newly_pressed_navigation(current, previous);
        if held == 0 {
            self.next_repeat = None;
        } else if held != previous & LIBRARY_NAV_DIRECTIONS || self.next_repeat.is_none() {
            self.next_repeat = Some(now + NAV_REPEAT_DELAY);
        } else if self.next_repeat.is_some_and(|due| now >= due) {
            result |= held;
            self.next_repeat = Some(now + NAV_REPEAT_INTERVAL);
        }
        result
    }
}

/// Maps the left stick to one launcher direction. The vertical input is positive up.
fn library_stick_navigation_mask(horizontal: f32, vertical: f32) -> u8 {
    const THRESHOLD: f32 = 0.60;

    let horizontal = if horizontal.is_finite() {
        horizontal.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let vertical = if vertical.is_finite() {
        vertical.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let horizontal_magnitude = horizontal.abs();
    let vertical_magnitude = vertical.abs();

    if horizontal_magnitude < THRESHOLD && vertical_magnitude < THRESHOLD {
        return 0;
    }

    if horizontal_magnitude > vertical_magnitude {
        if horizontal < 0.0 {
            LIBRARY_NAV_LEFT
        } else {
            LIBRARY_NAV_RIGHT
        }
    } else if vertical_magnitude >= THRESHOLD {
        if vertical > 0.0 {
            LIBRARY_NAV_UP
        } else {
            LIBRARY_NAV_DOWN
        }
    } else if horizontal < 0.0 {
        LIBRARY_NAV_LEFT
    } else {
        LIBRARY_NAV_RIGHT
    }
}

fn library_navigation_mask(mut is_pressed: impl FnMut(Button) -> bool) -> u8 {
    let controls = [
        (Button::DPadUp, LIBRARY_NAV_UP),
        (Button::DPadDown, LIBRARY_NAV_DOWN),
        (Button::DPadLeft, LIBRARY_NAV_LEFT),
        (Button::DPadRight, LIBRARY_NAV_RIGHT),
        (Button::South, LIBRARY_NAV_CONFIRM),
        (Button::Start, LIBRARY_NAV_CONFIRM),
        (Button::East, LIBRARY_NAV_CANCEL),
    ];
    controls
        .into_iter()
        .filter_map(|(button, mask)| is_pressed(button).then_some(mask))
        .fold(0, |pressed, mask| pressed | mask)
}

fn gilrs_button(control: GamepadControl) -> Button {
    match control {
        GamepadControl::South => Button::South,
        GamepadControl::East => Button::East,
        GamepadControl::North => Button::North,
        GamepadControl::West => Button::West,
        GamepadControl::DPadUp => Button::DPadUp,
        GamepadControl::DPadDown => Button::DPadDown,
        GamepadControl::DPadLeft => Button::DPadLeft,
        GamepadControl::DPadRight => Button::DPadRight,
        GamepadControl::LeftShoulder => Button::LeftTrigger,
        GamepadControl::RightShoulder => Button::RightTrigger,
        GamepadControl::LeftTrigger => Button::LeftTrigger2,
        GamepadControl::RightTrigger => Button::RightTrigger2,
        GamepadControl::Start => Button::Start,
        GamepadControl::Select => Button::Select,
    }
}

fn gamepad_control_from_gilrs_button(button: Button) -> Option<GamepadControl> {
    Some(match button {
        Button::South => GamepadControl::South,
        Button::East => GamepadControl::East,
        Button::North => GamepadControl::North,
        Button::West => GamepadControl::West,
        Button::DPadUp => GamepadControl::DPadUp,
        Button::DPadDown => GamepadControl::DPadDown,
        Button::DPadLeft => GamepadControl::DPadLeft,
        Button::DPadRight => GamepadControl::DPadRight,
        Button::LeftTrigger => GamepadControl::LeftShoulder,
        Button::RightTrigger => GamepadControl::RightShoulder,
        Button::LeftTrigger2 => GamepadControl::LeftTrigger,
        Button::RightTrigger2 => GamepadControl::RightTrigger,
        Button::Start => GamepadControl::Start,
        Button::Select => GamepadControl::Select,
        _ => return None,
    })
}

fn button_mask(gamepad: &gilrs::Gamepad<'_>, mapping: &GamepadMapping) -> u32 {
    mapping.mask_from_pressed(|control| gamepad.is_pressed(gilrs_button(control)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aceris_core::input::{gamepad_axes_to_circle_pad, pad};
    use aceris_core::input_mapping::PadButton;

    #[test]
    fn launcher_navigation_uses_standard_dpad_and_confirm_buttons() {
        let pressed = [Button::DPadUp, Button::DPadRight, Button::South];
        assert_eq!(
            library_navigation_mask(|button| pressed.contains(&button)),
            LIBRARY_NAV_UP | LIBRARY_NAV_RIGHT | LIBRARY_NAV_CONFIRM
        );
        assert_eq!(
            library_navigation_mask(|button| button == Button::Start),
            LIBRARY_NAV_CONFIRM
        );
    }

    #[test]
    fn launcher_navigation_accepts_the_left_stick_with_a_deadzone() {
        assert_eq!(library_stick_navigation_mask(0.59, 0.0), 0);
        assert_eq!(library_stick_navigation_mask(-0.60, 0.0), LIBRARY_NAV_LEFT);
        assert_eq!(library_stick_navigation_mask(0.65, 0.0), LIBRARY_NAV_RIGHT);
        assert_eq!(library_stick_navigation_mask(0.0, 0.61), LIBRARY_NAV_UP);
        assert_eq!(library_stick_navigation_mask(0.0, -0.61), LIBRARY_NAV_DOWN);

        // Diagonal input follows its dominant axis instead of moving two
        // focus groups at once.
        assert_eq!(library_stick_navigation_mask(0.8, 0.7), LIBRARY_NAV_RIGHT);
        assert_eq!(library_stick_navigation_mask(0.7, 0.8), LIBRARY_NAV_UP);
        assert_eq!(library_stick_navigation_mask(f32::NAN, 0.0), 0);
    }

    #[test]
    fn launcher_navigation_edges_do_not_repeat_while_button_is_held() {
        let current = LIBRARY_NAV_DOWN | LIBRARY_NAV_CONFIRM;
        let previous = LIBRARY_NAV_DOWN;
        assert_eq!(
            newly_pressed_navigation(current, previous),
            LIBRARY_NAV_CONFIRM
        );
        assert_eq!(newly_pressed_navigation(current, current), 0);
    }

    #[test]
    fn held_directions_repeat_after_a_delay_but_confirm_does_not() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        let mut repeat = DirectionRepeat::default();
        let held = LIBRARY_NAV_DOWN | LIBRARY_NAV_CONFIRM;
        assert_eq!(repeat.update(held, 0, ms(0)), held);
        assert_eq!(repeat.update(held, held, ms(200)), 0);
        assert_eq!(repeat.update(held, held, ms(430)), LIBRARY_NAV_DOWN);
        assert_eq!(repeat.update(held, held, ms(480)), 0);
        assert_eq!(repeat.update(held, held, ms(545)), LIBRARY_NAV_DOWN);
        // Releasing and pressing again restarts the delay.
        assert_eq!(repeat.update(0, held, ms(600)), 0);
        assert_eq!(repeat.update(LIBRARY_NAV_UP, 0, ms(610)), LIBRARY_NAV_UP);
        assert_eq!(repeat.update(LIBRARY_NAV_UP, LIBRARY_NAV_UP, ms(700)), 0);
        // Changing direction while held is a fresh press, not a repeat.
        assert_eq!(
            repeat.update(LIBRARY_NAV_LEFT, LIBRARY_NAV_UP, ms(720)),
            LIBRARY_NAV_LEFT
        );
    }

    #[test]
    fn analog_profile_scope_cycles_only_through_available_contexts() {
        use GamepadAxisProfileScope::{Device, Game, Global};

        assert_eq!(default_axis_profile_scope_for_context(false, false), Global);
        assert_eq!(
            next_axis_profile_scope_for_context(Global, false, false),
            Global
        );

        assert_eq!(default_axis_profile_scope_for_context(true, false), Device);
        assert_eq!(
            next_axis_profile_scope_for_context(Device, true, false),
            Global
        );
        assert_eq!(
            next_axis_profile_scope_for_context(Global, true, false),
            Device
        );

        assert_eq!(default_axis_profile_scope_for_context(false, true), Game);
        assert_eq!(
            next_axis_profile_scope_for_context(Game, false, true),
            Global
        );
        assert_eq!(
            next_axis_profile_scope_for_context(Global, false, true),
            Game
        );

        assert_eq!(default_axis_profile_scope_for_context(true, true), Game);
        assert_eq!(
            next_axis_profile_scope_for_context(Game, true, true),
            Global
        );
        assert_eq!(
            next_axis_profile_scope_for_context(Global, true, true),
            Device
        );
        assert_eq!(
            next_axis_profile_scope_for_context(Device, true, true),
            Game
        );
    }

    #[test]
    fn gilrs_controls_cover_the_standard_3ds_button_sources() {
        assert_eq!(gilrs_button(GamepadControl::South), Button::South);
        assert_eq!(gilrs_button(GamepadControl::East), Button::East);
        assert_eq!(
            gilrs_button(GamepadControl::LeftShoulder),
            Button::LeftTrigger
        );
        assert_eq!(
            gilrs_button(GamepadControl::RightShoulder),
            Button::RightTrigger
        );
        assert_eq!(
            gilrs_button(GamepadControl::LeftTrigger),
            Button::LeftTrigger2
        );
        assert_eq!(
            gilrs_button(GamepadControl::RightTrigger),
            Button::RightTrigger2
        );
        assert_eq!(
            GamepadMapping::default().target(GamepadControl::LeftTrigger),
            Some(PadButton::ZL)
        );
        assert_eq!(
            GamepadMapping::default().target(GamepadControl::RightTrigger),
            Some(PadButton::ZR)
        );
    }

    #[test]
    fn remapped_controls_produce_the_selected_hardware_bits() {
        let mut mapping = GamepadMapping::default();
        mapping.set_target(GamepadControl::South, Some(PadButton::X));
        mapping.set_target(GamepadControl::East, None);
        assert_eq!(
            mapping.mask_from_pressed(|control| matches!(
                control,
                GamepadControl::South | GamepadControl::East
            )),
            pad::X
        );
    }

    #[test]
    fn desktop_stick_uses_the_shared_radial_deadzone_mapping() {
        assert_eq!(gamepad_axes_to_circle_pad(0.0, 0.0, 16), (0, 0));
        assert_eq!(gamepad_axes_to_circle_pad(0.15, 0.0, 16), (0, 0));
        assert_eq!(
            gamepad_axes_to_circle_pad(1.0, 0.0, 16),
            (aceris_core::input::CIRCLE_PAD_LIMIT, 0)
        );
        assert_eq!(
            gamepad_axes_to_circle_pad(0.0, 1.0, 16),
            (0, aceris_core::input::CIRCLE_PAD_LIMIT)
        );
        assert_eq!(gamepad_axes_to_circle_pad(1.0, f32::NAN, 16).1, 0);
    }
}
