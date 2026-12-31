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

## 2. Avoid Overusing `Arc`, Locks, and `OnceLock`

- **Prefer single-owner Tokio actors + `tokio::sync::watch` over shared `Arc<Mutex<_>>`**
  - Background polling/service state (such as `ProviderQuotaService` and `TokenUsageService`) should be owned by a single Tokio actor communicating via `mpsc` commands and exposing lock-free snapshots via `watch::Receiver::borrow().clone()`.
- **Minimize lock scope and avoid locks on UI/render hot paths**
  - Only introduce `parking_lot::Mutex` / `RwLock` (never `std::sync::Mutex` / `RwLock`, denied by `clippy.toml`) when state must genuinely be shared synchronously across threads (e.g. one-time startup handoff like `actor_runner.lock().take()`).
  - Do not wrap values in `Arc` unless ownership must cross thread or `'static` async task boundaries; prefer borrowing (`&T`), owned moves, or UI-thread `Rc<Cell<_>>` / `Rc<RefCell<_>>` where appropriate.
- **Do not mirror top-level GPUI globals into `OnceLock` fields**
  - Top-level globals initialized at app/test startup (such as `gpui_tokio::init(cx)` via `Tokio::handle(cx)`, `Theme`, and `UiLocale`) should be read directly by passing `cx: &App` into the caller (matching `ensure_terminal_registry(&self, cx: &App)` and `image_byte_loader(&self, cx: &App)`). Never add `OnceLock<TokioHandle>` fields or scatter `ensure_*` calls just to preserve a parameterless signature.
  - Reserve `OnceLock` on runtime structs for genuinely lazy, expensive, runtime-scoped resources (such as `remote_image_client: OnceLock<reqwest::Client>`) that should neither initialize eagerly on cold start nor live in a process-wide `static` (where pooled connections would outlive per-test Tokio runtimes).

---

## 3. Do Not Duplicate Existing Utility Functions

Before writing a new helper (parsing, formatting, path/env/process handling, timestamps, icons), search existing shared modules first and reuse or extract common logic:

- **`crates/base`**: `format` (`format_byte_size`, `format_iec_bytes`, `format_compact_tokens`, duration/truncation helpers), `time::now_ms`, `path`, `utils`.
- **`crates/platform`**: `login_env` (`LoginShellEnv::resolve_async`, `resolve_executable`, `prepare_command_with_windows_shim`, case-aware `set_env_key` / `remove_env_key`), `process` (`KillOnCloseJob`, `configure_no_window`, process group signals), `path`, `timezone::resolve_local_timezone`, `locale`, `fonts::probe_installed_font_families`.
- **`crates/chat/src/utils.rs`**: shared JSON helpers such as `extract_str_any` and `parse_embedded_json_object` (shared across CLI probes like `antigravity` and `ccusage`).
- **`crates/chat_core`**: shared transcript/composer logic (prompt history extraction, focus labels, assistant preview truncation) reused across `ChatView`, `ComposerView`, and `SideChatPane`.
- **`crates/chat_ui`**: `format_exact_timestamp`, `ProviderIcon`, `ProviderLogo::from_icon_key`.
- **`crates/ui`**: `Card`, `Banner`, `EmptyState`, `Select`, `SegmentedControl`, `Button`, `Spinner`, `TooltipView` / `tooltip_text`, `AnimatedPresence`, `AsyncWeakEntity`, `TwoGenCache`, `BoundedGpuCache`.

If two modules need the same non-trivial helper (e.g. tolerantly extracting JSON from noisy CLI stdout), extract it into the appropriate shared `utils` module instead of copy-pasting. Only keep a separate formatter when the product formatting spec intentionally differs (e.g. `nmd_protocol::token_usage::format_compact_token_count` vs `nmd_base::format::format_compact_tokens`), and document why in its doc comment.

---

## 4. Avoid Redundant View State Containers and Callbacks

