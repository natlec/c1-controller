//! The text the application shows.
//!
//! To reword or translate the application, edit this file. Text that stands
//! alone is a constant. Text with a value inside it is a function that takes
//! the value, so the wording and the word order stay here too.
//!
//! An underscore in a button or menu label marks the letter that activates
//! it from the keyboard.
//!
//! Not in this file: the launcher entry and the software-centre description
//! (`data/`), and the technical cause appended to some errors, which comes
//! from the code that failed or from the system.

use std::fmt::Display;
use std::path::Path;

/// The application's name, as shown in the title bar and the About dialog.
pub const APP_NAME: &str = "C1 Controller";
/// One line on what the application is, for the About dialog.
pub const APP_SUMMARY: &str = "Controls for the Opal C1 webcam.";

/// The names cameras are listed under.
pub mod camera {
    pub const OPAL_C1: &str = "Opal C1";
    pub const DEMO: &str = "Demo Camera";
}

/// The window's header bar and menu.
pub mod window {
    pub const CAMERA_LIST_TOOLTIP: &str = "Camera";
    pub const MENU_TOOLTIP: &str = "Main Menu";
    pub const MENU_RESET: &str = "_Reset to Defaults";
    pub const MENU_RESCAN: &str = "Re_scan Cameras";
    pub const MENU_ABOUT: &str = "_About C1 Controller";
    pub const MENU_QUIT: &str = "_Quit";

    /// The page shown while no camera is connected.
    pub const NO_CAMERA_TITLE: &str = "No camera found";
    pub const NO_CAMERA_DESCRIPTION: &str = "Connect your Opal C1 webcam";
    pub const NO_CAMERA_RETRY: &str = "Try again";
}

/// The preview and the settings that belong to it.
pub mod preview {
    use super::Display;

    pub const GROUP: &str = "Video";
    pub const RESOLUTION: &str = "Resolution";
    pub const RESOLUTION_SUBTITLE: &str =
        "For preview only, other apps may modify resolution.";
    pub const SWITCH: &str = "Preview";
    pub const SWITCH_SUBTITLE: &str =
        "Other apps cannot use the camera while this is on.";

    /// Tooltips of the button that collapses the window to the preview.
    pub const COLLAPSE_TOOLTIP: &str = "Show only preview";
    pub const EXPAND_TOOLTIP: &str = "Show settings";

    /// Tooltips of the button that mirrors the preview. Other applications
    /// still receive the picture unmirrored, which the first one says.
    pub const MIRROR_TOOLTIP: &str = "Mirror preview";
    pub const UNMIRROR_TOOLTIP: &str = "Unmirror preview";

    // Shown in place of the video.
    pub const OFF: &str = "Preview is off";
    pub const STARTING: &str = "Starting...";
    pub const NONE: &str = "No preview available";
    pub const NO_FORMAT: &str = "Camera has no compatible format available";
    pub const ENDED: &str = "Camera stopped sending video";

    pub fn unavailable(cause: impl Display) -> String {
        format!("Preview unavailable: {cause}")
    }

    pub fn stopped(cause: impl Display) -> String {
        format!("Preview stopped: {cause}")
    }

    /// One entry of the preview resolution list, such as
    /// "1920 × 1080 · NV12".
    pub fn mode(width: u32, height: u32, format: &str) -> String {
        format!("{width} × {height} · {format}")
    }

    /// The name of the compressed video format in that list.
    pub const FORMAT_MJPEG: &str = "MJPEG";

    /// Shown while the desktop asks the user whether the application may
    /// use cameras.
    pub const WAITING_FOR_ACCESS: &str = "Waiting for camera permission...";
    pub const ACCESS_DENIED: &str = "Camera access was not allowed";

    pub fn no_portal(cause: impl Display) -> String {
        format!("Unable to ask for camera access: {cause}")
    }

