use std::array;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AppContext, Context, Modifiers, Pixels, Point, Task};
use nmd_terminal::{
    BlockReader, BlockSnapshot, LinkCandidate, LinkTarget, PublishedFrame, RowLinkInput,
    RowSegment, SnapshotRow, parse_link_candidate, resolve_existing_file, resolve_link,
};
use rustc_hash::FxHashMap;

use crate::pane::{TerminalPane, TerminalPaneEvent};
use crate::viewport::{HitTestResult, HoveredLink};

const LINK_PATH_CACHE_TTL: Duration = Duration::from_secs(5);
const LINK_PATH_CACHE_CAPACITY: usize = 256;

type PathCacheKey = (String, Option<PathBuf>);

#[derive(Clone, Copy)]
enum LinkAction {
    Hover,
    Open,
}

#[derive(Default)]
pub(super) struct LinkProbeState {
    path_cache: FxHashMap<PathCacheKey, (Instant, Option<PathBuf>)>,
    seq: u64,
    task: Option<Task<()>>,
}

impl LinkProbeState {
    pub(super) fn reset_on_clear(&mut self) {
        self.bump_seq();
        self.path_cache.clear();
    }

    fn bump_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.task = None;
        self.seq
    }

    fn lookup_cached(&mut self, key: &PathCacheKey) -> Option<Option<PathBuf>> {
        let (stored_at, resolved) = self.path_cache.get(key)?;

        if stored_at.elapsed() <= LINK_PATH_CACHE_TTL {
            return Some(resolved.clone());
        }

        self.path_cache.remove(key);
        None
    }

    fn insert_cached(&mut self, key: PathCacheKey, resolved: Option<PathBuf>) {
        if self.path_cache.len() >= LINK_PATH_CACHE_CAPACITY {
            let now = Instant::now();
            self.path_cache
                .retain(|_, (t, _)| now.saturating_duration_since(*t) <= LINK_PATH_CACHE_TTL);

            if self.path_cache.len() >= LINK_PATH_CACHE_CAPACITY {
                self.path_cache.clear();
            }
        }

        self.path_cache.insert(key, (Instant::now(), resolved));
    }
}

impl TerminalPane {
    fn clear_hover_link(&mut self) -> bool {
        self.link_probe.bump_seq();
        self.controller.hovered_link.take().is_some()
    }

    pub(super) fn update_hovered_link(
        &mut self,
        position: Point<Pixels>,
        modifiers: Modifiers,
        frame: &PublishedFrame,
        cx: &mut Context<Self>,
    ) -> bool {
        if !nmd_ui::is_primary_modifier(modifiers, cx.platform_info().os) {
            self.controller.last_link_probe = None;
            return self.clear_hover_link();
        }

        let hit = self.hit_test(position, false);
        let probe = hit.map(|h| (h.point, h.block_id, frame.revision));

        if probe == self.controller.last_link_probe {
            return false;
        }

        self.controller.last_link_probe = probe;

        let Some(hit) = hit else {
            return self.clear_hover_link();
        };

        if self.hovered_link_covers_hit(hit).is_some() {
            return false;
        }

        self.resolve_link_at(hit, frame, LinkAction::Hover, cx)
    }

    /// Handles Cmd/Ctrl+Click without blocking the UI thread on filesystem stats or frozen reads.
    /// Returns `true` if a link was opened immediately or an async probe was dispatched.
    pub(super) fn open_link_at_click(
        &mut self,
        position: Point<Pixels>,
        frame: &PublishedFrame,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(hit) = self.hit_test(position, false) else {
            return false;
        };

        if let Some(link) = self.hovered_link_covers_hit(hit) {
            cx.emit(TerminalPaneEvent::OpenLink(link.target));
            return true;
        }

        self.resolve_link_at(hit, frame, LinkAction::Open, cx)
    }

    fn hovered_link_covers_hit(&self, hit: HitTestResult) -> Option<HoveredLink> {
        let link = self.controller.hovered_link.as_ref()?;

        let covers = link.segments.iter().any(|&(line, col, cols)| {
            line == hit.point.line
                && hit.point.col >= col
                && hit.point.col < col.saturating_add(cols)
        });

        covers.then(|| link.clone())
    }

    fn apply_link_result(
        &mut self,
        action: LinkAction,
        next_link: Option<HoveredLink>,
        cx: &mut Context<Self>,
    ) -> bool {
        match action {
            LinkAction::Hover => {
                let changed = self.controller.hovered_link != next_link;
                self.controller.hovered_link = next_link;
                changed
            }
            LinkAction::Open => next_link.is_some_and(|link| {
                cx.emit(TerminalPaneEvent::OpenLink(link.target));
                true
            }),
        }
    }

