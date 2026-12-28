//! Desktop auto-update controller coordinating platform engines (`Sparkle` on macOS and the
//! JSON/zip updater on Windows/Linux), background check scheduling, and restart-when-idle state.

use std::env;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{AppContext, Context, Entity, Subscription, Task};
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
use crate::app_identity::{
    APP_UPDATE_POLICY, APP_VERSION, GITHUB_RELEASES_URL, is_dev_build_version,
};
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
pub enum UpdateErrorType {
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
        let is_dev_build = is_dev_build_version(APP_VERSION);

        Self {
            feed_base_url: resolve_feed_base_url(&APP_UPDATE_POLICY),
            current_version: APP_VERSION.to_string(),
            target_key: current_target_key().to_string(),
            updates_dir,
            install_dir: current_install_dir(),
            use_sparkle: cfg!(target_os = "macos") && !cfg!(test) && !is_dev_build,
            auto_schedule: !cfg!(test) && !is_dev_build,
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
    error_type: Option<UpdateErrorType>,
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

        let is_dev_build = is_dev_build_version(&config.current_version);

        #[cfg(target_os = "macos")]
        let (sparkle, enabled, disabled_reason) = if is_dev_build {
            (None, false, None)
        } else if config.use_sparkle {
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
        let (enabled, disabled_reason) = (!is_dev_build, None);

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
            error_type: None,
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
    pub fn error_type(&self) -> Option<UpdateErrorType> {
        self.error_type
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
        self.error_type == Some(UpdateErrorType::NotWritable)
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
        self.error_type = None;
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
        self.error_type = Some(UpdateErrorType::Generic);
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
                .background_spawn(async move {
                    check_install_dir_writable(install_dir, has_install_hook)
                })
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
                .background_spawn(async move {
                    check_install_dir_writable(probe_install_dir, has_install_hook)
                })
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
                .background_spawn(async move {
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
                self.error_type = None;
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
        self.error_type = Some(UpdateErrorType::NotWritable);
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
                let kind = match self.error_type {
                    Some(UpdateErrorType::NotWritable) => "not-writable",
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

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    #[cfg(windows)]
    use std::fs::File;
    #[cfg(windows)]
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc as std_mpsc};
    use std::time::Duration;

    use gpui::{App, AppContext, Entity, TestAppContext, WindowAppearance};
    use gpui_tokio::Tokio;
    use nmd_protocol::chat::ChatPhase;
    use parking_lot::Mutex;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::sleep;
    #[cfg(windows)]
    use zip::ZipWriter;
    #[cfg(windows)]
    use zip::write::SimpleFileOptions;

    use super::{
        AppUpdateStatus, PRE_DOWNLOAD_REFRESH_MAX_AGE, UpdaterController, UpdaterRuntimeConfig,
    };
    #[cfg(windows)]
    use crate::app_identity::WINDOWS_EXECUTABLE_NAME;
    use crate::app_runtime::{AppRuntime, now_ms};
    use crate::app_state::AppState;
    use crate::views::test_support::init_test_app;

    pub(crate) fn test_updater_config(
        updates_dir: PathBuf,
        install_dir: PathBuf,
        feed_url: impl Into<String>,
    ) -> UpdaterRuntimeConfig {
        UpdaterRuntimeConfig {
            feed_base_url: feed_url.into(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir,
            install_dir: Some(install_dir),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        }
    }

    pub(crate) fn build_mock_update_zip(exe_bytes: &[u8]) -> Vec<u8> {
        #[cfg(windows)]
        {
            let dir = TempDir::new().expect("temp zip dir");
            let zip_path = dir.path().join("mock-release.zip");
            let file = File::create(&zip_path).expect("create zip");
            let mut writer = ZipWriter::new(file);
            writer
                .start_file(WINDOWS_EXECUTABLE_NAME, SimpleFileOptions::default())
                .expect("start zip entry");
            writer.write_all(exe_bytes).expect("write exe bytes");
            writer.finish().expect("finish zip");

            fs::read(&zip_path).expect("read zip bytes")
        }

        #[cfg(not(windows))]
        {
            exe_bytes.to_vec()
        }
    }

    pub(crate) struct DynamicMockUpdateFeedState {
        pub(crate) manifest_version: Option<String>,
        pub(crate) releases: BTreeMap<String, Vec<u8>>,
        pub(crate) manifest_requests: usize,
        pub(crate) download_requests: Vec<String>,
    }

    pub(crate) fn spawn_dynamic_mock_update_feed_server(
        initial_version: &str,
        releases: Vec<(&str, Vec<u8>)>,
        app: &App,
    ) -> (String, Arc<Mutex<DynamicMockUpdateFeedState>>) {
        let release_map = releases
            .into_iter()
            .map(|(version, bytes)| (version.to_string(), bytes))
            .collect::<BTreeMap<_, _>>();

        let state = Arc::new(Mutex::new(DynamicMockUpdateFeedState {
            manifest_version: Some(initial_version.to_string()),
            releases: release_map,
            manifest_requests: 0,
            download_requests: Vec::new(),
        }));
        let server_state = Arc::clone(&state);
        let (tx, rx) = std_mpsc::channel::<String>();

        Tokio::spawn(app, async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind dynamic mock update server");
            let addr = listener.local_addr().expect("local addr");
            let base_url = format!("http://{addr}");

            let _ = tx.send(base_url.clone());

            for _ in 0..64 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };

                let base_url = base_url.clone();
                let server_state = Arc::clone(&server_state);

                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];

                    let Ok(read) = stream.read(&mut buf).await else {
                        return;
                    };

                    let req = String::from_utf8_lossy(&buf[..read]);

                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");

                    if path == "/v3/stable.json" || path == "/v3/nightly.json" {
                        let manifest_body = {
                            let mut guard = server_state.lock();
                            guard.manifest_requests += 1;

                            guard.manifest_version.clone().map(|version| {
                                let payload = guard
                                    .releases
                                    .get(&version)
                                    .cloned()
                                    .unwrap_or_else(|| build_mock_update_zip(b"placeholder"));
                                let sha256 = hex::encode(Sha256::digest(&payload));

                                format!(
                                    r#"{{
                                        "version": "{version}",
                                        "tag": "v{version}",
                                        "releaseDate": "2026-05-01T12:00:00Z",
                                        "releaseNotes": "Release {version}",
                                        "targets": {{
                                            "windows-x86_64": {{
                                                "url": "{base_url}/NiuMaDev-{version}.zip",
                                                "sha256": "{sha256}",
                                                "size": {}
                                            }}
                                        }}
                                    }}"#,
                                    payload.len()
                                )
                            })
                        };

                        if let Some(body) = manifest_body {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(body.as_bytes()).await;
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    } else if let Some(version) = path
                        .strip_prefix("/NiuMaDev-")
                        .and_then(|rest| rest.strip_suffix(".zip"))
                    {
                        let payload = {
                            let mut guard = server_state.lock();
                            guard.download_requests.push(path.to_string());
                            guard.releases.get(version).cloned()
                        };

                        if let Some(payload) = payload {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(&payload).await;
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }

                    let _ = stream.shutdown().await;
                });
            }
        })
        .detach();

        let base_url = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("dynamic mock update server URL");

        (base_url, state)
    }

