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

macro_rules! define_terminal_keys {
    (
        $( $variant:ident => $vt:ident $( [ $( $alias:literal ),+ ] )? ),+ $(,)?
    ) => {
        /// Physical key codes mirroring `libghostty-vt` W3C KeyboardEvent codes.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum TerminalKey {
            $( $variant, )+
        }

        impl TerminalKey {
            /// Maps a GPUI/web key string name (e.g. `"enter"`, `"up"`, `"a"`, `"f5"`)
            /// to the corresponding physical `TerminalKey`.
            pub fn from_key_name(name: &str) -> Self {
                match name.to_ascii_lowercase().as_str() {
                    $( $( $( $alias )|+ => Self::$variant, )? )+
                    _ => Self::Unidentified,
                }
            }

            pub(crate) fn to_vt(self) -> VtKey::Type {
                match self {
                    $( Self::$variant => VtKey::$vt, )+
                }
            }
        }
    };
}

define_terminal_keys! {
    Unidentified => UNIDENTIFIED,
    Backquote => BACKQUOTE ["`", "~", "backquote"],
    Backslash => BACKSLASH ["\\", "|", "backslash"],
    BracketLeft => BRACKET_LEFT ["[", "{", "bracketleft"],
    BracketRight => BRACKET_RIGHT ["]", "}", "bracketright"],
    Comma => COMMA [",", "<", "comma"],
    Digit0 => DIGIT_0 ["0", ")", "digit0"],
    Digit1 => DIGIT_1 ["1", "!", "digit1"],
    Digit2 => DIGIT_2 ["2", "@", "digit2"],
    Digit3 => DIGIT_3 ["3", "#", "digit3"],
    Digit4 => DIGIT_4 ["4", "$", "digit4"],
    Digit5 => DIGIT_5 ["5", "%", "digit5"],
    Digit6 => DIGIT_6 ["6", "^", "digit6"],
    Digit7 => DIGIT_7 ["7", "&", "digit7"],
    Digit8 => DIGIT_8 ["8", "*", "digit8"],
    Digit9 => DIGIT_9 ["9", "(", "digit9"],
    Equal => EQUAL ["=", "+", "equal"],
    A => A ["a"], B => B ["b"], C => C ["c"], D => D ["d"], E => E ["e"], F => F ["f"],
    G => G ["g"], H => H ["h"], I => I ["i"], J => J ["j"], K => K ["k"], L => L ["l"],
    M => M ["m"], N => N ["n"], O => O ["o"], P => P ["p"], Q => Q ["q"], R => R ["r"],
    S => S ["s"], T => T ["t"], U => U ["u"], V => V ["v"], W => W ["w"], X => X ["x"],
    Y => Y ["y"], Z => Z ["z"],
    Minus => MINUS ["-", "_", "minus"],
    Period => PERIOD [".", ">", "period"],
    Quote => QUOTE ["'", "\"", "quote"],
    Semicolon => SEMICOLON [";", ":", "semicolon"],
    Slash => SLASH ["/", "?", "slash"],
    AltLeft => ALT_LEFT,
    AltRight => ALT_RIGHT,
    Backspace => BACKSPACE ["backspace"],
    CapsLock => CAPS_LOCK,
    ContextMenu => CONTEXT_MENU,
    ControlLeft => CONTROL_LEFT,
    ControlRight => CONTROL_RIGHT,
    Enter => ENTER ["enter", "return"],
    MetaLeft => META_LEFT,
    MetaRight => META_RIGHT,
    ShiftLeft => SHIFT_LEFT,
    ShiftRight => SHIFT_RIGHT,
    Space => SPACE ["space", " "],
    Tab => TAB ["tab"],
    Delete => DELETE ["delete"],
    End => END ["end"],
    Help => HELP ["help"],
    Home => HOME ["home"],
    Insert => INSERT ["insert"],
    PageDown => PAGE_DOWN ["pagedown"],
    PageUp => PAGE_UP ["pageup"],
    ArrowDown => ARROW_DOWN ["down", "arrowdown"],
    ArrowLeft => ARROW_LEFT ["left", "arrowleft"],
    ArrowRight => ARROW_RIGHT ["right", "arrowright"],
    ArrowUp => ARROW_UP ["up", "arrowup"],
    NumLock => NUM_LOCK,
    Numpad0 => NUMPAD_0, Numpad1 => NUMPAD_1, Numpad2 => NUMPAD_2, Numpad3 => NUMPAD_3,
    Numpad4 => NUMPAD_4, Numpad5 => NUMPAD_5, Numpad6 => NUMPAD_6, Numpad7 => NUMPAD_7,
    Numpad8 => NUMPAD_8, Numpad9 => NUMPAD_9,
    NumpadAdd => NUMPAD_ADD,
    NumpadComma => NUMPAD_COMMA,
    NumpadDecimal => NUMPAD_DECIMAL,
    NumpadDivide => NUMPAD_DIVIDE,
    NumpadEnter => NUMPAD_ENTER,
    NumpadEqual => NUMPAD_EQUAL,
    NumpadMultiply => NUMPAD_MULTIPLY,
    NumpadSubtract => NUMPAD_SUBTRACT,
    Escape => ESCAPE ["escape", "esc"],
    F1 => F1 ["f1"], F2 => F2 ["f2"], F3 => F3 ["f3"], F4 => F4 ["f4"], F5 => F5 ["f5"],
    F6 => F6 ["f6"], F7 => F7 ["f7"], F8 => F8 ["f8"], F9 => F9 ["f9"], F10 => F10 ["f10"],
    F11 => F11 ["f11"], F12 => F12 ["f12"], F13 => F13 ["f13"], F14 => F14 ["f14"],
    F15 => F15 ["f15"], F16 => F16 ["f16"], F17 => F17 ["f17"], F18 => F18 ["f18"],
    F19 => F19 ["f19"], F20 => F20 ["f20"], F21 => F21 ["f21"], F22 => F22 ["f22"],
    F23 => F23 ["f23"], F24 => F24 ["f24"], F25 => F25 ["f25"],
    PrintScreen => PRINT_SCREEN,
    ScrollLock => SCROLL_LOCK,
    Pause => PAUSE,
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
