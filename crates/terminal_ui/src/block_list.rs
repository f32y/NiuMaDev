//! GPUI chrome presentation helpers for frozen command blocks; headless mirroring,
//! reconciliation, and row culling live in `nmd_terminal::block_list`.

use gpui::{Hsla, SharedString};
use nmd_terminal::BlockMeta;
pub use nmd_terminal::block_list::{
    BlockListMirror, ITEM_PAD_ROWS, ListOp, block_item_px, live_item_px, visible_rows,
};

use crate::config::TerminalTheme;

/// Chrome descriptor recorded for one visible block item (painted outside the list clip).
#[derive(Clone, Debug)]
pub struct BlockChrome {
    pub block_id: Option<u64>,
    pub item_ix: usize,
    pub top: f32,
    pub bottom: f32,
    pub accent: Hsla,
    pub header: Option<SharedString>,
}

pub fn frozen_item_accent(meta: &BlockMeta, theme: &TerminalTheme) -> Hsla {
    match meta.exit_code {
        None => theme.block_running,
        Some(0) => theme.block_success,
        Some(_) => theme.block_failure,
    }
}
