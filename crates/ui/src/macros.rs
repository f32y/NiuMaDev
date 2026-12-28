//! Internal builder-setter helper macros shared across `nmd_ui` widgets.

macro_rules! define_setters {
    (@val $($name:ident($ty:ty) => $field:ident;)*) => {
        $(pub fn $name(mut self, value: $ty) -> Self { self.$field = value; self })*
    };
    (@opt $($name:ident($ty:ty) => $field:ident;)*) => {
        $(pub fn $name(mut self, value: $ty) -> Self { self.$field = Some(value); self })*
    };
}
