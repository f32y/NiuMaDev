# NiuMaDev Engineering Guidelines

Follow these rules when adding features or modifying code in the Rust + GPUI workspace.

---

## 1. Avoid Unnecessary GPUI Redraws

- **Isolate domain state with dedicated revision counters**
  - In `AppState` (`crates/app/src/app_state/mod.rs`), keep independent background/auxiliary state (e.g. `QUOTA`, `TOKEN_USAGE`) off `data_revision`, `settings_revision`, `chats_catalog_revision`, and `feed_revision`.
  - Use bitmask checks in `bump_revisions` so combining isolated `StateChange` flags never accidentally increments `data_revision`.
  - Use targeted helpers like `notify_quota_only` / `notify_token_usage_only`, and only emit when the underlying value actually changed (`self.field != incoming`).
- **Do not emit speculative notifications before an async service confirms work**
  - When triggering a refresh that may hit an in-memory TTL or backoff (such as window focus or periodic timers), do not eagerly toggle a UI flag and call `cx.notify()` before the actor starts real work. Let the actor publish `Fetching` over its `watch` channel as the single source of truth so TTL hits cause zero observer wakeups and zero redraws.
- **Gate observers on revisions, visibility, and active state**
  - Leaf views observing `AppState` must early-return when their tracked revision(s) have not changed.
  - Inactive settings panels must skip `cx.notify()` on store/theme/locale updates while `active == false`.
  - Floating triggers (e.g. sidebar footer buttons) should skip `cx.notify()` when their popover is closed and the rendered trigger label/tone is unchanged.
  - Never call `on_activated` twice during section navigation (e.g. when `select_section` already activated the target panel).
- **Guard local UI mutations and cache derived view models**
  - Check equality before calling `cx.notify()` in click/select/open-change handlers.
  - Cache derived dashboard view models keyed by `(revision, filter_params, anchor_date)` so purely local UI interactions (toggling dropdowns, chart legend series, or table expansion) do not re-clone snapshots or recompute aggregations on every render.
  - Follow `clippy.toml`: never use `Entity::cached()` / `AnyView::cached()`; use `nmd_ui::PaneSlot` for top-level layout isolation.

---

## 2. Avoid Overusing `Arc` and Locks

- **Prefer single-owner Tokio actors + `tokio::sync::watch` over shared `Arc<Mutex<_>>`**
  - Background polling/service state (such as `ProviderQuotaService` and `TokenUsageService`) should be owned by a single Tokio actor communicating via `mpsc` commands and exposing lock-free snapshots via `watch::Receiver::borrow().clone()`.
- **Minimize lock scope and avoid locks on UI/render hot paths**
  - Only introduce `parking_lot::Mutex` / `RwLock` (never `std::sync::Mutex` / `RwLock`, denied by `clippy.toml`) when state must genuinely be shared synchronously across threads (e.g. one-time startup handoff like `actor_runner.lock().take()`).
  - Do not wrap values in `Arc` unless ownership must cross thread or `'static` async task boundaries; prefer borrowing (`&T`), owned moves, or UI-thread `Rc<Cell<_>>` (for GPUI `canvas` bounds probes) where appropriate.

---

## 3. Do Not Duplicate Existing Utility Functions

Before writing a new helper (parsing, formatting, path/env/process handling, timestamps, icons), search existing shared modules first and reuse or extract common logic:

- **`crates/base`**: `format` (`format_byte_size`, `format_iec_bytes`, `format_compact_tokens`, duration/truncation helpers), `time::now_ms`, `path`, `utils`.
- **`crates/platform`**: `login_env` (`LoginShellEnv::resolve_async`, `resolve_executable`, `prepare_command_with_windows_shim`, case-aware `set_env_key` / `remove_env_key`), `process` (`KillOnCloseJob`, `configure_no_window`, process group signals), `path`, `timezone::resolve_local_timezone`, `locale`.
- **`crates/chat/src/utils.rs`**: shared JSON helpers such as `extract_str_any` and `parse_embedded_json_object` (shared across CLI probes like `antigravity` and `ccusage`).
- **`crates/chat_ui`**: `format_exact_timestamp`, `ProviderIcon`, `ProviderLogo::from_icon_key`.
- **`crates/ui`**: `Card`, `Banner`, `EmptyState`, `Select`, `SegmentedControl`, `Button`, `Spinner`, `TooltipView` / `tooltip_text`, `AnimatedPresence`.

If two modules need the same non-trivial helper (e.g. tolerantly extracting JSON from noisy CLI stdout), extract it into the appropriate shared `utils` module instead of copy-pasting. Only keep a separate formatter when the product formatting spec intentionally differs (e.g. `nmd_protocol::token_usage::format_compact_token_count` vs `nmd_base::format::format_compact_tokens`), and document why in its doc comment.
