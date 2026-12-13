//! Objective-C bridge to the pinned `Sparkle.framework` (`SPUUpdater` + `SPUStandardUserDriver`).
//!
//! Linking the Objective-C class symbols directly ensures the linker records `Sparkle.framework`
//! as a load dependency. Using `SPUUpdater` directly avoids `SPUStandardUpdaterController`'s
//! modal configuration alert in unpackaged development builds that lack `SUFeedURL`.

#[cfg(test)]
#[path = "sparkle_tests.rs"]
mod sparkle_tests;

use std::error::Error;
use std::sync::atomic::{AtomicU8, Ordering};
use std::{fmt, ptr};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, define_class, msg_send};
use objc2_foundation::{NSBundle, NSError, NSSet, NSString, ns_string};

/// Release channel reported to Sparkle via `allowedChannelsForUpdater:`.
///
/// Sparkle always evaluates the default (unnamed) channel alongside any extra channels returned
/// here, so nightly users also receive newer stable releases automatically.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Channel {
    #[default]
    Stable = 0,
    Nightly = 1,
}

impl Channel {
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Nightly,
            _ => Self::Stable,
        }
    }
}

fn allowed_channels(channel: Channel) -> Retained<NSSet<NSString>> {
    match channel {
        Channel::Stable => NSSet::new(),
        Channel::Nightly => NSSet::from_retained_slice(&[NSString::from_str("nightly")]),
    }
}

struct DelegateState {
    channel: AtomicU8,
}

impl DelegateState {
    fn load_channel(&self) -> Channel {
        Channel::from_u8(self.channel.load(Ordering::Acquire))
    }

    pub(super) fn swap_channel(&self, channel: Channel) -> Channel {
        Channel::from_u8(self.channel.swap(channel as u8, Ordering::AcqRel))
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NmtSparkleUpdaterDelegate"]
    #[ivars = DelegateState]
    struct UpdaterDelegate;

    impl UpdaterDelegate {
        #[unsafe(method_id(allowedChannelsForUpdater:))]
        fn allowed_channels_for_updater(
            &self,
            _updater: *mut AnyObject,
        ) -> Retained<NSSet<NSString>> {
            allowed_channels(self.ivars().load_channel())
        }
    }
);

unsafe impl NSObjectProtocol for UpdaterDelegate {}

impl UpdaterDelegate {
    fn new(channel: Channel) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateState {
            channel: AtomicU8::new(channel as u8),
        });

        unsafe { msg_send![super(this), init] }
    }
}

/// Reasons Sparkle did not start for this process.
#[derive(Debug)]
pub enum StartError {
    NotMainThread,
    NoFeedConfigured,
    InitFailed(&'static str),
    Refused(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotMainThread => write!(f, "the updater can only start on the main thread"),
            Self::NoFeedConfigured => write!(f, "this build names no update feed"),
            Self::InitFailed(name) => write!(f, "{name} could not be created"),
            Self::Refused(reason) => write!(f, "Sparkle did not start: {reason}"),
        }
    }
}

impl Error for StartError {}

/// Live Sparkle updater handle retained on the main thread.
pub(super) struct Updater {
    updater: Retained<AnyObject>,
    _user_driver: Retained<AnyObject>,
    delegate: Retained<UpdaterDelegate>,
}

impl Updater {
    pub(super) fn start(channel: Channel) -> Result<Self, StartError> {
        MainThreadMarker::new().ok_or(StartError::NotMainThread)?;

        let bundle = NSBundle::mainBundle();

        if bundle
            .objectForInfoDictionaryKey(ns_string!("SUFeedURL"))
            .is_none()
        {
            return Err(StartError::NoFeedConfigured);
        }

        let user_driver = standard_user_driver(&bundle)?;
        let delegate = UpdaterDelegate::new(channel);
        let updater = updater_for(&bundle, &user_driver, &delegate)?;

        start_updater(&updater)?;

        Ok(Self {
            updater,
            _user_driver: user_driver,
            delegate,
        })
    }

    pub(super) fn set_channel(&self, channel: Channel) {
        if self.delegate.ivars().swap_channel(channel) == channel {
            return;
        }

        unsafe { msg_send![&*self.updater, resetUpdateCycle] }
    }

    pub(super) fn check_for_updates(&self) {
        unsafe { msg_send![&*self.updater, checkForUpdates] }
    }

    pub(super) fn can_check_for_updates(&self) -> bool {
        unsafe { msg_send![&*self.updater, canCheckForUpdates] }
    }

    pub(super) fn set_automatic_checks(&self, enabled: bool) {
        unsafe { msg_send![&*self.updater, setAutomaticallyChecksForUpdates: enabled] }
    }
}

unsafe extern "C" {
    #[link_name = "OBJC_CLASS_$_SPUStandardUserDriver"]
    static SPU_STANDARD_USER_DRIVER: AnyClass;

    #[link_name = "OBJC_CLASS_$_SPUUpdater"]
    static SPU_UPDATER: AnyClass;
}

fn standard_user_driver(bundle: &NSBundle) -> Result<Retained<AnyObject>, StartError> {
    let driver: *mut AnyObject = unsafe {
        let allocated: *mut AnyObject = msg_send![&SPU_STANDARD_USER_DRIVER, alloc];

        msg_send![allocated, initWithHostBundle: bundle, delegate: ptr::null::<AnyObject>()]
    };

    unsafe { Retained::from_raw(driver) }.ok_or(StartError::InitFailed("SPUStandardUserDriver"))
}

fn updater_for(
    bundle: &NSBundle,
    user_driver: &AnyObject,
    delegate: &UpdaterDelegate,
) -> Result<Retained<AnyObject>, StartError> {
    let updater: *mut AnyObject = unsafe {
        let allocated: *mut AnyObject = msg_send![&SPU_UPDATER, alloc];

        msg_send![
            allocated,
            initWithHostBundle: bundle,
            applicationBundle: bundle,
            userDriver: user_driver,
            delegate: delegate,
        ]
    };

    unsafe { Retained::from_raw(updater) }.ok_or(StartError::InitFailed("SPUUpdater"))
}

fn start_updater(updater: &AnyObject) -> Result<(), StartError> {
    autoreleasepool(|pool| {
        let mut error: *mut NSError = ptr::null_mut();

        let started: bool = unsafe { msg_send![updater, startUpdater: &mut error] };

        if started {
            return Ok(());
        }

        let reason = match unsafe { error.as_ref() } {
            Some(error) => unsafe { error.localizedDescription().to_str(pool).to_owned() },
            None => "no reason given".to_owned(),
        };

        Err(StartError::Refused(reason))
    })
}