- **Reuse existing namespaced toggle sets before adding new `HashSet` / `HashMap` fields**
  - Before adding a new per-block toggle container, callback, or render-context field on views like `ChatView`, check existing namespaced sets (`markdown_view_toggles`, `expanded_code_blocks`, `AnimatedDisclosureSet` fields) and reuse them with a distinct prefix (e.g. `{row_key}-code-{idx}`, `{row_key}-mermaid-{idx}`, `{row_key}-math-{idx}`, `{row_key}-ext-img-{idx}`).
  - Reusing `markdown_view_toggles` + `on_toggle_markdown_view` avoids parallel callback propagation, preserves targeted `ListState` row remeasurement (`remeasure_row_by_prefix`), and automatically extends to secondary hosts such as `SubagentCard`.
- **Keep empty-case render paths allocation-free**
  - When computing optional derived collections during `render()` (such as a message-wide `Rc<[ImageGalleryItem]>` gallery), return `None` when empty so common rows without that feature perform zero heap allocations.

---

## 5. Never Run Blocking or Expensive Non-UI Work on the Main Thread

GPUI's main thread and **Foreground Executor** (`cx.spawn(...)`) share the UI event loop. Keep every synchronous handler, `render()` / `paint()` pass, and foreground future strictly lightweight:

- **Never poll Tokio, I/O, or heavy CPU futures directly on GPUI's Foreground Executor**
  - Any `async` work calling into `ChatRuntime`, SQLite, network, filesystem, process spawning, or heavy parsing must run via `Tokio::spawn(cx, ...)` (for Tokio-bound work) or `cx.background_executor().spawn(...)` (for pure CPU or blocking OS probes), awaiting only the lightweight handle on `cx.spawn(...)`.
  - Never call `Tokio::handle(cx).enter()` on the foreground executor to drive Tokio futures inline; spawn onto Tokio and return a `'static` future (`+ use<>`).
- **Keep `render()`, `paint()`, and interactive handlers strictly I/O-free and non-blocking**
  - Never run filesystem probes (`Path::exists`, `is_file`, `metadata`, directory scans), Windows Registry queries, OS clipboard reads on hover/right-click menu open, full system font enumeration (`all_font_names`), or native FFI handle acquisition/destruction (`BlockReader::acquire` / `drop(BlockRef)`) on the main thread.
  - On cache miss during `render()` or `paint()` (e.g. frozen terminal rows/images, link path probing, image decoding), paint a placeholder and queue an async background fetch via `cx.defer(...)` -> `cx.background_executor().spawn(...)` with generation/epoch cancellation guards.
- **Offload heavy CPU work and precompute derived display data off-thread**
  - Move image decoding/swizzling (RGBA->BGRA, Kitty graphics, PNG/JPEG decode), diff computation, Markdown/JSON/color-scheme parsing, full-transcript and cross-block search indexing, and large text extraction (>64 rows or across frozen blocks) onto background executors or dedicated actors (`Termio`).
  - Precompute lowercase search fields, formatted tool/output previews, QR matrices, and O(1) content digests (e.g. `ContentDigest` for `data:` URIs) once off-thread or in revision-keyed caches instead of recomputing or cloning on every `render()`.
- **Keep cold startup and `on_reopen` non-blocking**
  - Run database initialization, log rotation, timezone resolution, update cleanup, and external binary discovery off the main thread; use targeted OS probes (`nmd_platform::fonts::probe_installed_font_families`) for startup font defaults and defer full system font catalog scans (`ensure_system_fonts_loaded`) until Settings opens.
  - Reuse the existing runtime (`GlobalAppRuntime`) on macOS `on_reopen` instead of re-opening storage synchronously on the main thread.

---

## 6. Avoid Poisoning macOS `xcrun_db` with Sandboxed Metal Builds

Starting with Xcode 26/27, Apple decoupled the Metal Toolchain into a MobileAsset cryptex mounted under `/private/var/run/com.apple.security.cryptexd/mnt/com.apple.MobileAsset.MetalToolchain-*`, leaving `/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/metal` as a stub that prints `error: cannot execute tool 'metal' due to missing Metal Toolchain; use: xcodebuild -downloadComponent MetalToolchain`.

