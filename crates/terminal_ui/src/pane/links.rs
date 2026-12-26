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

#[derive(Default)]
pub(super) struct LinkProbeState {
    path_cache: FxHashMap<(String, Option<PathBuf>), (Instant, Option<PathBuf>)>,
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

    fn store_or_detach(&mut self, task: Task<()>, track_hover_task: bool) {
        if track_hover_task {
            self.task = Some(task);
        } else {
            task.detach();
        }
    }

    fn lookup_cached_path(
        &mut self,
        raw_path: &str,
        workspace_root: Option<&PathBuf>,
    ) -> Option<Option<PathBuf>> {
        let key = (raw_path.to_string(), workspace_root.cloned());

        if let Some((stored_at, resolved)) = self.path_cache.get(&key) {
            if stored_at.elapsed() <= LINK_PATH_CACHE_TTL {
                return Some(resolved.clone());
            }
            self.path_cache.remove(&key);
        }

        None
    }

    fn insert_cached_path(
        &mut self,
        raw_path: String,
        workspace_root: Option<PathBuf>,
        resolved: Option<PathBuf>,
    ) {
        if self.path_cache.len() >= LINK_PATH_CACHE_CAPACITY {
            let now = Instant::now();
            self.path_cache.retain(|_, (stored_at, _)| {
                now.saturating_duration_since(*stored_at) <= LINK_PATH_CACHE_TTL
            });

            if self.path_cache.len() >= LINK_PATH_CACHE_CAPACITY {
                self.path_cache.clear();
            }
        }

        self.path_cache
            .insert((raw_path, workspace_root), (Instant::now(), resolved));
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

        let hit = self.render_state.borrow().hit_map.hit_test(position, false);
        let probe = hit.map(|h| (h.point, h.block_id, frame.revision));

        if probe == self.controller.last_link_probe {
            return false;
        }

        self.controller.last_link_probe = probe;

        let Some(hit) = hit else {
            return self.clear_hover_link();
        };

        // Short-circuit when sweeping across columns already covered by the resolved link
        // on an immutable frozen block (or same live frame revision).
        if self.hovered_link_covers_hit(hit).is_some() {
            return false;
        }

        let (changed, _) = self.resolve_link_at(hit, frame, true, cx, |this, next_link, _cx| {
            if this.controller.hovered_link != next_link {
                this.controller.hovered_link = next_link;
                true
            } else {
                false
            }
        });

        changed
    }

    /// Handles Cmd/Ctrl+Click without blocking the UI thread on filesystem stats or frozen reads.
    /// Returns `true` if a link was opened immediately or an async probe was dispatched.
    pub(super) fn open_link_at_click(
        &mut self,
        position: Point<Pixels>,
        frame: &PublishedFrame,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(hit) = self.render_state.borrow().hit_map.hit_test(position, false) else {
            return false;
        };
        if let Some(link) = self.hovered_link_covers_hit(hit) {
            cx.emit(TerminalPaneEvent::OpenLink(link.target));
            return true;
        }

        let (_, handled) = self.resolve_link_at(hit, frame, false, cx, |_this, next_link, cx| {
            if let Some(link) = next_link {
                cx.emit(TerminalPaneEvent::OpenLink(link.target));
            }
            false
        });

        handled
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

    fn finish_async_link_probe<F>(
        &mut self,
        seq: Option<u64>,
        next_link: Option<HoveredLink>,
        cx: &mut Context<Self>,
        on_resolved: F,
    ) where
        F: FnOnce(&mut Self, Option<HoveredLink>, &mut Context<Self>) -> bool,
    {
        if let Some(expected) = seq {
            if self.link_probe.seq != expected {
                return;
            }
            self.link_probe.task = None;
        }

        if on_resolved(self, next_link, cx) {
            cx.notify();
        }
    }

    /// Shared sync/async link resolver backing both hover probing and Cmd/Ctrl+Click opening.
    ///
    /// Resolves live URLs and TTL-cached paths synchronously without I/O, and offloads frozen-block
    /// `BlockReader` reads and uncached filesystem stats to `background_executor`.
    fn resolve_link_at<F>(
        &mut self,
        hit: HitTestResult,
        frame: &PublishedFrame,
        track_hover_task: bool,
        cx: &mut Context<Self>,
        on_resolved: F,
    ) -> (bool, bool)
    where
        F: FnOnce(&mut Self, Option<HoveredLink>, &mut Context<Self>) -> bool + 'static,
    {
        let seq = track_hover_task.then(|| self.link_probe.bump_seq());
        let workspace_root = self.config.workspace_root.clone();

        if let Some(block_id) = hit.block_id {
            let blocks = self.session.block_snapshot();
            let reader = self.session.block_reader().clone();

            let task = cx.spawn(async move |weak, cx| {
                let next_link = cx
                    .background_spawn(async move {
                        resolve_frozen_link_blocking(
                            hit,
                            block_id,
                            &blocks,
                            &reader,
                            workspace_root.as_deref(),
                        )
                    })
                    .await;

                let _ = weak.update(cx, |this, cx| {
                    this.finish_async_link_probe(seq, next_link, cx, on_resolved);
                });
            });
            self.link_probe.store_or_detach(task, track_hover_task);

            return (false, true);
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
                if let Some(cached) = self
                    .link_probe
                    .lookup_cached_path(&raw_path, workspace_root.as_ref())
                {
                    cached.map(|path| HoveredLink {
                        target: LinkTarget::WorkspaceFile { path, line, column },
                        segments: map_link_segments(hit.point.line, segments),
                    })
                } else {
                    let mapped_segments = map_link_segments(hit.point.line, segments);
                    let raw_for_cache = raw_path.clone();
                    let root_for_cache = workspace_root.clone();

                    let task = cx.spawn(async move |weak, cx| {
                        let resolved = cx
                            .background_spawn(async move {
                                resolve_existing_file(&raw_path, workspace_root.as_deref())
                            })
                            .await;

                        let _ = weak.update(cx, |this, cx| {
                            this.link_probe.insert_cached_path(
                                raw_for_cache,
                                root_for_cache,
                                resolved.clone(),
                            );

                            let next_link = resolved.map(|path| HoveredLink {
                                target: LinkTarget::WorkspaceFile { path, line, column },
                                segments: mapped_segments,
                            });
                            this.finish_async_link_probe(seq, next_link, cx, on_resolved);
                        });
                    });
                    self.link_probe.store_or_detach(task, track_hover_task);

                    return (false, true);
                }
            }
        };

        let found_sync = next_link.is_some();
        let changed = on_resolved(self, next_link, cx);
        (changed, found_sync)
    }
}