    async fn pump_until_app(
        cx: &mut TestAppContext,
        mut predicate: impl FnMut(&mut TestAppContext) -> bool,
    ) -> bool {
        for _ in 0..120 {
            cx.run_until_parked();

            if predicate(cx) {
                return true;
            }

            let tick = cx.update(|app| {
                Tokio::spawn(app, async {
                    sleep(Duration::from_millis(12)).await;
                })
            });
            let _ = tick.await;
        }

        cx.run_until_parked();

        predicate(cx)
    }

    struct UpdaterTestRig {
        temp_dir: TempDir,
        store: Entity<AppState>,
        updater: Entity<UpdaterController>,
        config: UpdaterRuntimeConfig,
        server_state: Arc<Mutex<DynamicMockUpdateFeedState>>,
    }

    impl UpdaterTestRig {
        fn new(
            initial_version: &str,
            releases: Vec<(&str, &[u8])>,
            cx: &mut TestAppContext,
        ) -> Self {
            init_test_app(cx);
            let temp_dir = TempDir::new().expect("updater temp dir");
            let install_dir = temp_dir.path().join("install");
            let updates_dir = temp_dir.path().join("updates");
            fs::create_dir_all(&install_dir).expect("create install dir");

            let runtime =
                AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk runtime");
            let hydrated = runtime.hydrate_initial_state().expect("hydrate state");

            let release_zips = releases
                .into_iter()
                .map(|(ver, bytes)| (ver, build_mock_update_zip(bytes)))
                .collect();

            let (store, updater, config, server_state) = cx.update(|app| {
                let (feed_base_url, server_state) =
                    spawn_dynamic_mock_update_feed_server(initial_version, release_zips, app);
                let config = test_updater_config(updates_dir, install_dir, feed_base_url);
                let store = app.new(|cx| {
                    AppState::hydrate(runtime.clone(), hydrated, WindowAppearance::Light, cx)
                });
                let updater = app.new(|cx| {
                    UpdaterController::new_with_config(store.clone(), config.clone(), cx)
                });

                (store, updater, config, server_state)
            });

            Self {
                temp_dir,
                store,
                updater,
                config,
                server_state,
            }
        }

