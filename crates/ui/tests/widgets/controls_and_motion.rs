use std::cell::Cell;

use gpui::{Context, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, px};
use nmd_ui::{FileIcon, FileIconId, clear_file_icon_cache, h_stack};

use super::common::init_dark_window;

#[gpui::test]
fn file_icon_rasterizes_and_settles_with_zero_extra_redraws(cx: &mut TestAppContext) {
    struct FileIconShowcase {
        render_count: Cell<usize>,
        icons: Vec<FileIconId>,
    }

    impl Render for FileIconShowcase {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);
            let mut row = h_stack(6.0).p(px(8.0));
            for &icon in &self.icons {
                row = row.child(FileIcon::new(icon).size(px(14.0)));
            }
            row
        }
    }

    cx.update(clear_file_icon_cache);

    let icons = vec![
        FileIconId::from_file_path("src/main.rs"),
        FileIconId::from_file_path("crates/ui/src/file_icon.rs"),
        FileIconId::from_file_path("Cargo.toml"),
        FileIconId::from_folder_path("crates/chat_ui/src", false),
        FileIconId::from_file_path("unknown.no_such_ext"),
    ];

    let (first_window, first_cx) =
        init_dark_window(cx, 320.0, 120.0, |_window, _cx| FileIconShowcase {
            render_count: Cell::new(0),
            icons: icons.clone(),
        });

    let settled = first_window
        .read_with(&first_cx, |v, _| v.render_count.get())
        .expect("read render count");
    assert_eq!(
        settled, 2,
        "4 distinct uncached FileIcons in one frame must coalesce into 1 initial render + 1 batched redraw"
    );
    first_cx.run_until_parked();

    assert_eq!(
        first_window
            .read_with(&first_cx, |v, _| v.render_count.get())
            .expect("read settled render count"),
        settled,
        "FileIcon must settle with zero idle redraws once rasterized"
    );

    // A second view rendering the same already-cached icons must hit the cache synchronously
    // with a single render pass and zero follow-up invalidations.
    let (second_window, mut second_cx) =
        init_dark_window(cx, 320.0, 120.0, |_window, _cx| FileIconShowcase {
            render_count: Cell::new(0),
            icons,
        });

    assert_eq!(
        second_window
            .read_with(&second_cx, |v, _| v.render_count.get())
            .expect("read cached render count"),
        1,
        "cached FileIcon sprites must render synchronously in one pass without extra redraws"
    );

    second_cx.update(|_window, cx| clear_file_icon_cache(cx));
}
