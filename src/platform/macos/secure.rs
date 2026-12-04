//! macOS permission probes and explicit user-initiated requests.

use objc2_core_foundation::{kCFBooleanTrue, CFBoolean, CFDictionary, CFString};
use objc2_core_graphics::{CGPreflightListenEventAccess, CGRequestListenEventAccess};
use objc2_foundation::MainThreadMarker;

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: &CFDictionary<CFString, CFBoolean>) -> u8;
    static kAXTrustedCheckOptionPrompt: &'static CFString;
}

/// True when some process has enabled Secure Event Input (password field, secure keyboard entry).
pub fn secure_input_enabled() -> bool {
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// Accessibility ("trusted") for this process; required to post Cmd+V and to run the event tap.
pub fn accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Input Monitoring for this process, without triggering the system prompt.
pub fn input_monitoring_granted() -> bool {
    CGPreflightListenEventAccess()
}

/// Prompting is asynchronous. Read the probes again to learn the current process status.
pub(super) fn request_accessibility(_mtm: MainThreadMarker) {
    // SAFETY: the option key and CFBoolean are framework-owned constants. The dictionary
    // retains them and lives through the call.
    unsafe {
        if let Some(yes) = kCFBooleanTrue {
            let options = CFDictionary::from_slices(&[kAXTrustedCheckOptionPrompt], &[yes]);
            AXIsProcessTrustedWithOptions(&options);
        }
    }
}

pub(super) fn request_input_monitoring(_mtm: MainThreadMarker) {
    // The return value is the current grant, not the outcome of a future Settings change.
    CGRequestListenEventAccess();
}