    // Why a preview could not start. Passed to `unavailable`.
    pub const NO_PROVIDER: &str =
        "the GStreamer PipeWire plugin is missing or too old";
    pub const NOT_LISTED: &str = "PipeWire cannot list this camera";
    pub const NOT_STARTED: &str = "the pipeline did not start";

    pub fn no_gstreamer(cause: impl Display) -> String {
        format!("GStreamer could not start: {cause}")
    }

    pub fn missing_plugin(cause: impl Display) -> String {
        format!("a GStreamer plugin is missing: {cause}")
    }
}

/// The sections the controls are grouped into, and the controls themselves.
pub mod control {
    pub const GROUP_FIRMWARE: &str = "Firmware";
    pub const GROUP_FOCUS: &str = "Focus";
    pub const GROUP_EXPOSURE: &str = "Exposure";
    pub const GROUP_WHITE_BALANCE: &str = "White Balance";
    pub const GROUP_IMAGE: &str = "Image";
    pub const GROUP_OTHER: &str = "Other";
    /// Shown under a section's title when none of its controls can be
    /// changed.
    pub const GROUP_LOCKED: &str = "Changes disabled by camera";

    /// The label of the button for a control that triggers an action.
    pub const RUN: &str = "Run";

    // The Opal C1's own controls.
    pub const UNLOCK: &str = "Unlock Focus and White Balance";
    pub const OUTPUT_RESOLUTION: &str = "Output Resolution";

    /// One entry of the output resolution list, such as "3840 × 2160 (4K)".
    pub fn output_size(width: u16, height: u16) -> String {
        let suffix = if height == 2160 { " (4K)" } else { "" };
        format!("{width} × {height}{suffix}")
    }

    // Standard webcam controls.
    pub const AUTOFOCUS: &str = "Autofocus";
    pub const FOCUS_DISTANCE: &str = "Focus Distance";
    pub const FOCUS_ONCE: &str = "Focus Once";
    pub const EXPOSURE_MODE: &str = "Exposure Mode";
    pub const EXPOSURE_TIME: &str = "Exposure Time";
    pub const LOW_LIGHT_FRAME_RATE: &str = "Lower Frame Rate in Low Light";
    pub const AUTOMATIC_GAIN: &str = "Automatic Gain";
    pub const GAIN: &str = "Gain";
    pub const BACKLIGHT_COMPENSATION: &str = "Backlight Compensation";
    pub const ANTI_FLICKER: &str = "Anti-Flicker";
    pub const AUTOMATIC_WHITE_BALANCE: &str = "Automatic White Balance";
    pub const COLOUR_TEMPERATURE: &str = "Colour Temperature";
    pub const BRIGHTNESS: &str = "Brightness";
    pub const CONTRAST: &str = "Contrast";
    pub const SATURATION: &str = "Saturation";
    pub const HUE: &str = "Hue";
    pub const SHARPNESS: &str = "Sharpness";
    pub const GAMMA: &str = "Gamma";

    // Choices of the demo camera's exposure mode.
    pub const EXPOSURE_MANUAL: &str = "Manual Mode";
    pub const EXPOSURE_APERTURE_PRIORITY: &str = "Aperture Priority Mode";
}

/// What the preview area says while the Opal C1 changes mode.
pub mod status {
    pub const STARTING: &str = "Starting camera...";
    pub const DOWNLOADING: &str = "Downloading camera firmware...";
    pub const RETURNING: &str = "Returning camera to factory mode...";
}

/// Dialogs that ask the user to agree to something or to do something.
pub mod prompt {
    use super::Display;

    pub const CANCEL: &str = "_Cancel";

    pub const DOWNLOAD_HEADING: &str = "Download Camera Firmware?";
    pub const DOWNLOAD_ACCEPT: &str = "_Download";

    /// `host` is where the firmware is downloaded from and `directory` where
    /// it is kept.
    pub fn download_body(host: &str, directory: impl Display) -> String {
        format!(
            "Focus and white balance need different firmware, which the camera runs from memory \
             until it is locked again or unplugged. Nothing on the camera is overwritten.\n\n\
             Firmware package is an 8 MB download from Luxonis ({host}). This is checked \
             before use and kept in {directory}."
        )
    }

