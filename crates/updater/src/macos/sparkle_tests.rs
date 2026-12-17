//! Objective-C selector dispatch tests for `NmdSparkleUpdaterDelegate`.

use std::ptr;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, msg_send};
use objc2_foundation::{NSSet, NSString, ns_string};

use crate::macos::sparkle::{Channel, UpdaterDelegate};

fn ask_for_channels(delegate: &UpdaterDelegate) -> Retained<NSSet<NSString>> {
    unsafe { msg_send![delegate, allowedChannelsForUpdater: ptr::null_mut::<AnyObject>()] }
}

#[test]
fn changing_the_channel_is_visible_to_the_next_check() {
    let delegate = UpdaterDelegate::new(Channel::Stable);

    assert!(ask_for_channels(&delegate).is_empty());

    delegate.ivars().swap_channel(Channel::Nightly);

    assert!(ask_for_channels(&delegate).containsObject(ns_string!("nightly")));
}
