use std::os::raw::c_char;
use std::ptr;

use bitflags::bitflags;
use libghostty_vt_sys::{
    Key as VtKey, KeyAction as VtKeyAction, KeyEncoder as VtKeyEncoder,
    KeyEncoderOption as VtKeyEncoderOption, KeyEvent as VtKeyEvent, MODS_ALT, MODS_ALT_SIDE,
    MODS_CAPS_LOCK, MODS_CTRL, MODS_CTRL_SIDE, MODS_NUM_LOCK, MODS_SHIFT, MODS_SHIFT_SIDE,
    MODS_SUPER, MODS_SUPER_SIDE, OptionAsAlt as VtOptionAsAlt, Result as VtResultCode,
    Terminal as VtTerminal, ghostty_key_encoder_encode, ghostty_key_encoder_free,
    ghostty_key_encoder_new, ghostty_key_encoder_setopt, ghostty_key_encoder_setopt_from_terminal,
    ghostty_key_event_free, ghostty_key_event_new, ghostty_key_event_set_action,
    ghostty_key_event_set_composing, ghostty_key_event_set_consumed_mods,
    ghostty_key_event_set_key, ghostty_key_event_set_mods,
    ghostty_key_event_set_unshifted_codepoint, ghostty_key_event_set_utf8,
};

use crate::ghostty::error::{VtError, VtResult};
use crate::ghostty::types::TerminalModes;

/// Physical key codes mirroring `libghostty-vt` W3C KeyboardEvent codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TerminalKey {
    Unidentified,
    Backquote,
    Backslash,
    BracketLeft,
    BracketRight,
    Comma,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Equal,
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    Minus,
    Period,
    Quote,
    Semicolon,
    Slash,
    AltLeft,
    AltRight,
    Backspace,
    CapsLock,
    ContextMenu,
    ControlLeft,
    ControlRight,
    Enter,
    MetaLeft,
    MetaRight,
    ShiftLeft,
    ShiftRight,
    Space,
    Tab,
    Delete,
    End,
    Help,
    Home,
    Insert,
    PageDown,
    PageUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadComma,
    NumpadDecimal,
    NumpadDivide,
    NumpadEnter,
    NumpadEqual,
    NumpadMultiply,
    NumpadSubtract,
    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    F25,
    PrintScreen,
    ScrollLock,
    Pause,
}

