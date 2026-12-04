use crate::platform::macos::hotkey;
use block2::RcBlock;
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSApplicationActivationOptions, NSModalPanelRunLoopMode, NSRunningApplication,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSRunLoop, NSString, NSTimer};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

pub(super) fn capture_shortcut(mtm: MainThreadMarker, title: &str) -> anyhow::Result<Option<String>> {
    let (capture, rx) = hotkey::capture()?;
    let app = NSApplication::sharedApplication(mtm);
    NSRunningApplication::currentApplication().activateWithOptions(NSApplicationActivationOptions::empty());
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(ns_string!("Press a key or shortcut, then release all keys."));
    let cancel = alert.addButtonWithTitle(ns_string!("Cancel"));
    cancel.setKeyEquivalent(ns_string!("\u{1b}"));
    let result = Rc::new(RefCell::new(None));
    let output = result.clone();
    let app_for_timer = app.clone();
    let started = Instant::now();
    let active = capture.active.clone();
    let window = alert.window();
    let action = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        let focused = app_for_timer.isActive() && window.isKeyWindow();
        active.store(focused, Ordering::Release);
        match rx.try_recv() {
            Ok(key) if focused => {
                *output.borrow_mut() = Some(Ok(key));
                app_for_timer.stopModal();
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) if started.elapsed() < Duration::from_secs(12) => {}
            Err(_) => {
                *output.borrow_mut() = Some(Err(anyhow::anyhow!(
                    "No shortcut captured. Try again with the Capcom dialog active."
                )));
                app_for_timer.stopModal();
            }
        }
    });
    // AppKit drives the callback on the main thread while the alert is modal.
    let timer = unsafe { NSTimer::timerWithTimeInterval_repeats_block(0.05, true, &action) };
    unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSModalPanelRunLoopMode) };
    alert.runModal();
    timer.invalidate();
    capture.active.store(false, Ordering::Release);
    let Some(key) = result.borrow_mut().take() else { return Ok(None) };
    let key = key?;

    let confirm = NSAlert::new(mtm);
    confirm.setMessageText(&NSString::from_str(&format!("Use {key} for dictation?")));
    confirm.addButtonWithTitle(ns_string!("Save Shortcut"));
    confirm
        .addButtonWithTitle(ns_string!("Cancel"))
        .setKeyEquivalent(ns_string!("\u{1b}"));
    let confirmed = confirm.runModal() == NSAlertFirstButtonReturn;
    drop(capture);
    Ok(confirmed.then_some(key))
}