    pub const ACCESS_HEADING: &str = "Set Up Camera Access";
    /// The command to run is shown below this text.
    pub const ACCESS_BODY: &str = "Focus and white balance are unlocked over the camera's USB connection, which \
         Linux keeps closed to applications until explicitly allowed. This is needed once.\n\n\
         Run this command in a terminal, then switch the unlock on again:";
    pub const ACCESS_ACCEPT: &str = "_Copy Command";
}

/// Short notices that appear at the bottom of the window, and the
/// notification sent when the window is first closed.
pub mod notice {
    use super::Display;

    pub const COMMAND_COPIED: &str = "Command copied";

    pub const BACKGROUND_TITLE: &str = "C1 Controller is still running";
    pub const BACKGROUND_BODY: &str = "C1 Controller will keep running in the background until you choose 'Quit' from the menu.";

    pub const SLOW_USB: &str = "Camera is on a USB 2 connection, which is too slow for smooth video. Try a USB 3 port or cable.";
    pub const KEEPS_RESTARTING: &str =
        "Camera keeps restarting. Unplug it and plug it back in.";
    pub const NOT_RESTORED: &str =
        "Camera did not return to factory mode. Unplug it and plug it back in.";

    pub fn open_failed(cause: impl Display) -> String {
        format!("Unable to open the camera: {cause}")
    }

    pub fn controls_unreadable(cause: impl Display) -> String {
        format!("Unable to read camera controls: {cause}")
    }

    pub fn change_rejected(cause: impl Display) -> String {
        format!("Camera rejected change: {cause}")
    }

    pub fn unlock_failed(cause: impl Display) -> String {
        format!("Unable to unlock camera: {cause}")
    }
}

/// Causes that complete the notices above, as in "Couldn't unlock the
/// camera: no permission to use its USB channel".
pub mod cause {
    use super::Path;

    // Changing a control.
    pub const OUT_OF_RANGE: &str = "value is out of range";
    pub const DISABLED: &str = "control cannot be changed";
    pub const UNAVAILABLE: &str = "camera is not available";

    // Unlocking the Opal C1.
    pub const NO_DATA_DIRECTORY: &str =
        "home directory not found for firmware data";
    pub const DOWNLOAD_FAILED: &str = "firmware download failed";
    pub const NO_USB_PERMISSION: &str = "permission for USB channel not found";
    pub const LOAD_FAILED: &str = "loading firmware failed";
    pub const STOPPED_ANSWERING: &str = "camera stopped answering";

    pub fn firmware_unusable(file: &Path) -> String {
        format!("firmware file {} cannot be used", file.display())
    }
}

/// The status icon's menu.
pub mod tray {
    pub const TOGGLE_WINDOW: &str = "Show or Hide Window";
    pub const QUIT: &str = "Quit";
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These check that values end up in the text, not the wording, so the
    /// text above can be changed freely.
    #[test]
    fn values_appear_in_the_text_built_around_them() {
        let size = control::output_size(3840, 2160);
        assert!(size.contains("3840") && size.contains("2160"), "{size}");
        let mode = preview::mode(1920, 1080, "NV12");
        assert!(
            ["1920", "1080", "NV12"].iter().all(|part| mode.contains(part)),
            "{mode}"
        );
        let body = prompt::download_body("example.org", "/some/where");
        assert!(body.contains("example.org") && body.contains("/some/where"));
        assert!(notice::unlock_failed("the cause").ends_with("the cause"));
        let file = cause::firmware_unusable(Path::new("/a/file"));
        assert!(file.contains("/a/file"), "{file}");
    }

    /// Error types take their messages from this file.
    #[test]
    fn errors_are_worded_here() {
        let error = crate::camera::Error::OutOfRange;
        assert_eq!(error.to_string(), cause::OUT_OF_RANGE);
    }
}