impl TerminalKey {
    /// Maps a GPUI/web key string name (e.g. `"enter"`, `"up"`, `"a"`, `"f5"`)
    /// to the corresponding physical `TerminalKey`.
    pub fn from_key_name(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "`" | "~" | "backquote" => Self::Backquote,
            "\\" | "|" | "backslash" => Self::Backslash,
            "[" | "{" | "bracketleft" => Self::BracketLeft,
            "]" | "}" | "bracketright" => Self::BracketRight,
            "," | "<" | "comma" => Self::Comma,
            "0" | ")" | "digit0" => Self::Digit0,
            "1" | "!" | "digit1" => Self::Digit1,
            "2" | "@" | "digit2" => Self::Digit2,
            "3" | "#" | "digit3" => Self::Digit3,
            "4" | "$" | "digit4" => Self::Digit4,
            "5" | "%" | "digit5" => Self::Digit5,
            "6" | "^" | "digit6" => Self::Digit6,
            "7" | "&" | "digit7" => Self::Digit7,
            "8" | "*" | "digit8" => Self::Digit8,
            "9" | "(" | "digit9" => Self::Digit9,
            "=" | "+" | "equal" => Self::Equal,
            "a" => Self::A,
            "b" => Self::B,
            "c" => Self::C,
            "d" => Self::D,
            "e" => Self::E,
            "f" => Self::F,
            "g" => Self::G,
            "h" => Self::H,
            "i" => Self::I,
            "j" => Self::J,
            "k" => Self::K,
            "l" => Self::L,
            "m" => Self::M,
            "n" => Self::N,
            "o" => Self::O,
            "p" => Self::P,
            "q" => Self::Q,
            "r" => Self::R,
            "s" => Self::S,
            "t" => Self::T,
            "u" => Self::U,
            "v" => Self::V,
            "w" => Self::W,
            "x" => Self::X,
            "y" => Self::Y,
            "z" => Self::Z,
            "-" | "_" | "minus" => Self::Minus,
            "." | ">" | "period" => Self::Period,
            "'" | "\"" | "quote" => Self::Quote,
            ";" | ":" | "semicolon" => Self::Semicolon,
            "/" | "?" | "slash" => Self::Slash,
            "backspace" => Self::Backspace,
            "enter" | "return" => Self::Enter,
            "space" | " " => Self::Space,
            "tab" => Self::Tab,
            "delete" => Self::Delete,
            "end" => Self::End,
            "help" => Self::Help,
            "home" => Self::Home,
            "insert" => Self::Insert,
            "pagedown" => Self::PageDown,
            "pageup" => Self::PageUp,
            "down" | "arrowdown" => Self::ArrowDown,
            "left" | "arrowleft" => Self::ArrowLeft,
            "right" | "arrowright" => Self::ArrowRight,
            "up" | "arrowup" => Self::ArrowUp,
            "escape" | "esc" => Self::Escape,
            "f1" => Self::F1,
            "f2" => Self::F2,
            "f3" => Self::F3,
            "f4" => Self::F4,
            "f5" => Self::F5,
            "f6" => Self::F6,
            "f7" => Self::F7,
            "f8" => Self::F8,
            "f9" => Self::F9,
            "f10" => Self::F10,
            "f11" => Self::F11,
            "f12" => Self::F12,
            "f13" => Self::F13,
            "f14" => Self::F14,
            "f15" => Self::F15,
            "f16" => Self::F16,
            "f17" => Self::F17,
            "f18" => Self::F18,
            "f19" => Self::F19,
            "f20" => Self::F20,
            "f21" => Self::F21,
            "f22" => Self::F22,
            "f23" => Self::F23,
            "f24" => Self::F24,
            "f25" => Self::F25,
            _ => Self::Unidentified,
        }
    }

    pub(crate) fn to_vt(self) -> VtKey::Type {
        match self {
            Self::Unidentified => VtKey::UNIDENTIFIED,
            Self::Backquote => VtKey::BACKQUOTE,
            Self::Backslash => VtKey::BACKSLASH,
            Self::BracketLeft => VtKey::BRACKET_LEFT,
            Self::BracketRight => VtKey::BRACKET_RIGHT,
            Self::Comma => VtKey::COMMA,
            Self::Digit0 => VtKey::DIGIT_0,
            Self::Digit1 => VtKey::DIGIT_1,
            Self::Digit2 => VtKey::DIGIT_2,
            Self::Digit3 => VtKey::DIGIT_3,
            Self::Digit4 => VtKey::DIGIT_4,
            Self::Digit5 => VtKey::DIGIT_5,
            Self::Digit6 => VtKey::DIGIT_6,
            Self::Digit7 => VtKey::DIGIT_7,
            Self::Digit8 => VtKey::DIGIT_8,
            Self::Digit9 => VtKey::DIGIT_9,
            Self::Equal => VtKey::EQUAL,
            Self::A => VtKey::A,
            Self::B => VtKey::B,
            Self::C => VtKey::C,
            Self::D => VtKey::D,
            Self::E => VtKey::E,
            Self::F => VtKey::F,
            Self::G => VtKey::G,
            Self::H => VtKey::H,
            Self::I => VtKey::I,
            Self::J => VtKey::J,
            Self::K => VtKey::K,
            Self::L => VtKey::L,
            Self::M => VtKey::M,
            Self::N => VtKey::N,
            Self::O => VtKey::O,
            Self::P => VtKey::P,
            Self::Q => VtKey::Q,
            Self::R => VtKey::R,
            Self::S => VtKey::S,
            Self::T => VtKey::T,
            Self::U => VtKey::U,
            Self::V => VtKey::V,
            Self::W => VtKey::W,
            Self::X => VtKey::X,
            Self::Y => VtKey::Y,
            Self::Z => VtKey::Z,
            Self::Minus => VtKey::MINUS,
            Self::Period => VtKey::PERIOD,
            Self::Quote => VtKey::QUOTE,
            Self::Semicolon => VtKey::SEMICOLON,
            Self::Slash => VtKey::SLASH,
            Self::AltLeft => VtKey::ALT_LEFT,
            Self::AltRight => VtKey::ALT_RIGHT,
            Self::Backspace => VtKey::BACKSPACE,
            Self::CapsLock => VtKey::CAPS_LOCK,
            Self::ContextMenu => VtKey::CONTEXT_MENU,
            Self::ControlLeft => VtKey::CONTROL_LEFT,
            Self::ControlRight => VtKey::CONTROL_RIGHT,
            Self::Enter => VtKey::ENTER,
            Self::MetaLeft => VtKey::META_LEFT,
            Self::MetaRight => VtKey::META_RIGHT,
            Self::ShiftLeft => VtKey::SHIFT_LEFT,
            Self::ShiftRight => VtKey::SHIFT_RIGHT,
            Self::Space => VtKey::SPACE,
            Self::Tab => VtKey::TAB,
            Self::Delete => VtKey::DELETE,
            Self::End => VtKey::END,
            Self::Help => VtKey::HELP,
            Self::Home => VtKey::HOME,
            Self::Insert => VtKey::INSERT,
            Self::PageDown => VtKey::PAGE_DOWN,
            Self::PageUp => VtKey::PAGE_UP,
            Self::ArrowDown => VtKey::ARROW_DOWN,
            Self::ArrowLeft => VtKey::ARROW_LEFT,
            Self::ArrowRight => VtKey::ARROW_RIGHT,
            Self::ArrowUp => VtKey::ARROW_UP,
            Self::NumLock => VtKey::NUM_LOCK,
            Self::Numpad0 => VtKey::NUMPAD_0,
            Self::Numpad1 => VtKey::NUMPAD_1,
            Self::Numpad2 => VtKey::NUMPAD_2,
            Self::Numpad3 => VtKey::NUMPAD_3,
            Self::Numpad4 => VtKey::NUMPAD_4,
            Self::Numpad5 => VtKey::NUMPAD_5,
            Self::Numpad6 => VtKey::NUMPAD_6,
            Self::Numpad7 => VtKey::NUMPAD_7,
            Self::Numpad8 => VtKey::NUMPAD_8,
            Self::Numpad9 => VtKey::NUMPAD_9,
            Self::NumpadAdd => VtKey::NUMPAD_ADD,
            Self::NumpadComma => VtKey::NUMPAD_COMMA,
            Self::NumpadDecimal => VtKey::NUMPAD_DECIMAL,
            Self::NumpadDivide => VtKey::NUMPAD_DIVIDE,
            Self::NumpadEnter => VtKey::NUMPAD_ENTER,
            Self::NumpadEqual => VtKey::NUMPAD_EQUAL,
            Self::NumpadMultiply => VtKey::NUMPAD_MULTIPLY,
            Self::NumpadSubtract => VtKey::NUMPAD_SUBTRACT,
            Self::Escape => VtKey::ESCAPE,
            Self::F1 => VtKey::F1,
            Self::F2 => VtKey::F2,
            Self::F3 => VtKey::F3,
            Self::F4 => VtKey::F4,
            Self::F5 => VtKey::F5,
            Self::F6 => VtKey::F6,
            Self::F7 => VtKey::F7,
            Self::F8 => VtKey::F8,
            Self::F9 => VtKey::F9,
            Self::F10 => VtKey::F10,
            Self::F11 => VtKey::F11,
            Self::F12 => VtKey::F12,
            Self::F13 => VtKey::F13,
            Self::F14 => VtKey::F14,
            Self::F15 => VtKey::F15,
            Self::F16 => VtKey::F16,
            Self::F17 => VtKey::F17,
            Self::F18 => VtKey::F18,
            Self::F19 => VtKey::F19,
            Self::F20 => VtKey::F20,
            Self::F21 => VtKey::F21,
            Self::F22 => VtKey::F22,
            Self::F23 => VtKey::F23,
            Self::F24 => VtKey::F24,
            Self::F25 => VtKey::F25,
            Self::PrintScreen => VtKey::PRINT_SCREEN,
            Self::ScrollLock => VtKey::SCROLL_LOCK,
            Self::Pause => VtKey::PAUSE,
        }
    }
}