- **Why sandboxed builds break host builds too**
  - `gpui`'s `build.rs` invokes `xcrun -sdk macosx metal` / `metallib` on clean builds, new `target/` dirs, new profiles, or `gpui` updates.
  - `xcrun` caches tool lookups in the host user's `$(getconf DARWIN_USER_TEMP_DIR)/xcrun_db` (ignoring `TMPDIR`, and `--no-cache` still writes back).
  - Inside a macOS sandbox that allows writing `DARWIN_USER_TEMP_DIR` but blocks reading `/private/var/run/com.apple.security.cryptexd/mnt/...` and MobileAsset/CoreSimulator XPC, `xcrun` fails to `stat` the real cryptex binary, falls back via `xcodebuild -find metal` to the `XcodeDefault.xctoolchain/usr/bin/metal` stub, and **writes that stub path into the shared `xcrun_db`**. Subsequent unsandboxed builds then hit the poisoned cache and fail with the missing Metal Toolchain error.
- **How agents must handle `missing Metal Toolchain` errors**
  - Do not run clean `gpui` / Metal shader builds inside a restricted sandbox when `gpui`'s `build.rs` must execute; incremental builds that only touch workspace crates do not invoke `xcrun metal` and can stay sandboxed.
  - If a sandboxed command triggers `cannot execute tool 'metal' due to missing Metal Toolchain`, **always clear the poisoned cache** (`rm -f "$(getconf DARWIN_USER_TEMP_DIR)/xcrun_db"` or `xcrun -k`) before retrying outside the sandbox, so the host terminal is never left with a poisoned `xcrun_db`.
  - Do not assume the toolchain is uninstalled or immediately ask the user to re-download it. First verify with `xcrun --verbose -f metal` (outside the sandbox) and `mount | grep MetalToolchain`:
    - If mounted for the current `xcodebuild -version` build, clearing `xcrun_db` fixes it immediately.
    - If unmounted after reboot/sleep, open Xcode or run `xcodebuild -downloadComponent MetalToolchain` to trigger remounting.
    - If Xcode updated to a new build number not present under `/System/Library/AssetsV2/com_apple_MobileAsset_MetalToolchain/`, download the matching component with `xcodebuild -downloadComponent MetalToolchain`.

---

## 7. Keep Platform-Specific Code Inside `nmd_platform` / `nmd_platform_desktop`

Do not add new `#[cfg(target_os = ...)]`, `#[cfg(windows)]`, `#[cfg(unix)]`, `std::os::*`, or OS-SDK Cargo dependencies (`windows*`, `libc`, `objc2*`, `mach2`, `security-framework`, `webview2-com`, `embed-resource`, etc.) outside `crates/platform` (headless OS primitives) and `crates/platform_desktop` (GPUI + OS-SDK bridges).

- **Route OS primitives and feature toggles through `nmd_platform` / `nmd_platform_desktop`**
  - Background worker pools: use `nmd_platform::worker::{WorkerPool, WorkerHandler, PollWork, WorkerPoolConfig}` (runs on the Windows default thread pool on Windows and labeled GCD concurrent queues on macOS with zero idle OS threads, and named `Condvar`-parked OS threads elsewhere).
  - Process groups, job objects, and shell commands: use `nmd_platform::process::{ManagedChildTree, PendingChildTree, ChildTreeDropPolicy, configure_isolated_process_group, remove_env_var_case_aware, build_shell_command}`.
  - Filesystem security & permissions: use `nmd_platform::fs::{write_file_atomically, open_regular_file_no_follow, set_executable_permissions}`.
  - Process signals & URI paths: use `nmd_platform::signal::wait_for_shutdown_or_reload` and `nmd_platform::path::file_uri_to_local_path`.
  - UI layout, shell features, and platform default fonts: branch on `nmd_platform::capabilities::capabilities()` (or `CAPABILITIES`) with normal `if` / `const` expressions instead of `#[cfg(target_os = ...)]`.
  - Desktop GPUI + OS-SDK bridges (embedded WebView backends and Tokio/GPUI runtime startup): live in `nmd_platform_desktop::{webview, runtime}` so `nmd_platform` stays headless and GPUI-free.
