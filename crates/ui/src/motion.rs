//! Shared critically-damped spring curve presets for `nmd_ui` controls and micro-interactions.

use gpui::SpringConfig;

/// Crisp critically-damped spring curve shared by hover-revealed micro-action bars and headers.
pub const ACTION_FADE_SPRING: SpringConfig = SpringConfig::new(780.0, 56.0, 1.0);

/// Spring curve driving `Checkbox` fill and stroke draw-in transitions.
pub const CHECKBOX_SPRING: SpringConfig = SpringConfig::new(680.0, 42.0, 1.0);

/// Spring curve driving `Radio` inner dot pop transitions.
pub const RADIO_SPRING: SpringConfig = SpringConfig::new(660.0, 38.0, 1.0);

/// Spring curve driving `SegmentedControl` sliding selection pill transitions.
pub const SEGMENT_SPRING: SpringConfig = SpringConfig::new(760.0, 52.0, 1.0);

/// Spring curve driving `ToggleSwitch` track blend and thumb translation.
pub const TOGGLE_SPRING: SpringConfig = SpringConfig::new(500.0, 40.0, 1.0);