bitflags! {
    /// Keyboard modifiers matching Ghostty `MODS_*` bit layout directly.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct TerminalModifiers: u16 {
        const SHIFT      = MODS_SHIFT;
        const CTRL       = MODS_CTRL;
        const ALT        = MODS_ALT;
        const SUPER      = MODS_SUPER;
        const CAPS_LOCK  = MODS_CAPS_LOCK;
        const NUM_LOCK   = MODS_NUM_LOCK;
        const SHIFT_SIDE = MODS_SHIFT_SIDE;
        const CTRL_SIDE  = MODS_CTRL_SIDE;
        const ALT_SIDE   = MODS_ALT_SIDE;
        const SUPER_SIDE = MODS_SUPER_SIDE;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyAction {
    Press,
    Release,
    Repeat,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OptionAsAlt {
    #[default]
    False,
    True,
    Left,
    Right,
}

impl OptionAsAlt {
    fn to_vt(self) -> VtOptionAsAlt::Type {
        match self {
            Self::False => VtOptionAsAlt::FALSE,
            Self::True => VtOptionAsAlt::TRUE,
            Self::Left => VtOptionAsAlt::LEFT,
            Self::Right => VtOptionAsAlt::RIGHT,
        }
    }
}

/// Normalized keyboard event handed to `KeyEncoder`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInput {
    pub key: TerminalKey,
    pub action: KeyAction,
    pub modifiers: TerminalModifiers,
    pub consumed_modifiers: TerminalModifiers,
    pub text: Option<String>,
    pub unshifted_codepoint: Option<char>,
    pub composing: bool,
}

/// Native `libghostty-vt` key encoder supporting legacy VT, DECCKM, DECKPAM,
/// modifyOtherKeys, macOS option-as-alt, and the full Kitty keyboard protocol.
pub struct KeyEncoder {
    encoder: VtKeyEncoder,
    event: VtKeyEvent,
}

unsafe impl Send for KeyEncoder {}

impl Drop for KeyEncoder {
    fn drop(&mut self) {
        unsafe {
            ghostty_key_event_free(self.event);
            ghostty_key_encoder_free(self.encoder);
        }
    }
}

impl KeyEncoder {
    pub fn new() -> VtResult<Self> {
        let mut encoder = ptr::null_mut();

        VtError::from_code(unsafe { ghostty_key_encoder_new(ptr::null(), &mut encoder) })?;

        let mut event = ptr::null_mut();

        if let Err(err) =
            VtError::from_code(unsafe { ghostty_key_event_new(ptr::null(), &mut event) })
        {
            unsafe { ghostty_key_encoder_free(encoder) };

            return Err(err);
        }

        Ok(Self { encoder, event })
    }

    /// Synchronizes all encoder options from the live `VtTerminal` and encodes `input`.
    pub(crate) fn encode_for_terminal(
        &mut self,
        terminal: VtTerminal,
        option_as_alt: OptionAsAlt,
        input: &KeyInput,
    ) -> Option<Vec<u8>> {
        let opt_alt = option_as_alt.to_vt();

        unsafe {
            ghostty_key_encoder_setopt_from_terminal(self.encoder, terminal);

            ghostty_key_encoder_setopt(
                self.encoder,
                VtKeyEncoderOption::MACOS_OPTION_AS_ALT,
                (&opt_alt as *const VtOptionAsAlt::Type).cast(),
            );
        }

        self.encode_event(input)
    }

    /// Encodes `input` using a lock-free `TerminalModes` snapshot (usable off the actor thread).
    pub fn encode_with_modes(
        &mut self,
        modes: TerminalModes,
        option_as_alt: OptionAsAlt,
        input: &KeyInput,
    ) -> Option<Vec<u8>> {
        let app_cursor = modes.contains(TerminalModes::APP_CURSOR);
        let app_keypad = modes.contains(TerminalModes::APP_KEYPAD);
        let alt_esc = modes.contains(TerminalModes::ALT_ESC_PREFIX);
        let modify_other_2 = modes.contains(TerminalModes::MODIFY_OTHER_KEYS_2);
        let kitty_flags = modes.kitty_keyboard_flags();
        let opt_alt = option_as_alt.to_vt();

        unsafe {
            ghostty_key_encoder_setopt(
                self.encoder,
                VtKeyEncoderOption::CURSOR_KEY_APPLICATION,
                (&app_cursor as *const bool).cast(),
            );

            ghostty_key_encoder_setopt(
                self.encoder,
                VtKeyEncoderOption::KEYPAD_KEY_APPLICATION,
                (&app_keypad as *const bool).cast(),
            );

            ghostty_key_encoder_setopt(
                self.encoder,
                VtKeyEncoderOption::ALT_ESC_PREFIX,
                (&alt_esc as *const bool).cast(),
            );

            ghostty_key_encoder_setopt(
                self.encoder,
                VtKeyEncoderOption::MODIFY_OTHER_KEYS_STATE_2,
                (&modify_other_2 as *const bool).cast(),
            );

            ghostty_key_encoder_setopt(
                self.encoder,
                VtKeyEncoderOption::KITTY_FLAGS,
                (&kitty_flags as *const u8).cast(),
            );

            ghostty_key_encoder_setopt(
                self.encoder,
                VtKeyEncoderOption::MACOS_OPTION_AS_ALT,
                (&opt_alt as *const VtOptionAsAlt::Type).cast(),
            );
        }

        self.encode_event(input)
    }

    fn encode_event(&mut self, input: &KeyInput) -> Option<Vec<u8>> {
        let vt_action = match input.action {
            KeyAction::Press => VtKeyAction::PRESS,
            KeyAction::Release => VtKeyAction::RELEASE,
            KeyAction::Repeat => VtKeyAction::REPEAT,
        };

        // Strip C0 control chars and macOS PUA function codes per libghostty-vt API.
        let clean_utf8 = input.text.as_deref().filter(|text| {
            !text.is_empty()
                && !text.chars().any(|ch| {
                    ch < '\x20' || ch == '\x7f' || ('\u{F700}'..='\u{F8FF}').contains(&ch)
                })
        });

        unsafe {
            ghostty_key_event_set_action(self.event, vt_action);
            ghostty_key_event_set_key(self.event, input.key.to_vt());
            ghostty_key_event_set_mods(self.event, input.modifiers.bits());
            ghostty_key_event_set_consumed_mods(self.event, input.consumed_modifiers.bits());
            ghostty_key_event_set_composing(self.event, input.composing);

            ghostty_key_event_set_unshifted_codepoint(
                self.event,
                input.unshifted_codepoint.map_or(0, u32::from),
            );

            match clean_utf8 {
                Some(text) => ghostty_key_event_set_utf8(
                    self.event,
                    text.as_ptr().cast::<c_char>(),
                    text.len(),
                ),
                None => ghostty_key_event_set_utf8(self.event, ptr::null(), 0),
            }
        }

        let mut stack = [0u8; 128];
        let mut written = 0usize;

        let rc = unsafe {
            ghostty_key_encoder_encode(
                self.encoder,
                self.event,
                stack.as_mut_ptr().cast::<c_char>(),
                stack.len(),
                &mut written,
            )
        };

        let result = match rc {
            VtResultCode::SUCCESS if written > 0 => Some(stack[..written].to_vec()),
            VtResultCode::OUT_OF_SPACE if written > 0 => {
                let mut dynamic = vec![0u8; written];
                let mut actual = 0usize;

                let rc2 = unsafe {
                    ghostty_key_encoder_encode(
                        self.encoder,
                        self.event,
                        dynamic.as_mut_ptr().cast::<c_char>(),
                        dynamic.len(),
                        &mut actual,
                    )
                };

                if rc2 == VtResultCode::SUCCESS && actual > 0 {
                    dynamic.truncate(actual);

                    Some(dynamic)
                } else {
                    None
                }
            }
            _ => None,
        };

        // Clear borrowed UTF-8 pointer before returning so event holds no dangling pointer.
        unsafe {
            ghostty_key_event_set_utf8(self.event, ptr::null(), 0);
        }

        result
    }
}
