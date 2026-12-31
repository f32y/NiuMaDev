//! Declarative macros for string-backed protocol enums and serde-friendly partial patch structs.

/// Implements `as_str(self) -> &'static str` and optional `parse(...)` methods for a unit enum.
///
/// Forms:
/// - `impl_str_enum!(Ty { Variant => "name", ... });`: generates `pub const fn as_str` only.
/// - `impl_str_enum!(Ty, parse => Option { Variant => "name" | "alias", ... });`: exact match returning `Option<Self>`.
/// - `impl_str_enum!(Ty, parse_ascii_ci => Option { ... });`: trimmed ASCII case-insensitive match returning `Option<Self>`.
/// - `impl_str_enum!(Ty, parse => FallbackVariant { ... });`: exact match on `&str` with fallback.
/// - `impl_str_enum!(Ty, parse_opt => FallbackVariant { ... });`: exact match on `Option<&str>` with fallback.
#[macro_export]
macro_rules! impl_str_enum {
    ($ty:ty { $($variant:ident => $text:literal),+ $(,)? }) => {
        impl $ty {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }
        }
    };

    ($ty:ty, parse => Option { $($variant:ident => $text:literal $(| $alias:literal)*),+ $(,)? }) => {
        impl $ty {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            pub fn parse(raw: &str) -> Option<Self> {
                match raw {
                    $($text $(| $alias)* => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };

    ($ty:ty, parse_ascii_ci => Option { $($variant:ident => $text:literal $(| $alias:literal)*),+ $(,)? }) => {
        impl $ty {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            pub fn parse(raw: &str) -> Option<Self> {
                match raw.trim().to_ascii_lowercase().as_str() {
                    $($text $(| $alias)* => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };

    ($ty:ty, parse => $fallback:ident { $($variant:ident => $text:literal $(| $alias:literal)*),+ $(,)? }) => {
        impl $ty {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            pub fn parse(raw: &str) -> Self {
                match raw {
                    $($text $(| $alias)* => Self::$variant,)+
                    _ => Self::$fallback,
                }
            }
        }
    };

    ($ty:ty, parse_opt => $fallback:ident { $($variant:ident => $text:literal $(| $alias:literal)*),+ $(,)? }) => {
        impl $ty {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            pub fn parse(raw: Option<&str>) -> Self {
                match raw {
                    $(Some($text $(| $alias)*) => Self::$variant,)+
                    _ => Self::$fallback,
                }
            }
        }
    };
}

/// Generates a serde-friendly partial patch struct together with `Target::apply_update(&mut self, patch)`.
///
/// Field specs:
/// - `pub field: opt T`: `Option<T>`, assigns directly when `Some`.
/// - `pub field: opt T => expr`: `Option<T>`, applies transform `expr` when `Some`.
/// - `pub field: nested NestedPatch`: `Option<NestedPatch>`, forwards to `self.field.apply_update(v)`.
/// - `pub field: field T`: `FieldUpdate<T>`, forwards to `patch.field.apply_to(&mut self.field)`.
/// - `pub field: field T => expr`: `FieldUpdate<T>`, forwards to `patch.field.apply_map(&mut self.field, expr)`.
#[macro_export]
macro_rules! define_update {
    (
        $(#[$meta:meta])*
        $vis:vis struct $patch:ident for $target:ty
        $(=> |$this:ident| $post:block)?
        {
            $($body:tt)*
        }
    ) => {
        $crate::define_update!(@munch_struct
            meta: [$(#[$meta])*],
            vis: [$vis],
            patch: [$patch],
            fields: [],
            rest: [$($body)*]
        );

        impl $target {
            pub fn apply_update(&mut self, patch: $patch) {
                $crate::define_update!(@munch_apply self, patch, $($body)*);
                $(
                    let $this = self;
                    $post
                )?
            }
        }
    };

    (@munch_struct
        meta: [$(#[$meta:meta])*],
        vis: [$vis:vis],
        patch: [$patch:ident],
        fields: [$($acc:tt)*],
        rest: []
    ) => {
        $(#[$meta])*
        $vis struct $patch {
            $($acc)*
        }
    };

    (@munch_struct
        meta: [$($meta:tt)*],
        vis: [$vis:vis],
        patch: [$patch:ident],
        fields: [$($acc:tt)*],
        rest: [
            $(#[$fmeta:meta])*
            $fvis:vis $name:ident : opt $ty:ty $(=> $map:expr)?,
            $($rest:tt)*
        ]
    ) => {
        $crate::define_update!(@munch_struct
            meta: [$($meta)*],
            vis: [$vis],
            patch: [$patch],
            fields: [
                $($acc)*
                $(#[$fmeta])*
                #[serde(default, skip_serializing_if = "Option::is_none")]
                $fvis $name: Option<$ty>,
            ],
            rest: [$($rest)*]
        );
    };

    (@munch_struct
        meta: [$($meta:tt)*],
        vis: [$vis:vis],
        patch: [$patch:ident],
        fields: [$($acc:tt)*],
        rest: [
            $(#[$fmeta:meta])*
            $fvis:vis $name:ident : nested $ty:ty,
            $($rest:tt)*
        ]
    ) => {
        $crate::define_update!(@munch_struct
            meta: [$($meta)*],
            vis: [$vis],
            patch: [$patch],
            fields: [
                $($acc)*
                $(#[$fmeta])*
                #[serde(default, skip_serializing_if = "Option::is_none")]
                $fvis $name: Option<$ty>,
            ],
            rest: [$($rest)*]
        );
    };

    (@munch_struct
        meta: [$($meta:tt)*],
        vis: [$vis:vis],
        patch: [$patch:ident],
        fields: [$($acc:tt)*],
        rest: [
            $(#[$fmeta:meta])*
            $fvis:vis $name:ident : field $ty:ty $(=> $map:expr)?,
            $($rest:tt)*
        ]
    ) => {
        $crate::define_update!(@munch_struct
            meta: [$($meta)*],
            vis: [$vis],
            patch: [$patch],
            fields: [
                $($acc)*
                $(#[$fmeta])*
                #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
                $fvis $name: FieldUpdate<$ty>,
            ],
            rest: [$($rest)*]
        );
    };

    (@munch_apply $self:ident, $patch:ident,) => {};

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : opt $ty:ty,
        $($rest:tt)*
    ) => {
        if let Some(value) = $patch.$name {
            $self.$name = value;
        }
        $crate::define_update!(@munch_apply $self, $patch, $($rest)*);
    };

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : opt $ty:ty => $map:expr,
        $($rest:tt)*
    ) => {
        if let Some(value) = $patch.$name {
            $self.$name = ($map)(value);
        }
        $crate::define_update!(@munch_apply $self, $patch, $($rest)*);
    };

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : nested $ty:ty,
        $($rest:tt)*
    ) => {
        if let Some(value) = $patch.$name {
            $self.$name.apply_update(value);
        }
        $crate::define_update!(@munch_apply $self, $patch, $($rest)*);
    };

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : field $ty:ty,
        $($rest:tt)*
    ) => {
        $patch.$name.apply_to(&mut $self.$name);
        $crate::define_update!(@munch_apply $self, $patch, $($rest)*);
    };

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : field $ty:ty => $map:expr,
        $($rest:tt)*
    ) => {
        $patch.$name.apply_map(&mut $self.$name, $map);
        $crate::define_update!(@munch_apply $self, $patch, $($rest)*);
    };
}
