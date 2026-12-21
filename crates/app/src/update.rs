//! Desktop auto-update controller coordinating platform engines (`Sparkle` on macOS and the
//! JSON/zip updater on Windows/Linux), background check scheduling, and restart-when-idle state.

use std::env;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{Context, Entity, Subscription, Task};
use gpui_tokio::Tokio;
use nmd_protocol::state::UpdateChannel;
#[cfg(target_os = "linux")]
use nmd_updater::linux::{
    current_appimage_path, install_and_relaunch as linux_install_and_relaunch,
};
#[cfg(target_os = "macos")]
use nmd_updater::macos::Updater as SparkleUpdater;
#[cfg(windows)]
use nmd_updater::windows::install_and_relaunch as windows_install_and_relaunch;
use nmd_updater::{
    AvailableUpdate, CheckOutcome, InstallError, UpdateDownloadProgress, UpdateReleaseInfo,
    UpdaterError, check_for_update, current_install_dir, current_target_key, download_and_verify,
    is_install_dir_writable, resolve_feed_base_url,
};
use tokio::fs as tokio_fs;
use tokio::sync::mpsc;
use tokio::task::JoinError;
use tracing::{info, warn};

#[cfg(windows)]
use crate::app_identity::APP_WINDOWS_PACKAGE_LAYOUT;
use crate::app_identity::{APP_UPDATE_POLICY, APP_VERSION, GITHUB_RELEASES_URL};
use crate::app_runtime::now_ms;
use crate::app_state::AppState;

/// Delay before running the first automatic update check after window startup.
pub const INITIAL_AUTO_CHECK_DELAY: Duration = Duration::from_secs(10);

/// Interval between subsequent periodic automatic update checks.
pub const PERIODIC_AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Maximum age of a cached manifest check before `download_update` re-verifies the remote feed.
/// Matches the 5-minute edge cache TTL (`Cache-Control: max-age=300`) on `/v3/*.json`.
pub const PRE_DOWNLOAD_REFRESH_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// Lifecycle state of the desktop auto-updater.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppUpdateStatus {
    Disabled,
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Downloaded,
    Installing,
    Error,
}

/// Snapshot of the desktop auto-updater rendered by the About panel and notification card.
#[derive(Clone, Debug, PartialEq)]
pub struct AppUpdateState {
    pub status: AppUpdateStatus,
    pub enabled: bool,
    pub disabled_reason: Option<String>,
    pub current_version: String,
    pub channel: UpdateChannel,
    pub auto_check: bool,
    pub checked_at_ms: Option<u64>,
    pub release: Option<UpdateReleaseInfo>,
    pub progress: Option<UpdateDownloadProgress>,
    pub error_message: Option<String>,
}