fn row_link_input(snap: &SnapshotRow, cols: u16) -> RowLinkInput {
    RowLinkInput {
        text: snap.plain_text(cols),
        wrapped: snap.meta.wrapped,
        hyperlinks: snap.meta.hyperlinks.clone(),
    }
}

fn parse_live_link_candidate(hit: HitTestResult, frame: &PublishedFrame) -> Option<LinkCandidate> {
    let base_row = hit.local_row as i64;
    let row_count = frame.live_block_row_count() as i64;

    parse_link_candidate(hit.point.col as usize, |delta| {
        let target = base_row + delta;
        if target < 0 || target >= row_count {
            return None;
        }
        let snap = frame.live_block_row(target as usize)?;
        Some(row_link_input(snap, frame.cols))
    })
}

fn map_link_segments(anchor_line: usize, segments: Vec<RowSegment>) -> Vec<(usize, u16, u16)> {
    segments
        .into_iter()
        .filter_map(|seg| {
            let line = anchor_line.checked_add_signed(seg.delta as isize)?;
            Some((line, seg.col as u16, seg.cols as u16))
        })
        .collect()
}

fn resolve_frozen_link_blocking(
    hit: HitTestResult,
    block_id: u64,
    blocks: &BlockSnapshot,
    reader: &BlockReader,
    workspace_root: Option<&Path>,
) -> Option<HoveredLink> {
    const LINK_WRAP_WINDOW: i64 = 8;

    let window_rows: [Option<RowLinkInput>; 17] = {
        let palette = reader.palette();
        let entry = blocks.find_by_id(block_id)?;
        let block_ref = reader.acquire(entry.handle)?;
        let cols = block_ref.cols();
        let base_row = hit.local_row as i64;
        let row_count = entry.rows as i64;

        array::from_fn(|slot| {
            let target = base_row + (slot as i64 - LINK_WRAP_WINDOW);

            if target < 0 || target >= row_count {
                return None;
            }

            let snap = block_ref
                .read_row(target as usize, &palette)
                .ok()
                .flatten()?;

            Some(row_link_input(&snap, cols))
        })
    };

    let resolved = resolve_link(hit.point.col as usize, workspace_root, |delta| {
        let slot = usize::try_from(delta + LINK_WRAP_WINDOW).ok()?;
        window_rows.get(slot)?.clone()
    })?;

    Some(HoveredLink {
        target: resolved.target,
        segments: map_link_segments(hit.point.line, resolved.segments),
    })
}
