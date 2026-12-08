use std::os::raw::c_char;
use std::{mem, ptr};

use libghostty_vt_sys::{
    FocusEvent as VtFocusEvent, MouseAction as VtMouseAction, MouseButton as VtMouseButton,
    MouseEncoder as VtMouseEncoder, MouseEncoderOption as VtMouseEncoderOption,
    MouseEncoderSize as VtMouseEncoderSize, MouseEvent as VtMouseEvent,
    MouseFormat as VtMouseFormat, MousePosition as VtMousePosition,
    MouseTrackingMode as VtMouseTrackingMode, Result as VtResultCode, Terminal as VtTerminal,
    ghostty_focus_encode, ghostty_mouse_encoder_encode, ghostty_mouse_encoder_free,
    ghostty_mouse_encoder_new, ghostty_mouse_encoder_reset, ghostty_mouse_encoder_setopt,
    ghostty_mouse_encoder_setopt_from_terminal, ghostty_mouse_event_clear_button,
    ghostty_mouse_event_free, ghostty_mouse_event_new, ghostty_mouse_event_set_action,
    ghostty_mouse_event_set_button, ghostty_mouse_event_set_mods, ghostty_mouse_event_set_position,
};

use crate::ghostty::error::{VtError, VtResult};
use crate::ghostty::key_encoder::TerminalModifiers;
use crate::ghostty::types::TerminalModes;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

/// Normalized terminal mouse event with cell coordinates and grid dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEventInput {
    pub action: MouseAction,
    pub button: Option<MouseButton>,
    pub modifiers: TerminalModifiers,
    pub col: u16,
    pub row: u16,
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

/// Native `libghostty-vt` mouse encoder supporting X10, UTF-8, SGR, URXVT, and SGR-Pixels.
pub struct MouseEncoder {
    encoder: VtMouseEncoder,
    event: VtMouseEvent,
}

unsafe impl Send for MouseEncoder {}

impl Drop for MouseEncoder {
    fn drop(&mut self) {
        unsafe {
            ghostty_mouse_event_free(self.event);
            ghostty_mouse_encoder_free(self.encoder);
        }
    }
}

impl MouseEncoder {
    pub fn new() -> VtResult<Self> {
        let mut encoder = ptr::null_mut();

        VtError::from_code(unsafe { ghostty_mouse_encoder_new(ptr::null(), &mut encoder) })?;

        let mut event = ptr::null_mut();

        if let Err(err) =
            VtError::from_code(unsafe { ghostty_mouse_event_new(ptr::null(), &mut event) })
        {
            unsafe { ghostty_mouse_encoder_free(encoder) };

            return Err(err);
        }

        let track_last_cell = true;

        unsafe {
            ghostty_mouse_encoder_setopt(
                encoder,
                VtMouseEncoderOption::TRACK_LAST_CELL,
                (&track_last_cell as *const bool).cast(),
            );
        }

        Ok(Self { encoder, event })
    }

    pub fn reset(&mut self) {
        unsafe { ghostty_mouse_encoder_reset(self.encoder) };
    }

    pub(crate) fn encode_for_terminal(
        &mut self,
        terminal: VtTerminal,
        input: MouseEventInput,
    ) -> Option<Vec<u8>> {
        unsafe {
            ghostty_mouse_encoder_setopt_from_terminal(self.encoder, terminal);
        }

        self.encode_common(input)
    }

