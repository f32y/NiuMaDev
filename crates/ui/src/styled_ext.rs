use gpui::{Pixels, px};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UiSize {
    Xs,
    Sm,
    #[default]
    Md,
    Lg,
}

impl UiSize {
    pub const fn height(self) -> Pixels {
        match self {
            Self::Xs => px(24.0),
            Self::Sm => px(28.0),
            Self::Md => px(32.0),
            Self::Lg => px(36.0),
        }
    }

    pub const fn text_size(self) -> Pixels {
        match self {
            Self::Xs => px(11.0),
            Self::Sm => px(12.0),
            Self::Md => px(13.0),
            Self::Lg => px(14.0),
        }
    }

    pub const fn icon_size(self) -> Pixels {
        match self {
            Self::Xs => px(12.0),
            Self::Sm => px(14.0),
            Self::Md => px(15.0),
            Self::Lg => px(16.0),
        }
    }

    pub const fn padding_x(self) -> Pixels {
        match self {
            Self::Xs => px(10.0),
            Self::Sm => px(12.0),
            Self::Md => px(14.0),
            Self::Lg => px(18.0),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UiTone {
    #[default]
    Neutral,
    Accent,
    Ok,
    Warn,
    Danger,
}

pub trait Disableable: Sized {
    fn disabled(self, disabled: bool) -> Self;
}

pub trait Selectable: Sized {
    fn selected(self, selected: bool) -> Self;
}