    fn spawn_link_probe<T: Send + 'static>(
        &mut self,
        action: LinkAction,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> T + Send + 'static,
        finish: impl FnOnce(&mut Self, T) -> Option<HoveredLink> + 'static,
    ) -> bool {
        let is_hover = matches!(action, LinkAction::Hover);
        let seq = is_hover.then(|| self.link_probe.bump_seq());

        let task = cx.spawn(async move |weak, cx| {
            let result = cx.background_spawn(async move { work() }).await;

            let _ = weak.update(cx, |this, cx| {
                if let Some(expected) = seq {
                    if this.link_probe.seq != expected {
                        return;
                    }
                    this.link_probe.task = None;
                }

                let next = finish(this, result);

                if this.apply_link_result(action, next, cx) && is_hover {
                    cx.notify();
                }
            });
        });

        if is_hover {
            self.link_probe.task = Some(task);
            false
        } else {
            task.detach();
            true
        }
    }

    /// Resolves live URLs and TTL-cached paths synchronously without I/O, and offloads frozen-block
    /// `BlockReader` reads and uncached filesystem stats to `background_executor`.
    fn resolve_link_at(
        &mut self,
        hit: HitTestResult,
        frame: &PublishedFrame,
        action: LinkAction,
        cx: &mut Context<Self>,
    ) -> bool {
        let workspace_root = self.config.workspace_root.clone();

        if let Some(block_id) = hit.block_id {
            let blocks = self.session.block_snapshot();
            let reader = self.session.block_reader().clone();

            return self.spawn_link_probe(
                action,
                cx,
                move || {
                    resolve_frozen_link_blocking(
                        hit,
                        block_id,
                        &blocks,
                        &reader,
                        workspace_root.as_deref(),
                    )
                },
                |_, link| link,
            );
        }

        let next_link = match parse_live_link_candidate(hit, frame) {
            None => None,
            Some(LinkCandidate::Url(resolved)) => Some(HoveredLink {
                target: resolved.target,
                segments: map_link_segments(hit.point.line, resolved.segments),
            }),
            Some(LinkCandidate::FilePath {
                raw_path,
                line,
                column,
                segments,
            }) => {
                let segments = map_link_segments(hit.point.line, segments);
                let cache_key = (raw_path.clone(), workspace_root.clone());

                if let Some(cached) = self.link_probe.lookup_cached(&cache_key) {
                    cached.map(|path| file_link(path, line, column, segments))
                } else {
                    return self.spawn_link_probe(
                        action,
                        cx,
                        move || resolve_existing_file(&raw_path, workspace_root.as_deref()),
                        move |this, resolved| {
                            this.link_probe.insert_cached(cache_key, resolved.clone());
                            resolved.map(|path| file_link(path, line, column, segments))
                        },
                    );
                }
            }
        };

        if matches!(action, LinkAction::Hover) {
            self.link_probe.bump_seq();
        }

        self.apply_link_result(action, next_link, cx)
    }
}

fn file_link(
    path: PathBuf,
    line: Option<u32>,
    column: Option<u32>,
    segments: Vec<(usize, u16, u16)>,
) -> HoveredLink {
    HoveredLink {
        target: LinkTarget::WorkspaceFile { path, line, column },
        segments,
    }
}

fn offset_row(base_row: usize, delta: i64, row_count: usize) -> Option<usize> {
    usize::try_from(base_row as i64 + delta)
        .ok()
        .filter(|&i| i < row_count)
}

fn row_link_input(snap: &SnapshotRow, cols: u16) -> RowLinkInput {
    RowLinkInput {
        text: snap.plain_text(cols),
        wrapped: snap.meta.wrapped,
        hyperlinks: snap.meta.hyperlinks.clone(),
    }
}

fn map_link_segments(anchor: usize, segments: Vec<RowSegment>) -> Vec<(usize, u16, u16)> {
    segments
        .into_iter()
        .filter_map(|s| {
            Some((
                anchor.checked_add_signed(s.delta as isize)?,
                s.col as u16,
                s.cols as u16,
            ))
        })
        .collect()
}

fn parse_live_link_candidate(hit: HitTestResult, frame: &PublishedFrame) -> Option<LinkCandidate> {
    let count = frame.live_block_row_count();
    parse_link_candidate(hit.point.col as usize, |delta| {
        let row = frame.live_block_row(offset_row(hit.local_row, delta, count)?)?;
        Some(row_link_input(row, frame.cols))
    })
}

fn resolve_frozen_link_blocking(
    hit: HitTestResult,
    block_id: u64,
    blocks: &BlockSnapshot,
    reader: &BlockReader,
    workspace_root: Option<&Path>,
) -> Option<HoveredLink> {
    const WINDOW: i64 = 8;

    let rows: [Option<RowLinkInput>; 17] = {
        let palette = reader.palette();
        let entry = blocks.find_by_id(block_id)?;
        let block_ref = reader.acquire(entry.handle)?;
        let cols = block_ref.cols();

        array::from_fn(|slot| {
            let idx = offset_row(hit.local_row, slot as i64 - WINDOW, entry.rows)?;
            Some(row_link_input(
                &block_ref.read_row(idx, &palette).ok().flatten()?,
                cols,
            ))
        })
    };

    let resolved = resolve_link(hit.point.col as usize, workspace_root, |delta| {
        rows.get(usize::try_from(delta + WINDOW).ok()?)?.clone()
    })?;

    Some(HoveredLink {
        target: resolved.target,
        segments: map_link_segments(hit.point.line, resolved.segments),
    })
}
