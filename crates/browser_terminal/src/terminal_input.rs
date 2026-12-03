//! Encodes GPUI keyboard and mouse events as the bytes terminal-browser reads from its PTY.

use anyhow::{Context as _, Result};
use gpui::{
    Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, ScrollEvent,
};
use libghostty_vt::{
    Terminal,
    key::{self, Key, Mods},
    mouse,
};

use super::Grid;

/// GPUI names of the keys that are not a single letter or digit.
const NAMED_KEYS: &[(&str, Key)] = &[
    ("enter", Key::Enter),
    ("tab", Key::Tab),
    ("backspace", Key::Backspace),
    ("escape", Key::Escape),
    ("space", Key::Space),
    ("delete", Key::Delete),
    ("insert", Key::Insert),
    ("home", Key::Home),
    ("end", Key::End),
    ("pageup", Key::PageUp),
    ("pagedown", Key::PageDown),
    ("up", Key::ArrowUp),
    ("down", Key::ArrowDown),
    ("left", Key::ArrowLeft),
    ("right", Key::ArrowRight),
    ("-", Key::Minus),
    ("=", Key::Equal),
    ("[", Key::BracketLeft),
    ("]", Key::BracketRight),
    ("\\", Key::Backslash),
    (";", Key::Semicolon),
    ("'", Key::Quote),
    (",", Key::Comma),
    (".", Key::Period),
    ("/", Key::Slash),
    ("`", Key::Backquote),
    ("f1", Key::F1),
    ("f2", Key::F2),
    ("f3", Key::F3),
    ("f4", Key::F4),
    ("f5", Key::F5),
    ("f6", Key::F6),
    ("f7", Key::F7),
    ("f8", Key::F8),
    ("f9", Key::F9),
    ("f10", Key::F10),
    ("f11", Key::F11),
    ("f12", Key::F12),
];

/// Returns `None` when the key has no terminal encoding, so miZed keeps it.
pub(crate) fn encode_key(
    terminal: &Terminal<'static, 'static>,
    keystroke: &Keystroke,
    action: key::Action,
) -> Result<Option<Vec<u8>>> {
    let Some(key) = terminal_key(&keystroke.key) else {
        return Ok(None);
    };
    let mut encoder = key::Encoder::new().context("create key encoder")?;
    encoder.set_options_from_terminal(terminal);
    let mut event = key::Event::new().context("create key event")?;
    event
        .set_action(action)
        .set_key(key)
        .set_mods(terminal_mods(&keystroke.modifiers))
        .set_utf8(keystroke.key_char.clone());
    if let Some(character) = single_character(&keystroke.key) {
        event.set_unshifted_codepoint(character);
    }
    let mut encoded = Vec::new();
    encoder
        .encode_to_vec(&event, &mut encoded)
        .with_context(|| format!("encode key {}", keystroke.key))?;
    Ok(Some(encoded))
}

pub(crate) fn terminal_key(name: &str) -> Option<Key> {
    if let Some((_, key)) = NAMED_KEYS.iter().find(|(named, _)| *named == name) {
        return Some(*key);
    }
    let character = single_character(name)?;
    let code = match character {
        'a'..='z' => Key::A as u32 + (u32::from(character) - u32::from('a')),
        '0'..='9' => Key::Digit0 as u32 + (u32::from(character) - u32::from('0')),
        _ => return None,
    };
    Key::try_from(code).ok()
}

fn single_character(text: &str) -> Option<char> {
    let mut characters = text.chars();
    let character = characters.next()?;
    characters.next().is_none().then_some(character)
}

fn terminal_mods(modifiers: &Modifiers) -> Mods {
    let mut mods = Mods::empty();
    mods.set(Mods::SHIFT, modifiers.shift);
    mods.set(Mods::ALT, modifiers.alt);
    mods.set(Mods::CTRL, modifiers.control);
    mods.set(Mods::SUPER, modifiers.platform);
    mods
}

pub(crate) struct MouseInput {
    action: mouse::Action,
    button: Option<mouse::Button>,
    position: Point<Pixels>,
    modifiers: Modifiers,
    any_button_pressed: bool,
}

impl MouseInput {
    pub(crate) fn press(event: &MouseDownEvent) -> Self {
        Self {
            action: mouse::Action::Press,
            button: terminal_button(event.button),
            position: event.position,
            modifiers: event.modifiers,
            any_button_pressed: true,
        }
    }

    pub(crate) fn release(event: &MouseUpEvent) -> Self {
        Self {
            action: mouse::Action::Release,
            button: terminal_button(event.button),
            position: event.position,
            modifiers: event.modifiers,
            any_button_pressed: false,
        }
    }

    pub(crate) fn motion(event: &MouseMoveEvent) -> Self {
        Self {
            action: mouse::Action::Motion,
            button: event.pressed_button.and_then(terminal_button),
            position: event.position,
            modifiers: event.modifiers,
            any_button_pressed: event.pressed_button.is_some(),
        }
    }
}

/// Turns whole scroll lines into wheel presses and returns the fraction left for the next event.
pub(crate) fn scroll_events(lines: f32, event: &ScrollEvent) -> (Vec<MouseInput>, f32) {
    let whole_lines = lines.trunc();
    let wheel = if whole_lines > 0. {
        mouse::Button::Four
    } else {
        mouse::Button::Five
    };
    let presses = (0..whole_lines.abs() as usize)
        .map(|_| MouseInput {
            action: mouse::Action::Press,
            button: Some(wheel),
            position: event.position,
            modifiers: event.modifiers,
            any_button_pressed: false,
        })
        .collect();
    (presses, lines - whole_lines)
}

pub(crate) fn encode_mouse(
    terminal: &Terminal<'static, 'static>,
    grid: Grid,
    origin: Point<Pixels>,
    input: MouseInput,
) -> Result<Vec<u8>> {
    let (cell_width, cell_height) = grid.cell_pixels();
    let mut encoder = mouse::Encoder::new().context("create mouse encoder")?;
    encoder
        .set_options_from_terminal(terminal)
        .set_size(mouse::EncoderSize {
            screen_width: cell_width * u32::from(grid.columns),
            screen_height: cell_height * u32::from(grid.rows),
            cell_width,
            cell_height,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        })
        .set_any_button_pressed(input.any_button_pressed);
    let local = input.position - origin;
    let mut event = mouse::Event::new().context("create mouse event")?;
    event
        .set_action(input.action)
        .set_button(input.button)
        .set_mods(terminal_mods(&input.modifiers))
        .set_position(mouse::Position {
            x: f32::from(local.x) * grid.scale_factor,
            y: f32::from(local.y) * grid.scale_factor,
        });
    let mut encoded = Vec::new();
    encoder
        .encode_to_vec(&event, &mut encoded)
        .context("encode mouse input")?;
    Ok(encoded)
}

fn terminal_button(button: MouseButton) -> Option<mouse::Button> {
    match button {
        MouseButton::Left => Some(mouse::Button::Left),
        MouseButton::Right => Some(mouse::Button::Right),
        MouseButton::Middle => Some(mouse::Button::Middle),
        MouseButton::Navigate(_) => None,
    }
}