    pub fn encode_with_modes(
        &mut self,
        modes: TerminalModes,
        input: MouseEventInput,
    ) -> Option<Vec<u8>> {
        let tracking = if modes.contains(TerminalModes::MOUSE_MOTION) {
            VtMouseTrackingMode::ANY
        } else if modes.contains(TerminalModes::MOUSE_DRAG) {
            VtMouseTrackingMode::BUTTON
        } else if modes.contains(TerminalModes::MOUSE_REPORT_CLICK) {
            VtMouseTrackingMode::NORMAL
        } else {
            return None;
        };

        let format = if modes.contains(TerminalModes::SGR_PIXELS_MOUSE) {
            VtMouseFormat::SGR_PIXELS
        } else if modes.contains(TerminalModes::SGR_MOUSE) {
            VtMouseFormat::SGR
        } else if modes.contains(TerminalModes::URXVT_MOUSE) {
            VtMouseFormat::URXVT
        } else if modes.contains(TerminalModes::UTF8_MOUSE) {
            VtMouseFormat::UTF8
        } else {
            VtMouseFormat::X10
        };

        unsafe {
            ghostty_mouse_encoder_setopt(
                self.encoder,
                VtMouseEncoderOption::EVENT,
                (&tracking as *const VtMouseTrackingMode::Type).cast(),
            );

            ghostty_mouse_encoder_setopt(
                self.encoder,
                VtMouseEncoderOption::FORMAT,
                (&format as *const VtMouseFormat::Type).cast(),
            );
        }

        self.encode_common(input)
    }

    fn encode_common(&mut self, input: MouseEventInput) -> Option<Vec<u8>> {
        let cell_w = u32::from(input.cell_width.max(1));
        let cell_h = u32::from(input.cell_height.max(1));
        let cols = u32::from(input.cols.max(1));
        let rows = u32::from(input.rows.max(1));

        let size = VtMouseEncoderSize {
            size: mem::size_of::<VtMouseEncoderSize>(),
            screen_width: cols.saturating_mul(cell_w),
            screen_height: rows.saturating_mul(cell_h),
            cell_width: cell_w,
            cell_height: cell_h,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };

        let any_button_pressed = input.action == MouseAction::Motion && input.button.is_some();

        unsafe {
            ghostty_mouse_encoder_setopt(
                self.encoder,
                VtMouseEncoderOption::SIZE,
                (&size as *const VtMouseEncoderSize).cast(),
            );

            ghostty_mouse_encoder_setopt(
                self.encoder,
                VtMouseEncoderOption::ANY_BUTTON_PRESSED,
                (&any_button_pressed as *const bool).cast(),
            );

            ghostty_mouse_event_set_action(
                self.event,
                match input.action {
                    MouseAction::Press => VtMouseAction::PRESS,
                    MouseAction::Release => VtMouseAction::RELEASE,
                    MouseAction::Motion => VtMouseAction::MOTION,
                },
            );

            match input.button {
                Some(button) => ghostty_mouse_event_set_button(
                    self.event,
                    match button {
                        MouseButton::Left => VtMouseButton::LEFT,
                        MouseButton::Middle => VtMouseButton::MIDDLE,
                        MouseButton::Right => VtMouseButton::RIGHT,
                        MouseButton::WheelUp => VtMouseButton::FOUR,
                        MouseButton::WheelDown => VtMouseButton::FIVE,
                    },
                ),
                None => ghostty_mouse_event_clear_button(self.event),
            }

            ghostty_mouse_event_set_mods(self.event, input.modifiers.bits());

            ghostty_mouse_event_set_position(
                self.event,
                VtMousePosition {
                    x: (f32::from(input.col) + 0.5) * cell_w as f32,
                    y: (f32::from(input.row) + 0.5) * cell_h as f32,
                },
            );
        }

        let mut buf = [0u8; 64];
        let mut written = 0usize;

        let rc = unsafe {
            ghostty_mouse_encoder_encode(
                self.encoder,
                self.event,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len(),
                &mut written,
            )
        };

        (rc == VtResultCode::SUCCESS && written > 0).then(|| buf[..written].to_vec())
    }
}

/// Encodes DEC mode 1004 focus-in (`CSI I`) or focus-out (`CSI O`) reports.
pub fn encode_focus(focused: bool) -> Vec<u8> {
    let event = if focused {
        VtFocusEvent::GAINED
    } else {
        VtFocusEvent::LOST
    };

    let mut buf = [0u8; 16];
    let mut written = 0usize;

    let rc = unsafe {
        ghostty_focus_encode(
            event,
            buf.as_mut_ptr().cast::<c_char>(),
            buf.len(),
            &mut written,
        )
    };

    if rc == VtResultCode::SUCCESS {
        buf[..written].to_vec()
    } else if focused {
        b"\x1b[I".to_vec()
    } else {
        b"\x1b[O".to_vec()
    }
}
