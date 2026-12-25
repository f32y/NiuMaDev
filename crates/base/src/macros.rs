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

/// Generates a serde-friendly partial patch struct together with `Target::apply_patch(&mut self, patch)`.
///
/// Field specs:
/// - `pub field: opt T`: `Option<T>`, assigns directly when `Some`.
/// - `pub field: opt T => expr`: `Option<T>`, applies transform `expr` when `Some`.
/// - `pub field: nested NestedPatch`: `Option<NestedPatch>`, forwards to `self.field.apply_patch(v)`.
/// - `pub field: field T`: `FieldPatch<T>`, forwards to `patch.field.apply_to(&mut self.field)`.
/// - `pub field: field T => expr`: `FieldPatch<T>`, forwards to `patch.field.apply_map(&mut self.field, expr)`.
#[macro_export]
macro_rules! define_patch {
    (
        $(#[$meta:meta])*
        $vis:vis struct $patch:ident for $target:ty
        $(=> |$this:ident| $post:block)?
        {
            $($body:tt)*
        }
    ) => {
        $crate::define_patch!(@munch_struct
            meta: [$(#[$meta])*],
            vis: [$vis],
            patch: [$patch],
            fields: [],
            rest: [$($body)*]
        );

        impl $target {
            pub fn apply_patch(&mut self, patch: $patch) {
                $crate::define_patch!(@munch_apply self, patch, $($body)*);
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
        $crate::define_patch!(@munch_struct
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
        $crate::define_patch!(@munch_struct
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
        $crate::define_patch!(@munch_struct
            meta: [$($meta)*],
            vis: [$vis],
            patch: [$patch],
            fields: [
                $($acc)*
                $(#[$fmeta])*
                #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
                $fvis $name: FieldPatch<$ty>,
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
        $crate::define_patch!(@munch_apply $self, $patch, $($rest)*);
    };

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : opt $ty:ty => $map:expr,
        $($rest:tt)*
    ) => {
        if let Some(value) = $patch.$name {
            $self.$name = ($map)(value);
        }
        $crate::define_patch!(@munch_apply $self, $patch, $($rest)*);
    };

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : nested $ty:ty,
        $($rest:tt)*
    ) => {
        if let Some(value) = $patch.$name {
            $self.$name.apply_patch(value);
        }
        $crate::define_patch!(@munch_apply $self, $patch, $($rest)*);
    };

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : field $ty:ty,
        $($rest:tt)*
    ) => {
        $patch.$name.apply_to(&mut $self.$name);
        $crate::define_patch!(@munch_apply $self, $patch, $($rest)*);
    };

    (@munch_apply $self:ident, $patch:ident,
        $(#[$fmeta:meta])*
        $fvis:vis $name:ident : field $ty:ty => $map:expr,
        $($rest:tt)*
    ) => {
        $patch.$name.apply_map(&mut $self.$name, $map);
        $crate::define_patch!(@munch_apply $self, $patch, $($rest)*);
    };
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use crate::FieldPatch;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SampleStrict {
        Alpha,
        Beta,
    }

    impl_str_enum!(SampleStrict, parse_ascii_ci => Option {
        Alpha => "alpha" | "a",
        Beta => "beta",
    });

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SampleFallback {
        DefaultMode,
        Custom,
    }

    impl_str_enum!(SampleFallback, parse_opt => DefaultMode {
        DefaultMode => "default",
        Custom => "custom",
    });

    #[test]
    fn impl_str_enum_round_trips_aliases_and_fallbacks() {
        assert_eq!(SampleStrict::Alpha.as_str(), "alpha");
        assert_eq!(SampleStrict::parse(" ALPHA "), Some(SampleStrict::Alpha));
        assert_eq!(SampleStrict::parse("a"), Some(SampleStrict::Alpha));
        assert_eq!(SampleStrict::parse("gamma"), None);

        assert_eq!(SampleFallback::Custom.as_str(), "custom");
        assert_eq!(
            SampleFallback::parse(Some("custom")),
            SampleFallback::Custom
        );
        assert_eq!(SampleFallback::parse(None), SampleFallback::DefaultMode);
        assert_eq!(
            SampleFallback::parse(Some("unknown")),
            SampleFallback::DefaultMode
        );
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct ChildConfig {
        flag: bool,
    }

    define_patch! {
        #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ChildPatch for ChildConfig {
            flag: opt bool,
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct ParentConfig {
        count: u32,
        label: Option<String>,
        child: ChildConfig,
    }

    define_patch! {
        #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ParentPatch for ParentConfig {
            count: opt u32 => |v: u32| v.min(10),
            label: field String => |v: String| {
                let trimmed = v.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            },
            child: nested ChildPatch,
        }
    }

    #[test]
    fn define_patch_applies_transforms_field_patch_and_nested() {
        let mut cfg = ParentConfig::default();

        cfg.apply_patch(ParentPatch {
            count: Some(99),
            label: FieldPatch::Set("  hello  ".to_string()),
            child: Some(ChildPatch { flag: Some(true) }),
        });

        assert_eq!(cfg.count, 10);
        assert_eq!(cfg.label.as_deref(), Some("hello"));
        assert!(cfg.child.flag);

        cfg.apply_patch(ParentPatch {
            label: FieldPatch::Clear,
            ..ParentPatch::default()
        });
        assert_eq!(cfg.label, None);
        assert_eq!(cfg.count, 10);
    }
}
