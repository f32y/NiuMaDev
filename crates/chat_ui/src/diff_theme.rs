//! Diff syntax/gutter color palette resolved independently from `nmd_ui::Theme`.

use gpui::{App, Global, Hsla};
use nmd_ui::{ActiveTheme, ThemeMode, hex_hsla, parse_css_color, rgba_hsla};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DiffPalette {
    #[default]
    FollowTheme,
    GithubClassic,
    HighContrast,
    ColorblindSafe,
}

/// Optional CSS diff color overrides supplied by a theme definition.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThemeDiffSpec<'a> {
    pub add_bg: Option<&'a str>,
    pub add_gutter: Option<&'a str>,
    pub add_fg: Option<&'a str>,
    pub del_bg: Option<&'a str>,
    pub del_gutter: Option<&'a str>,
    pub del_fg: Option<&'a str>,
}

/// Pre-resolved GPUI diff theme global used by diff cards and diff bodies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiffThemeColors {
    pub add_bg: Hsla,
    pub add_gutter: Hsla,
    pub add_fg: Hsla,
    pub del_bg: Hsla,
    pub del_gutter: Hsla,
    pub del_fg: Hsla,
}

impl Global for DiffThemeColors {}

impl DiffThemeColors {
    pub fn default_for_mode(appearance: ThemeMode) -> Self {
        Self::resolve(None, DiffPalette::GithubClassic, appearance)
    }

    pub fn resolve(
        theme_diff: Option<ThemeDiffSpec<'_>>,
        preference: DiffPalette,
        appearance: ThemeMode,
    ) -> Self {
        let is_dark = appearance == ThemeMode::Dark;

        let classic = if is_dark {
            DiffThemeColors {
                add_bg: rgba_hsla(34, 197, 94, 0.13),
                add_gutter: rgba_hsla(34, 197, 94, 0.22),
                add_fg: hex_hsla(0x4ade80),
                del_bg: rgba_hsla(239, 68, 68, 0.14),
                del_gutter: rgba_hsla(239, 68, 68, 0.24),
                del_fg: hex_hsla(0xf87171),
            }
        } else {
            DiffThemeColors {
                add_bg: rgba_hsla(22, 163, 74, 0.11),
                add_gutter: rgba_hsla(22, 163, 74, 0.18),
                add_fg: hex_hsla(0x15803d),
                del_bg: rgba_hsla(220, 38, 38, 0.10),
                del_gutter: rgba_hsla(220, 38, 38, 0.17),
                del_fg: hex_hsla(0xb91c1c),
            }
        };

        match preference {
            DiffPalette::GithubClassic => classic,
            DiffPalette::HighContrast => {
                if is_dark {
                    DiffThemeColors {
                        add_bg: rgba_hsla(34, 197, 94, 0.22),
                        add_gutter: rgba_hsla(34, 197, 94, 0.35),
                        add_fg: hex_hsla(0x86efac),
                        del_bg: rgba_hsla(239, 68, 68, 0.23),
                        del_gutter: rgba_hsla(239, 68, 68, 0.36),
                        del_fg: hex_hsla(0xfca5a5),
                    }
                } else {
                    DiffThemeColors {
                        add_bg: rgba_hsla(22, 163, 74, 0.19),
                        add_gutter: rgba_hsla(22, 163, 74, 0.30),
                        add_fg: hex_hsla(0x166534),
                        del_bg: rgba_hsla(220, 38, 38, 0.18),
                        del_gutter: rgba_hsla(220, 38, 38, 0.28),
                        del_fg: hex_hsla(0x991b1b),
                    }
                }
            }
            DiffPalette::ColorblindSafe => {
                if is_dark {
                    DiffThemeColors {
                        add_bg: rgba_hsla(59, 130, 246, 0.18),
                        add_gutter: rgba_hsla(59, 130, 246, 0.28),
                        add_fg: hex_hsla(0x60a5fa),
                        del_bg: rgba_hsla(249, 115, 22, 0.18),
                        del_gutter: rgba_hsla(249, 115, 22, 0.28),
                        del_fg: hex_hsla(0xfb923c),
                    }
                } else {
                    DiffThemeColors {
                        add_bg: rgba_hsla(37, 99, 235, 0.12),
                        add_gutter: rgba_hsla(37, 99, 235, 0.20),
                        add_fg: hex_hsla(0x1d4ed8),
                        del_bg: rgba_hsla(234, 88, 12, 0.12),
                        del_gutter: rgba_hsla(234, 88, 12, 0.20),
                        del_fg: hex_hsla(0xc2410c),
                    }
                }
            }
            DiffPalette::FollowTheme => {
                let Some(diff) = theme_diff else {
                    return classic;
                };

                DiffThemeColors {
                    add_bg: diff
                        .add_bg
                        .and_then(parse_css_color)
                        .unwrap_or(classic.add_bg),
                    add_gutter: diff
                        .add_gutter
                        .and_then(parse_css_color)
                        .unwrap_or(classic.add_gutter),
                    add_fg: diff
                        .add_fg
                        .and_then(parse_css_color)
                        .unwrap_or(classic.add_fg),
                    del_bg: diff
                        .del_bg
                        .and_then(parse_css_color)
                        .unwrap_or(classic.del_bg),
                    del_gutter: diff
                        .del_gutter
                        .and_then(parse_css_color)
                        .unwrap_or(classic.del_gutter),
                    del_fg: diff
                        .del_fg
                        .and_then(parse_css_color)
                        .unwrap_or(classic.del_fg),
                }
            }
        }
    }
}

pub trait ActiveDiffTheme {
    fn diff_theme(&self) -> DiffThemeColors;
}

impl ActiveDiffTheme for App {
    fn diff_theme(&self) -> DiffThemeColors {
        self.try_global::<DiffThemeColors>()
            .copied()
            .unwrap_or_else(|| DiffThemeColors::default_for_mode(self.theme().appearance))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_distinct_palettes_for_light_and_dark_modes() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let classic = DiffThemeColors::resolve(None, DiffPalette::GithubClassic, mode);
            let high_contrast = DiffThemeColors::resolve(None, DiffPalette::HighContrast, mode);
            let colorblind = DiffThemeColors::resolve(None, DiffPalette::ColorblindSafe, mode);
            assert_ne!(classic.add_fg, high_contrast.add_fg);
            assert_ne!(classic.add_fg, colorblind.add_fg);
            assert_ne!(classic.del_fg, colorblind.del_fg);

            let custom = DiffThemeColors::resolve(
                Some(ThemeDiffSpec {
                    add_fg: Some("#10b981"),
                    ..ThemeDiffSpec::default()
                }),
                DiffPalette::FollowTheme,
                mode,
            );
            assert_eq!(custom.add_fg, hex_hsla(0x10b981));
            assert_eq!(custom.del_fg, classic.del_fg);
        }
    }
}