- **Pre-commit ratchet enforcement (`platform-boundary`)**
  - `tools/hooks/platform_boundary.py` (wired into `.pre-commit-config.yaml`) rejects any new platform conditional or OS-SDK dependency outside `crates/platform` and `crates/platform_desktop`.
  - Remaining legacy files are tracked in `tools/hooks/platform_boundary_allowlist.json` as a monotonic ratchet: counts may shrink (regenerate with `python tools/hooks/platform_boundary.py --update-baseline` after migrating a file), but never grow.

---

## 8. Avoid GPUI Entity Re-entrancy

GPUI's `EntityMap` enforces exclusive, non-reentrant leases during every `Entity::update`. Calling `Entity::update`, `WeakEntity::update`, `Entity::read`, or `WeakEntity::read_with` on any entity already leased on the current call stack panics (`cannot update/read X while it is already being updated`). Keep synchronous entity calls strictly acyclic (a DAG):

- **Enforce a strict downward update DAG**
  - Layers: `AppState` / `ShellOverlayState` (L0) -> domain sub-stores like `BotAutomationsStore` / `QuotaStore` (L1); `WorkspaceView` (L2) -> owned child views like `RightSidebarPane` / `ComposerView` / `ChatView` (L3) -> widgets and global coordinators like `ActiveTransientOverlay` (L4).
  - Synchronous `.update(cx, ...)` / `.read(cx)` may only flow downward (L0 -> L1, L2 -> L3 -> L4, or top-level UI handlers -> L0/L2/L3). Never synchronously `.update()` or `.read()` an ancestor entity from a child store, child view, or global coordinator.
- **Use `nmd_ui::AsyncWeakEntity<T>` for ancestor back-references**
  - When a child store or child view needs a weak reference to an ancestor (such as `AppState`, `WorkspaceView`, or `TopbarView`), store `AsyncWeakEntity<T>` instead of a raw `WeakEntity<T>`.
  - `AsyncWeakEntity::update` and `read_with` only accept `&mut AsyncApp` / `&AsyncApp`, turning accidental synchronous re-entrancy inside `&mut Context<Self>` methods into a compile error. For deferred transitions from sync code, use `defer_update` / `defer_update_in`.
- **Use the right upward/cross-entity communication pattern**
  - **Parent calls child and needs a parent side effect**: return data or an effect value from the child method (e.g. `BotAutomationsStore::start_watcher -> Option<Vec<ChatId>>`) and apply it on `&mut self` in the parent.
  - **Child notifies parent of user intent**: emit an event via `cx.emit(...)` + `cx.subscribe(...)` (e.g. `RightSidebarEvent::RequestDeleteSideChat`), which GPUI runs in `flush_effects` after the active update unwinds.
  - **Shared action facade called from inside an already-leased entity**: pass `&mut Self` / `&mut Context<Self>` through an active target (matching `AppActions::in_workspace` / `WorkspaceTarget::{Active, Detached}`) instead of routing back through `WeakEntity::update` or `window_handle.update -> entity.update`.
  - **Global coordinators (e.g. `ActiveTransientOverlay`)**: never synchronously `read` or `update` another registered entity during registration or dismissal; treat liveness as active registration and defer superseded `dismiss` callbacks via `cx.defer` with generation/identity guards.
  - **Controlled widget updates**: programmatic parent calls (`set_value`, `close`, `reset`, `sync_*`) must never synchronously fire user-facing `on_change` / `on_close` callbacks.
- **Cover non-empty state in hot-toggle and overlay tests**
  - Tests for watcher startup, feature toggles, and overlay mutual exclusion must seed non-empty persisted/live state (e.g. existing automation runs, open popovers/dropdowns, hidden side chats) so conditional branches that previously triggered re-entrancy are actually exercised.