/// Semantic classification of the latest updater error so UI copy can adapt dynamically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateErrorKind {
    Generic,
    NotWritable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckMode {
    Manual,
    Auto,
    SilentRefresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InFlightOp {
    Check,
    SilentRefresh,
    DownloadProbe,
    Download,
    InstallProbe,
    Install,
}

type InstallHook = Arc<dyn Fn(&Path, &Path) -> Result<(), InstallError> + Send + Sync>;

/// Injectable configuration for `UpdaterController`, used both in production and isolated tests.
#[derive(Clone)]
pub struct UpdaterRuntimeConfig {
    pub feed_base_url: String,
    pub current_version: String,
    pub target_key: String,
    pub updates_dir: PathBuf,
    pub install_dir: Option<PathBuf>,
    pub use_sparkle: bool,
    pub auto_schedule: bool,
    pub quit_on_install: bool,
    pub install_hook: Option<InstallHook>,
}

impl UpdaterRuntimeConfig {
    /// Builds the default production configuration for the active platform and data directory.
    pub fn for_app(data_dir: Option<&Path>) -> Self {
        let updates_dir = data_dir
            .map(|dir| dir.join("updates"))
            .unwrap_or_else(|| env::temp_dir().join("niumadev-updates"));

        Self {
            feed_base_url: resolve_feed_base_url(&APP_UPDATE_POLICY),
            current_version: APP_VERSION.to_string(),
            target_key: current_target_key().to_string(),
            updates_dir,
            install_dir: current_install_dir(),
            use_sparkle: cfg!(target_os = "macos") && !cfg!(test),
            auto_schedule: !cfg!(test),
            quit_on_install: !cfg!(test),
            install_hook: None,
        }
    }
}

/// Reactive GPUI entity owning client update state and coordinating background operations.
pub struct UpdaterController {
    store: Entity<AppState>,
    config: UpdaterRuntimeConfig,
    state: AppUpdateState,
    available_update: Option<AvailableUpdate>,
    downloaded_archive: Option<PathBuf>,
    waiting_for_idle: bool,
    error_kind: Option<UpdateErrorKind>,
    show_error_in_card: bool,
    dismissed_card_key: Option<String>,
    cancel_download: Option<Arc<AtomicBool>>,
    active_op_seq: u64,
    in_flight_op: Option<InFlightOp>,
    last_synced_auto_check: bool,
    last_synced_channel: UpdateChannel,
    #[cfg(target_os = "macos")]
    sparkle: Option<SparkleUpdater>,
    _scheduler_task: Option<Task<()>>,
    _op_task: Option<Task<()>>,
    _progress_task: Option<Task<()>>,
    _store_sub: Subscription,
}

impl UpdaterController {
    pub fn new_with_config(
        store: Entity<AppState>,
        config: UpdaterRuntimeConfig,
        cx: &mut Context<Self>,
    ) -> Self {
        let (auto_check, channel) = {
            let prefs = store.read(cx).preferences();

            (prefs.auto_check_updates, prefs.update_channel)
        };

        #[cfg(target_os = "macos")]
        let (sparkle, enabled, disabled_reason) = if config.use_sparkle {
            match SparkleUpdater::start(auto_check, channel, cfg!(test)) {
                Ok(handle) => (handle, true, None),
                Err(err) => {
                    warn!(?err, "Sparkle updater disabled for this build");

                    (None, false, Some(err.to_string()))
                }
            }
        } else {
            (None, true, None)
        };

        #[cfg(not(target_os = "macos"))]
        let (enabled, disabled_reason) = (true, None);

        let status = if enabled {
            AppUpdateStatus::Idle
        } else {
            AppUpdateStatus::Disabled
        };

        let state = AppUpdateState {
            status,
            enabled,
            disabled_reason,
            current_version: config.current_version.clone(),
            channel,
            auto_check,
            checked_at_ms: None,
            release: None,
            progress: None,
            error_message: None,
        };

        let mut last_settings_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            let settings_rev = store.read(cx).settings_revision();

            if settings_rev == last_settings_revision && !this.waiting_for_idle {
                return;
            }

            last_settings_revision = settings_rev;

            this.handle_store_changed(&store, cx);
        });

        let scheduler_task = if enabled && !config.use_sparkle && config.auto_schedule {
            Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(INITIAL_AUTO_CHECK_DELAY)
                    .await;

                loop {
                    let should_continue = this
                        .update(cx, |controller, cx| {
                            if controller.state.auto_check && controller.can_run_background_check()
                            {
                                controller.run_background_check(cx);
                            }
                        })
                        .is_ok();

                    if !should_continue {
                        break;
                    }

                    cx.background_executor()
                        .timer(PERIODIC_AUTO_CHECK_INTERVAL)
                        .await;
                }
            }))
        } else {
            None
        };

        Self {
            store,
            config,
            state,
            available_update: None,
            downloaded_archive: None,
            waiting_for_idle: false,
            error_kind: None,
            show_error_in_card: false,
            dismissed_card_key: None,
            cancel_download: None,
            active_op_seq: 0,
            in_flight_op: None,
            last_synced_auto_check: auto_check,
            last_synced_channel: channel,
            #[cfg(target_os = "macos")]
            sparkle,
            _scheduler_task: scheduler_task,
            _op_task: None,
            _progress_task: None,
            _store_sub: store_sub,
        }
    }

    pub fn state(&self) -> &AppUpdateState {
        &self.state
    }

    pub fn is_sparkle_managed(&self) -> bool {
        self.config.use_sparkle
    }

    pub fn waiting_for_idle(&self) -> bool {
        self.waiting_for_idle
    }

    #[cfg(test)]
    pub fn error_kind(&self) -> Option<UpdateErrorKind> {
        self.error_kind
    }

    #[cfg(test)]
    pub fn can_run_background_check_for_test(&self) -> bool {
        self.can_run_background_check()
    }

    #[cfg(test)]
    pub fn trigger_background_check_for_test(&mut self, cx: &mut Context<Self>) {
        self.run_background_check(cx);
    }

    #[cfg(test)]
    pub fn set_checked_at_ms_for_test(&mut self, checked_at_ms: Option<u64>) {
        self.state.checked_at_ms = checked_at_ms;
    }

    #[cfg(test)]
    pub fn downloaded_archive_path_for_test(&self) -> Option<PathBuf> {
        self.downloaded_archive.clone()
    }

    pub fn is_not_writable_error(&self) -> bool {
        self.error_kind == Some(UpdateErrorKind::NotWritable)
    }

    pub fn release_page_url(&self) -> String {
        self.state
            .release
            .as_ref()
            .map(|release| release.release_page_url.clone())
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| GITHUB_RELEASES_URL.to_string())
    }

    pub fn can_trigger_check(&self) -> bool {
        if !self.state.enabled {
            return false;
        }

        if self.config.use_sparkle {
            #[cfg(target_os = "macos")]
            {
                return self.sparkle.as_ref().is_some_and(SparkleUpdater::can_check);
            }

            #[cfg(not(target_os = "macos"))]
            {
                return false;
            }
        }

        !matches!(
            self.state.status,
            AppUpdateStatus::Checking | AppUpdateStatus::Downloading | AppUpdateStatus::Installing
        ) && !matches!(
            self.in_flight_op,
            Some(
                InFlightOp::Check
                    | InFlightOp::DownloadProbe
                    | InFlightOp::Download
                    | InFlightOp::InstallProbe
                    | InFlightOp::Install
            )
        )
    }

    /// Reports whether the floating bottom-right `UpdateNotificationCard` should render.
    pub fn should_show_floating_card(&self) -> bool {
        if self.config.use_sparkle || !self.state.enabled {
            return false;
        }

        let Some(key) = self.current_card_key() else {
            return false;
        };

        self.dismissed_card_key.as_deref() != Some(key.as_str())
    }

    pub fn dismiss_floating_card(&mut self, cx: &mut Context<Self>) {
        if self.state.status == AppUpdateStatus::Installing {
            return;
        }

        self.dismissed_card_key = self.current_card_key();

        cx.notify();
    }

    fn begin_op(
        &mut self,
        status: AppUpdateStatus,
        in_flight_op: InFlightOp,
        dismiss_reset: bool,
    ) -> u64 {
        self.active_op_seq = self.active_op_seq.saturating_add(1);
        self.in_flight_op = Some(in_flight_op);
        self.waiting_for_idle = false;

        self.clear_error();

        if dismiss_reset {
            self.dismissed_card_key = None;
        }

        self.state.status = status;

        self.active_op_seq
    }

    fn cancel_silent_refresh_if_running(&mut self) {
        if self.in_flight_op == Some(InFlightOp::SilentRefresh) {
            self.active_op_seq = self.active_op_seq.saturating_add(1);
            self.in_flight_op = None;
            self._op_task = None;
        }
    }

    fn clear_error(&mut self) {
        self.error_kind = None;
        self.show_error_in_card = false;
        self.state.error_message = None;
    }

    fn set_generic_error(
        &mut self,
        message: impl Into<String>,
        show_in_card: bool,
        reset_dismissed: bool,
    ) {
        self.state.status = AppUpdateStatus::Error;
        self.state.progress = None;
        self.state.error_message = Some(message.into());
        self.error_kind = Some(UpdateErrorKind::Generic);
        self.show_error_in_card = show_in_card;

        if reset_dismissed {
            self.dismissed_card_key = None;
        }
    }

    fn spawn_op<T, E, Fut, MapJoin, OnDone>(
        &mut self,
        op_seq: u64,
        cx: &mut Context<Self>,
        fut: Fut,
        map_join_err: MapJoin,
        on_done: OnDone,
    ) where
        T: Send + 'static,
        E: Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        MapJoin: FnOnce(JoinError) -> E + 'static,
        OnDone: FnOnce(&mut Self, Result<T, E>, &mut Context<Self>) + 'static,
    {
        let tokio_task = Tokio::spawn(cx, fut);

        self._op_task = Some(cx.spawn(async move |this, cx| {
            let result = match tokio_task.await {
                Ok(res) => res,
                Err(err) => Err(map_join_err(err)),
            };

            let _ = this.update(cx, |controller, cx| {
                if controller.active_op_seq == op_seq {
                    controller.in_flight_op = None;

                    on_done(controller, result, cx);
                }
            });
        }));
    }

    fn run_background_check(&mut self, cx: &mut Context<Self>) {
        if self.config.use_sparkle || !self.can_run_background_check() {
            return;
        }

        let mode = if matches!(
            self.state.status,
            AppUpdateStatus::Available | AppUpdateStatus::Downloaded
        ) && self.available_update.is_some()
        {
            CheckMode::SilentRefresh
        } else {
            CheckMode::Auto
        };

        self.start_update_check(mode, cx);
    }

    /// Starts an update check (`manual = true` surfaces errors in the floating card and opens
    /// Sparkle's native dialog on macOS).
    pub fn check_for_updates(&mut self, manual: bool, cx: &mut Context<Self>) {
        if !self.can_trigger_check() {
            return;
        }

        if self.config.use_sparkle {
            #[cfg(target_os = "macos")]
            if let Some(sparkle) = &self.sparkle {
                sparkle.check();

                self.state.checked_at_ms = Some(now_ms());

                cx.notify();
            }

            return;
        }

        let mode = if manual {
            CheckMode::Manual
        } else {
            CheckMode::Auto
        };

        self.start_update_check(mode, cx);
    }

    fn start_update_check(&mut self, mode: CheckMode, cx: &mut Context<Self>) {
        let op_seq = match mode {
            CheckMode::Manual => {
                let seq = self.begin_op(AppUpdateStatus::Checking, InFlightOp::Check, true);

                self.state.progress = None;

                cx.notify();

                seq
            }
            CheckMode::Auto => {
                let seq = self.begin_op(AppUpdateStatus::Checking, InFlightOp::Check, false);

                self.state.progress = None;

                cx.notify();

                seq
            }
            CheckMode::SilentRefresh => {
                self.active_op_seq = self.active_op_seq.saturating_add(1);
                self.in_flight_op = Some(InFlightOp::SilentRefresh);

                self.active_op_seq
            }
        };

        let feed_base_url = self.config.feed_base_url.clone();
        let channel = self.state.channel;
        let current_version = self.config.current_version.clone();
        let target_key = self.config.target_key.clone();
        let checked_archive_path = self.downloaded_archive.clone();
        let archive_path_for_probe = checked_archive_path.clone();

        self.spawn_op(
            op_seq,
            cx,
            async move {
                let outcome = check_for_update(
                    &feed_base_url,
                    channel,
                    &current_version,
                    &target_key,
                    &APP_UPDATE_POLICY,
                )
                .await?;

                let archive_exists = match (&outcome, archive_path_for_probe.as_ref()) {
                    (CheckOutcome::Available(_), Some(path)) => tokio_fs::metadata(path)
                        .await
                        .is_ok_and(|meta| meta.is_file()),
                    _ => false,
                };

                Ok((outcome, archive_exists))
            },
            |err| UpdaterError::Network(format!("update check failed: {err}")),
            move |controller, result, cx| {
                controller.finish_update_check(mode, checked_archive_path, result, cx);
            },
        );
    }

    fn finish_update_check(
        &mut self,
        mode: CheckMode,
        checked_archive_path: Option<PathBuf>,
        result: Result<(CheckOutcome, bool), UpdaterError>,
        cx: &mut Context<Self>,
    ) {
        let silent = mode == CheckMode::SilentRefresh;

        if silent && self.waiting_for_idle {
            return;
        }

        match result {
            Ok((CheckOutcome::UpToDate, _)) => {
                self.state.checked_at_ms = Some(now_ms());

                if let Some(old_archive) = self.downloaded_archive.take() {
                    remove_stale_archive(old_archive, cx);
                }

                self.available_update = None;
                self.state.release = None;
                self.state.status = AppUpdateStatus::UpToDate;

                self.clear_error();

                cx.notify();
            }
            Ok((CheckOutcome::Available(update), archive_exists)) => {
                let update = *update;

                self.state.checked_at_ms = Some(now_ms());

                let same_downloaded = archive_exists
                    && self.downloaded_archive == checked_archive_path
                    && self
                        .available_update
                        .as_ref()
                        .is_some_and(|existing| is_same_update_artifact(existing, &update));

                let next_status = if same_downloaded {
                    AppUpdateStatus::Downloaded
                } else {
                    AppUpdateStatus::Available
                };

                let update_changed = self.available_update.as_ref() != Some(&update);

                let artifact_changed = self
                    .available_update
                    .as_ref()
                    .is_none_or(|existing| !is_same_update_artifact(existing, &update));

                let status_changed = self.state.status != next_status;

                if !same_downloaded && let Some(old_archive) = self.downloaded_archive.take() {
                    remove_stale_archive(old_archive, cx);
                }

                if artifact_changed {
                    self.dismissed_card_key = None;
                }

                self.state.release = Some(update.release.clone());
                self.available_update = Some(update);
                self.state.status = next_status;

                self.clear_error();

                if !silent || update_changed || status_changed {
                    cx.notify();
                }
            }
            Err(err) => {
                if silent {
                    warn!(?err, "silent background update check failed");

                    return;
                }

                self.state.checked_at_ms = Some(now_ms());

                let manual = mode == CheckMode::Manual;

                warn!(?err, manual, "update check failed");

                self.set_generic_error(err.to_string(), manual, false);

                cx.notify();
            }
        }
    }

    fn needs_pre_download_refresh(&self) -> bool {
        let Some(checked_at_ms) = self.state.checked_at_ms else {
            return true;
        };

        let now = now_ms();

        let max_age_ms =
            u64::try_from(PRE_DOWNLOAD_REFRESH_MAX_AGE.as_millis()).unwrap_or(u64::MAX);

        now < checked_at_ms || now.saturating_sub(checked_at_ms) >= max_age_ms
    }

    /// Downloads and SHA-256 verifies the available update archive after checking install
    /// directory write permissions, refreshing stale manifest metadata first when needed.
    pub fn download_update(&mut self, cx: &mut Context<Self>) {
        if self.config.use_sparkle || !self.state.enabled {
            return;
        }

        if matches!(
            self.state.status,
            AppUpdateStatus::Downloading | AppUpdateStatus::Installing
        ) || matches!(
            self.in_flight_op,
            Some(
                InFlightOp::DownloadProbe
                    | InFlightOp::Download
                    | InFlightOp::InstallProbe
                    | InFlightOp::Install
            )
        ) {
            return;
        }

        let Some(update) = self.available_update.clone() else {
            self.check_for_updates(true, cx);

            return;
        };

        // Reserve an operation sequence number and probe install-dir writability off the UI
        // thread before emitting any Downloading state or progress bar.
        self.active_op_seq = self.active_op_seq.saturating_add(1);
        self.in_flight_op = Some(InFlightOp::DownloadProbe);

        let probe_seq = self.active_op_seq;
        let install_dir = self.config.install_dir.clone();
        let has_install_hook = self.config.install_hook.is_some();

        self._op_task = Some(cx.spawn(async move |this, cx| {
            let writable = cx
                .background_executor()
                .spawn(async move { check_install_dir_writable(install_dir, has_install_hook) })
                .await;

            let _ = this.update(cx, |controller, cx| {
                if controller.active_op_seq != probe_seq {
                    return;
                }

                controller.in_flight_op = None;

                if !writable {
                    controller.set_not_writable_error(cx);

                    return;
                }

                controller.start_download_after_writable_check(update, cx);
            });
        }));
    }

    fn start_download_after_writable_check(
        &mut self,
        update: AvailableUpdate,
        cx: &mut Context<Self>,
    ) {
        let needs_refresh = self.needs_pre_download_refresh();
        let op_seq = self.begin_op(AppUpdateStatus::Downloading, InFlightOp::Download, true);

        let cancel = Arc::new(AtomicBool::new(false));

        self.cancel_download = Some(Arc::clone(&cancel));

        self.state.progress = Some(UpdateDownloadProgress {
            percent: 0.0,
            bytes_per_second: 0.0,
            transferred: 0.0,
            total: update.asset.size.unwrap_or(0) as f64,
        });

        cx.notify();

        if !needs_refresh {
            self.run_download_transfer(op_seq, update, cancel, cx);

            return;
        }

        let feed_base_url = self.config.feed_base_url.clone();
        let channel = self.state.channel;
        let current_version = self.config.current_version.clone();
        let target_key = self.config.target_key.clone();
        let cancel_for_check = Arc::clone(&cancel);

        self.spawn_op(
            op_seq,
            cx,
            async move {
                if cancel_for_check.load(Ordering::Acquire) {
                    return Err(UpdaterError::Cancelled);
                }

                check_for_update(
                    &feed_base_url,
                    channel,
                    &current_version,
                    &target_key,
                    &APP_UPDATE_POLICY,
                )
                .await
            },
            |err| UpdaterError::Network(format!("pre-download update check failed: {err}")),
            move |controller, result, cx| {
                if cancel.load(Ordering::Acquire) {
                    controller.cancel_download = None;

                    controller.reset_cancelled_download_state();

                    cx.notify();

                    return;
                }

                let resolved_update = match result {
                    Ok(CheckOutcome::Available(latest)) => {
                        let latest = *latest;

                        controller.state.checked_at_ms = Some(now_ms());

                        if controller.available_update.as_ref() != Some(&latest) {
                            if let Some(old_archive) = controller.downloaded_archive.take() {
                                remove_stale_archive(old_archive, cx);
                            }

                            controller.state.release = Some(latest.release.clone());
                            controller.available_update = Some(latest.clone());

                            if let Some(progress) = controller.state.progress.as_mut() {
                                progress.total = latest.asset.size.unwrap_or(0) as f64;
                            }

                            cx.notify();
                        }

                        latest
                    }
                    Ok(CheckOutcome::UpToDate) => {
                        controller.cancel_download = None;
                        controller.state.checked_at_ms = Some(now_ms());

                        if let Some(old_archive) = controller.downloaded_archive.take() {
                            remove_stale_archive(old_archive, cx);
                        }

                        controller.available_update = None;
                        controller.state.release = None;
                        controller.state.progress = None;
                        controller.state.status = AppUpdateStatus::UpToDate;

                        controller.clear_error();

                        cx.notify();

                        return;
                    }
                    Err(UpdaterError::Cancelled) => {
                        controller.cancel_download = None;

                        controller.reset_cancelled_download_state();

                        cx.notify();

                        return;
                    }
                    Err(err) => {
                        warn!(
                            ?err,
                            cached_version = %update.release.version,
                            "pre-download manifest refresh failed; falling back to cached release"
                        );

                        update
                    }
                };

                controller.run_download_transfer(op_seq, resolved_update, cancel, cx);
            },
        );
    }

    fn run_download_transfer(
        &mut self,
        op_seq: u64,
        update: AvailableUpdate,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        self.in_flight_op = Some(InFlightOp::Download);

        let cancel_for_task = Arc::clone(&cancel);

        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<UpdateDownloadProgress>();

        self._progress_task = Some(cx.spawn(async move |this, cx| {
            let mut last_notified_at = Instant::now() - Duration::from_secs(1);
            let mut last_notified_percent: f64 = -1.0;

            while let Some(progress) = progress_rx.recv().await {
                let now = Instant::now();

                let should_notify = progress.percent >= 100.0
                    || (progress.percent - last_notified_percent).abs() >= 1.0
                    || now.duration_since(last_notified_at) >= Duration::from_millis(100);

                let updated = this
                    .update(cx, |controller, cx| {
                        if controller.active_op_seq != op_seq
                            || controller.state.status != AppUpdateStatus::Downloading
                        {
                            return false;
                        }

                        controller.state.progress = Some(progress);

                        if should_notify {
                            last_notified_at = now;
                            last_notified_percent = progress.percent;

                            cx.notify();
                        }

                        true
                    })
                    .unwrap_or(false);

                if !updated {
                    break;
                }
            }
        }));

        let feed_base_url = self.config.feed_base_url.clone();
        let channel = self.state.channel;
        let current_version = self.config.current_version.clone();
        let updates_dir = self.config.updates_dir.clone();

        self.spawn_op(
            op_seq,
            cx,
            async move {
                download_and_verify(
                    &feed_base_url,
                    channel,
                    &current_version,
                    &update,
                    &updates_dir,
                    &APP_UPDATE_POLICY,
                    cancel_for_task,
                    move |progress| {
                        let _ = progress_tx.send(progress);
                    },
                )
                .await
            },
            |err| UpdaterError::Network(format!("download task failed: {err}")),
            |controller, result, cx| {
                controller.cancel_download = None;
                controller._progress_task = None;

                match result {
                    Ok(outcome) => {
                        info!(
                            path = %outcome.archive_path.display(),
                            bytes = outcome.bytes,
                            "verified update archive downloaded"
                        );

                        if let Some(old_archive) =
                            controller.downloaded_archive.replace(outcome.archive_path)
                            && controller.downloaded_archive.as_ref() != Some(&old_archive)
                        {
                            remove_stale_archive(old_archive, cx);
                        }

                        controller.state.status = AppUpdateStatus::Downloaded;
                        controller.state.progress = None;

                        controller.clear_error();

                        controller.dismissed_card_key = None;
                    }
                    Err(UpdaterError::Cancelled) => {
                        controller.reset_cancelled_download_state();
                    }
                    Err(err) => {
                        warn!(?err, "update download failed");

                        controller.set_generic_error(err.to_string(), true, true);
                    }
                }

                cx.notify();
            },
        );
    }

    fn reset_cancelled_download_state(&mut self) {
        self.state.status = if self.available_update.is_some() {
            AppUpdateStatus::Available
        } else {
            AppUpdateStatus::Idle
        };

        self.state.progress = None;

        self.clear_error();
    }

    pub fn cancel_download(&mut self, cx: &mut Context<Self>) {
        if self.state.status != AppUpdateStatus::Downloading {
            return;
        }

        if let Some(flag) = self.cancel_download.take() {
            flag.store(true, Ordering::Release);
        }

        self.active_op_seq = self.active_op_seq.saturating_add(1);
        self.in_flight_op = None;
        self._op_task = None;
        self._progress_task = None;

        self.reset_cancelled_download_state();

        cx.notify();
    }

    /// Defers installation until all running conversations finish, or installs immediately if idle.
    pub fn schedule_install_when_idle(&mut self, cx: &mut Context<Self>) {
        if self.state.status != AppUpdateStatus::Downloaded
            || matches!(
                self.in_flight_op,
                Some(InFlightOp::InstallProbe | InFlightOp::Install)
            )
        {
            return;
        }

        if self.store.read(cx).busy_chat_count() == 0 {
            self.install_and_restart(cx);

            return;
        }

        // Cancel any in-flight silent background refresh so it cannot invalidate the downloaded
        // archive that the user just scheduled for automatic installation.
        self.cancel_silent_refresh_if_running();

        self.waiting_for_idle = true;
        self.dismissed_card_key = None;

        cx.notify();
    }

    pub fn cancel_waiting_for_idle(&mut self, cx: &mut Context<Self>) {
        if !self.waiting_for_idle {
            return;
        }

        self.waiting_for_idle = false;

        cx.notify();
    }

    /// Applies the downloaded package in place, launches the new binary, and quits the current app.
    pub fn install_and_restart(&mut self, cx: &mut Context<Self>) {
        if self.config.use_sparkle || !self.state.enabled {
            return;
        }

        if self.state.status != AppUpdateStatus::Downloaded
            || matches!(
                self.in_flight_op,
                Some(InFlightOp::InstallProbe | InFlightOp::Install)
            )
        {
            return;
        }

        let Some(archive_path) = self.downloaded_archive.clone() else {
            self.cancel_silent_refresh_if_running();
            self.set_generic_error("Downloaded update file is missing.", true, false);

            cx.notify();

            return;
        };

        let Some(install_dir) = self.config.install_dir.clone() else {
            self.cancel_silent_refresh_if_running();
            self.set_not_writable_error(cx);

            return;
        };

        self.active_op_seq = self.active_op_seq.saturating_add(1);
        self.in_flight_op = Some(InFlightOp::InstallProbe);

        let probe_seq = self.active_op_seq;
        let probe_install_dir = Some(install_dir.clone());
        let has_install_hook = self.config.install_hook.is_some();
        let staging_dir = self.config.updates_dir.join("staging");
        let install_hook = self.config.install_hook.clone();
        let quit_on_install = self.config.quit_on_install;
        let bridge = self.store.read(cx).runtime().clone();

        self._op_task = Some(cx.spawn(async move |this, cx| {
            let writable = cx
                .background_executor()
                .spawn(
                    async move { check_install_dir_writable(probe_install_dir, has_install_hook) },
                )
                .await;

            let op_seq = match this.update(cx, |controller, cx| {
                if controller.active_op_seq != probe_seq {
                    return None;
                }

                controller.in_flight_op = None;

                if !writable {
                    controller.set_not_writable_error(cx);

                    return None;
                }

                let op_seq =
                    controller.begin_op(AppUpdateStatus::Installing, InFlightOp::Install, true);

                cx.notify();

                Some(op_seq)
            }) {
                Ok(Some(seq)) => seq,
                _ => return,
            };

            // Wait for any synchronous observer flush (e.g. composer drafts flushed on `Installing`)
            // to commit to SQLite before launching the updated binary.
            bridge.flush_db().await;

            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(hook) = install_hook {
                        return hook(&archive_path, &install_dir);
                    }

                    run_platform_install(&archive_path, &staging_dir, &install_dir)
                })
                .await;

            let _ = this.update(cx, |controller, cx| {
                if controller.active_op_seq != op_seq {
                    return;
                }

                controller.in_flight_op = None;

                match result {
                    Ok(()) => {
                        info!("update applied successfully; exiting for relaunch");

                        if quit_on_install {
                            cx.quit();
                        }
                    }
                    Err(err) => {
                        warn!(?err, "update installation failed");

                        if err.is_not_writable() {
                            controller.set_not_writable_error(cx);
                        } else {
                            controller.set_generic_error(err.to_string(), true, true);

                            cx.notify();
                        }
                    }
                }
            });
        }));
    }

    fn handle_store_changed(&mut self, store: &Entity<AppState>, cx: &mut Context<Self>) {
        let (auto_check, channel, busy_count) = {
            let state = store.read(cx);
            let prefs = state.preferences();

            (
                prefs.auto_check_updates,
                prefs.update_channel,
                state.busy_chat_count(),
            )
        };

        let auto_changed = self.last_synced_auto_check != auto_check;
        let channel_changed = self.last_synced_channel != channel;

        if auto_changed || channel_changed {
            self.last_synced_auto_check = auto_check;
            self.last_synced_channel = channel;
            self.state.auto_check = auto_check;
            self.state.channel = channel;

            #[cfg(target_os = "macos")]
            if let Some(sparkle) = &self.sparkle {
                sparkle.set_settings(auto_check, channel);
            }

            if channel_changed && !self.config.use_sparkle {
                if let Some(flag) = self.cancel_download.take() {
                    flag.store(true, Ordering::Release);
                }

                self.active_op_seq = self.active_op_seq.saturating_add(1);
                self.in_flight_op = None;
                self._op_task = None;
                self._progress_task = None;
                self.available_update = None;

                if let Some(old_archive) = self.downloaded_archive.take() {
                    remove_stale_archive(old_archive, cx);
                }

                self.waiting_for_idle = false;
                self.error_kind = None;
                self.show_error_in_card = false;
                self.dismissed_card_key = None;
                self.state.release = None;
                self.state.progress = None;
                self.state.error_message = None;

                if self.state.enabled {
                    self.state.status = AppUpdateStatus::Idle;

                    if auto_check && self.config.auto_schedule {
                        self.check_for_updates(false, cx);
                    }
                }
            }

            cx.notify();
        }

        if self.waiting_for_idle
            && self.state.status == AppUpdateStatus::Downloaded
            && busy_count == 0
        {
            self.install_and_restart(cx);
        }
    }

    fn can_run_background_check(&self) -> bool {
        self.state.enabled
            && !self.config.use_sparkle
            && self.in_flight_op.is_none()
            && match self.state.status {
                AppUpdateStatus::Idle
                | AppUpdateStatus::UpToDate
                | AppUpdateStatus::Available
                | AppUpdateStatus::Error => true,
                AppUpdateStatus::Downloaded => !self.waiting_for_idle,
                AppUpdateStatus::Disabled
                | AppUpdateStatus::Checking
                | AppUpdateStatus::Downloading
                | AppUpdateStatus::Installing => false,
            }
    }

    fn set_not_writable_error(&mut self, cx: &mut Context<Self>) {
        let dir_hint = self
            .config
            .install_dir
            .as_ref()
            .map(|dir| dir.display().to_string())
            .unwrap_or_else(|| "installation folder".to_string());

        self.waiting_for_idle = false;
        self.state.status = AppUpdateStatus::Error;
        self.state.progress = None;

        self.state.error_message = Some(format!(
            "No write permission to {dir_hint}. Please download and replace manually."
        ));

        self.error_kind = Some(UpdateErrorKind::NotWritable);
        self.show_error_in_card = true;
        self.dismissed_card_key = None;

        cx.notify();
    }

    fn current_card_key(&self) -> Option<String> {
        let version = self
            .state
            .release
            .as_ref()
            .map(|release| release.version.as_str())
            .unwrap_or("unknown");

        match self.state.status {
            AppUpdateStatus::Available => Some(format!("available:{version}")),
            AppUpdateStatus::Downloading => Some(format!("downloading:{version}")),
            AppUpdateStatus::Downloaded if self.waiting_for_idle => {
                Some(format!("waiting:{version}"))
            }
            AppUpdateStatus::Downloaded => Some(format!("downloaded:{version}")),
            AppUpdateStatus::Installing => Some(format!("installing:{version}")),
            AppUpdateStatus::Error if self.show_error_in_card => {
                let kind = match self.error_kind {
                    Some(UpdateErrorKind::NotWritable) => "not-writable",
                    _ => "error",
                };

                Some(format!("{kind}:{version}"))
            }
            _ => None,
        }
    }
}