        async fn wait_status(&self, cx: &mut TestAppContext, expected: AppUpdateStatus) {
            let updater = self.updater.clone();

            assert!(
                pump_until_app(cx, |cx| {
                    updater.read_with(cx, |c, _| c.state().status) == expected
                })
                .await,
                "expected updater status to reach {expected:?}"
            );
        }

        async fn reset_and_check_available(&self, cx: &mut TestAppContext) {
            let store = self.store.clone();
            let config = self.config.clone();
            self.updater.update(cx, |controller, cx| {
                *controller = UpdaterController::new_with_config(store, config, cx);
                controller.check_for_updates(true, cx);
            });
            self.wait_status(cx, AppUpdateStatus::Available).await;
        }

        fn release_version(&self, cx: &mut TestAppContext) -> Option<String> {
            self.updater.read_with(cx, |c, _| {
                c.state().release.as_ref().map(|r| r.version.clone())
            })
        }
    }

    fn stale_checked_at_ms() -> u64 {
        now_ms()
            .saturating_sub(u64::try_from(PRE_DOWNLOAD_REFRESH_MAX_AGE.as_millis()).unwrap_or(0))
            .saturating_sub(1_000)
    }

    #[gpui::test]
    async fn updater_silent_background_refresh_updates_available_and_downloaded_states(
        cx: &mut TestAppContext,
    ) {
        let rig = UpdaterTestRig::new(
            "3.0.1",
            vec![
                ("3.0.1", b"exe-3-0-1"),
                ("3.0.2", b"exe-3-0-2"),
                ("3.0.3", b"exe-3-0-3"),
            ],
            cx,
        );
        let workspace_dir = rig.temp_dir.path().join("workspace");
        fs::create_dir_all(&workspace_dir).expect("create workspace dir");

        rig.updater
            .update(cx, |c, cx| c.check_for_updates(true, cx));
        rig.wait_status(cx, AppUpdateStatus::Available).await;
        assert_eq!(rig.release_version(cx).as_deref(), Some("3.0.1"));

        // Dismiss the 3.0.1 floating card; silent refresh failures must preserve Available state
        // without entering Error, changing checked_at_ms, or waking observers.
        rig.updater.update(cx, |c, cx| c.dismiss_floating_card(cx));
        assert!(
            !rig.updater
                .read_with(cx, |c, _| c.should_show_floating_card())
        );
        let checked_before_error = rig.updater.read_with(cx, |c, _| c.state().checked_at_ms);
        let notify_count = Arc::new(AtomicUsize::new(0));
        let notify_counter = Arc::clone(&notify_count);
        let updater = rig.updater.clone();

        let _observer = cx.update(|app| {
            app.observe(&updater, move |_entity, _cx| {
                notify_counter.fetch_add(1, Ordering::SeqCst);
            })
        });

        rig.server_state.lock().manifest_version = None;
        assert!(
            rig.updater
                .read_with(cx, |c, _| c.can_run_background_check_for_test())
        );

        rig.updater
            .update(cx, |c, cx| c.trigger_background_check_for_test(cx));
        assert!(pump_until_app(cx, |_| rig.server_state.lock().manifest_requests >= 2).await);
        assert!(
            pump_until_app(cx, |cx| {
                rig.updater
                    .read_with(cx, |c, _| c.can_run_background_check_for_test())
            })
            .await
        );

        assert_eq!(
            rig.updater.read_with(cx, |c, _| c.state().status),
            AppUpdateStatus::Available
        );
        assert_eq!(rig.release_version(cx).as_deref(), Some("3.0.1"));
        assert_eq!(
            rig.updater.read_with(cx, |c, _| c.state().checked_at_ms),
            checked_before_error
        );
        assert_eq!(notify_count.load(Ordering::SeqCst), 0);

        // Publishing 3.0.2 updates the cached release in-place and re-shows the floating card.
        rig.server_state.lock().manifest_version = Some("3.0.2".to_string());
        rig.updater
            .update(cx, |c, cx| c.trigger_background_check_for_test(cx));

        // Silent refresh must not flash status back to Checking while the request is in flight.
        assert_eq!(
            rig.updater.read_with(cx, |c, _| c.state().status),
            AppUpdateStatus::Available
        );

        assert!(pump_until_app(cx, |cx| rig.release_version(cx).as_deref() == Some("3.0.2")).await);
        assert_eq!(
            rig.updater.read_with(cx, |c, _| c.state().status),
            AppUpdateStatus::Available
        );
        assert!(
            rig.updater
                .read_with(cx, |c, _| c.should_show_floating_card())
        );

        // A subsequent silent refresh returning the same 3.0.2 release must emit zero redraws.
        let notifies_before_noop = notify_count.load(Ordering::SeqCst);
        let requests_before_noop = rig.server_state.lock().manifest_requests;

        rig.updater
            .update(cx, |c, cx| c.trigger_background_check_for_test(cx));

        assert!(
            pump_until_app(cx, |_| {
                rig.server_state.lock().manifest_requests > requests_before_noop
            })
            .await
        );
        assert!(
            pump_until_app(cx, |cx| {
                rig.updater
                    .read_with(cx, |c, _| c.can_run_background_check_for_test())
            })
            .await
        );
        assert_eq!(notify_count.load(Ordering::SeqCst), notifies_before_noop);

        // Download 3.0.2 to reach Downloaded state.
        rig.updater.update(cx, |c, cx| c.download_update(cx));
        rig.wait_status(cx, AppUpdateStatus::Downloaded).await;
        let archive_302 = rig
            .updater
            .read_with(cx, |c, _| c.downloaded_archive_path_for_test())
            .expect("downloaded 3.0.2 archive path");
        assert!(archive_302.is_file());

        // While waiting_for_idle is armed for a busy chat, background refresh must be suppressed.
        let chat_id = rig.store.update(cx, |store, cx| {
            let ws = store
                .add_workspace(
                    workspace_dir.to_string_lossy().into_owned(),
                    Some("Demo".to_string()),
                    cx,
                )
                .expect("add workspace");

            let chat = store
                .create_chat(Some(ws.id), None, None, cx)
                .expect("create chat");
            store.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);

            chat.chat_id
        });

