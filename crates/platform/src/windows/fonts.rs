//! Windows targeted font-family probe via DirectWrite `IDWriteFontSet::GetMatchingFonts`
//! and `IDWriteFontCollection::FindFamilyName`.

use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWriteCreateFactory, IDWriteFactory3, IDWriteFontCollection1,
};
use windows::core::{BOOL, HSTRING};

pub(crate) fn probe_installed_font_families(candidates: &[&str]) -> Option<Vec<bool>> {
    // SAFETY: DirectWrite factory creation and read-only system font collection queries are
    // thread-safe and do not require COM apartment initialization.
    unsafe {
        let factory: IDWriteFactory3 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;

        let mut collection: Option<IDWriteFontCollection1> = None;

        factory
            .GetSystemFontCollection(false, &mut collection, false)
            .ok()?;

        let collection = collection?;
        let font_set = collection.GetFontSet().ok();

        let mut results = Vec::with_capacity(candidates.len());

        for &candidate in candidates {
            if candidate.starts_with('.') {
                results.push(true);

                continue;
            }

            let family_h = HSTRING::from(candidate);

            // Match GPUI's `DirectWriteTextSystem::make_font_from_font_collection`, which resolves
            // both typographic and WWS family names (e.g. `Segoe UI Variable Text`) via `GetMatchingFonts`.
            let matched_font_set = font_set.as_ref().is_some_and(|set| {
                set.GetMatchingFonts(
                    &family_h,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                )
                .is_ok_and(|matching| matching.GetFontCount() > 0)
            });

            if matched_font_set {
                results.push(true);

                continue;
            }

            // Fallback to `FindFamilyName` for icon or display families without a regular weight face.
            let mut index = 0u32;
            let mut exists = BOOL::from(false);

            let found = collection
                .FindFamilyName(&family_h, &mut index, &mut exists)
                .is_ok()
                && exists.as_bool();

            results.push(found);
        }

        Some(results)
    }
}