fn is_same_update_artifact(existing: &AvailableUpdate, incoming: &AvailableUpdate) -> bool {
    existing.release.version == incoming.release.version
        && existing.asset.sha256 == incoming.asset.sha256
}

fn remove_stale_archive(path: PathBuf, cx: &mut Context<UpdaterController>) {
    Tokio::spawn(cx, async move {
        if let Err(err) = tokio_fs::remove_file(&path).await
            && err.kind() != ErrorKind::NotFound
        {
            warn!(
                path = %path.display(),
                ?err,
                "failed to remove superseded update archive"
            );
        }
    })
    .detach();
}

fn check_install_dir_writable(install_dir: Option<PathBuf>, has_install_hook: bool) -> bool {
    if has_install_hook {
        return install_dir.as_deref().is_some_and(is_install_dir_writable);
    }

    #[cfg(target_os = "linux")]
    {
        return current_appimage_path()
            .and_then(|path| path.parent().map(is_install_dir_writable))
            .unwrap_or(false);
    }

    #[cfg(not(target_os = "linux"))]
    {
        install_dir.as_deref().is_some_and(is_install_dir_writable)
    }
}

fn run_platform_install(
    archive_path: &Path,
    staging_dir: &Path,
    install_dir: &Path,
) -> Result<(), InstallError> {
    #[cfg(windows)]
    {
        windows_install_and_relaunch(
            archive_path,
            staging_dir,
            install_dir,
            &APP_WINDOWS_PACKAGE_LAYOUT,
            APP_UPDATE_POLICY.await_exit_flag,
        )
    }

    #[cfg(target_os = "linux")]
    {
        let _ = (staging_dir, install_dir);

        linux_install_and_relaunch(archive_path)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (archive_path, staging_dir);

        Err(InstallError::NotWritable {
            install_dir: install_dir.to_path_buf(),
        })
    }
}