        rig.updater
            .update(cx, |c, cx| c.schedule_install_when_idle(cx));
        assert!(rig.updater.read_with(cx, |c, _| c.waiting_for_idle()));
        assert!(
            !rig.updater
                .read_with(cx, |c, _| c.can_run_background_check_for_test())
        );

        // Once waiting_for_idle is cancelled, a newer 3.0.3 release supersedes the downloaded 3.0.2
        // package and deletes the stale archive asynchronously.
        rig.updater
            .update(cx, |c, cx| c.cancel_waiting_for_idle(cx));
        rig.store.update(cx, |store, cx| {
            store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
        });
        assert!(
            rig.updater
                .read_with(cx, |c, _| c.can_run_background_check_for_test())
        );

        rig.server_state.lock().manifest_version = Some("3.0.3".to_string());
        rig.updater
            .update(cx, |c, cx| c.trigger_background_check_for_test(cx));

        assert!(
            pump_until_app(cx, |cx| {
                rig.updater.read_with(cx, |c, _| {
                    c.state().status == AppUpdateStatus::Available
                        && c.state()
                            .release
                            .as_ref()
                            .is_some_and(|r| r.version == "3.0.3")
                })
            })
            .await
        );
        assert!(
            rig.updater
                .read_with(cx, |c, _| c.downloaded_archive_path_for_test())
                .is_none()
        );
        assert!(pump_until_app(cx, |_| !archive_302.exists()).await);
        assert!(!archive_302.exists());
    }

    #[gpui::test]
    async fn updater_download_refreshes_stale_manifest_and_skips_when_fresh(
        cx: &mut TestAppContext,
    ) {
        let rig = UpdaterTestRig::new(
            "3.0.1",
            vec![("3.0.1", b"exe-3-0-1"), ("3.0.2", b"exe-3-0-2")],
            cx,
        );

        // Case 1: Fresh manifest (< 5 min) skips redundant manifest re-fetch before download.
        rig.reset_and_check_available(cx).await;
        assert_eq!(rig.server_state.lock().manifest_requests, 1);
        rig.server_state.lock().manifest_version = Some("3.0.2".to_string());
        rig.updater.update(cx, |c, cx| c.download_update(cx));
        rig.wait_status(cx, AppUpdateStatus::Downloaded).await;

        assert_eq!(rig.server_state.lock().manifest_requests, 1);
        assert_eq!(rig.release_version(cx).as_deref(), Some("3.0.1"));
        assert_eq!(
            rig.server_state.lock().download_requests,
            vec!["/NiuMaDev-3.0.1.zip".to_string()]
        );

        // Case 2: Stale manifest (>= 5 min) refreshes first and downloads the newer 3.0.2 directly.
        {
            let mut guard = rig.server_state.lock();
            guard.manifest_version = Some("3.0.1".to_string());
            guard.download_requests.clear();
        }

        rig.reset_and_check_available(cx).await;
        rig.server_state.lock().manifest_version = Some("3.0.2".to_string());
        let stale_ms = stale_checked_at_ms();
        rig.updater.update(cx, |c, cx| {
            c.set_checked_at_ms_for_test(Some(stale_ms));
            c.download_update(cx);
        });
        rig.wait_status(cx, AppUpdateStatus::Downloaded).await;

        assert_eq!(rig.server_state.lock().manifest_requests, 3);
        assert_eq!(rig.release_version(cx).as_deref(), Some("3.0.2"));
        assert_eq!(
            rig.server_state.lock().download_requests,
            vec!["/NiuMaDev-3.0.2.zip".to_string()]
        );
    }

    #[gpui::test]
    async fn updater_download_precheck_falls_back_on_error_and_stops_on_retracted_release(
        cx: &mut TestAppContext,
    ) {
        let rig = UpdaterTestRig::new("3.0.1", vec![("3.0.1", b"exe-3-0-1")], cx);
        let stale_ms = stale_checked_at_ms();

        // Case 1: Pre-download manifest check fails with HTTP 500 -> falls back to cached 3.0.1.
        rig.reset_and_check_available(cx).await;
        rig.server_state.lock().manifest_version = None;
        rig.updater.update(cx, |c, cx| {
            c.set_checked_at_ms_for_test(Some(stale_ms));
            c.download_update(cx);
        });
        rig.wait_status(cx, AppUpdateStatus::Downloaded).await;

        assert_eq!(rig.release_version(cx).as_deref(), Some("3.0.1"));
        assert_eq!(
            rig.server_state.lock().download_requests,
            vec!["/NiuMaDev-3.0.1.zip".to_string()]
        );

        // Case 2: Pre-download manifest check finds feed reverted to current version (UpToDate) ->
        // aborts download and transitions cleanly to UpToDate.
        {
            let mut guard = rig.server_state.lock();
            guard.manifest_version = Some("3.0.1".to_string());
            guard.download_requests.clear();
        }

        rig.reset_and_check_available(cx).await;
        rig.server_state.lock().manifest_version = Some("3.0.0-alpha.0".to_string());
        rig.updater.update(cx, |c, cx| {
            c.set_checked_at_ms_for_test(Some(stale_ms));
            c.download_update(cx);
        });
        rig.wait_status(cx, AppUpdateStatus::UpToDate).await;

        assert!(
            rig.updater
                .read_with(cx, |c, _| c.state().release.clone())
                .is_none()
        );
        assert!(rig.server_state.lock().download_requests.is_empty());
    }

    #[gpui::test]
    async fn dev_build_version_disables_manual_and_background_update_checks(
        cx: &mut TestAppContext,
    ) {
        let rig = UpdaterTestRig::new("3.0.1", vec![("3.0.1", b"exe-3-0-1")], cx);
        let mut dev_config = rig.config.clone();
        dev_config.current_version = "0.1.0".to_string();
        dev_config.auto_schedule = true;

        let store = rig.store.clone();
        rig.updater.update(cx, |controller, cx| {
            *controller = UpdaterController::new_with_config(store, dev_config, cx);
        });

        let (status, enabled, can_trigger, can_background) =
            rig.updater.read_with(cx, |controller, _| {
                (
                    controller.state().status,
                    controller.state().enabled,
                    controller.can_trigger_check(),
                    controller.can_run_background_check_for_test(),
                )
            });

        assert_eq!(status, AppUpdateStatus::Disabled);
        assert!(!enabled);
        assert!(!can_trigger);
        assert!(!can_background);

        rig.updater.update(cx, |controller, cx| {
            controller.check_for_updates(true, cx);
            controller.trigger_background_check_for_test(cx);
        });

        assert_eq!(
            rig.updater.read_with(cx, |c, _| c.state().status),
            AppUpdateStatus::Disabled
        );
        assert_eq!(rig.server_state.lock().manifest_requests, 0);
    }
}
