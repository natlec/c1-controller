//! The udev rule that gives the logged-in user access to the camera's USB
//! device.
//!
//! A USB device node is writable only by root unless a rule says otherwise,
//! and an application cannot install one for itself, least of all from a
//! Flatpak sandbox. The application detects the missing access and shows the
//! user the command that installs the rule.

use super::stage;
use crate::linux::usb;

/// The rule file, also installed by `udev/install.sh`.
const RULE: &str = include_str!("../../udev/70-opal-c1.rules");
const RULE_PATH: &str = "/etc/udev/rules.d/70-opal-c1.rules";

/// Returns whether the user is denied access to the connected camera's USB
/// device. Returns false if no camera is connected.
pub fn missing() -> bool {
    stage::find().is_some_and(|(_, device)| usb::denied(&device))
}

/// Returns a shell command that installs the rule and applies it to a
/// camera that is already plugged in.
pub fn install_command() -> String {
    // The comment lines are left out to keep the command short. Rules use
    // double quotes only, so the text is safe inside single quotes.
    let rules: Vec<&str> = RULE
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    format!(
        "echo '{}' | sudo tee {RULE_PATH} && sudo udevadm control --reload \
         && sudo udevadm trigger --subsystem-match=usb \
         --attr-match=idVendor={:04x}",
        rules.join("\n"),
        stage::VENDOR
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule has to cover the camera in every boot stage, or loading
    /// firmware fails part-way.
    #[test]
    fn the_rule_names_every_stage_of_the_camera() {
        assert!(RULE.contains(&format!("{:04x}", stage::VENDOR)));
        for product in stage::PRODUCTS {
            assert!(RULE.contains(&format!("{product:04x}")), "{product:04x}");
        }
        assert!(RULE.contains("TAG+=\"uaccess\""));
    }

    #[test]
    fn the_command_installs_the_rule_without_its_comments() {
        let command = install_command();
        assert!(command.starts_with("echo 'SUBSYSTEM==\"usb\""), "{command}");
        assert!(!command.contains('#'), "{command}");
        // One pair of single quotes, around the rule.
        assert_eq!(command.matches('\'').count(), 2, "{command}");
        assert!(
            command.contains("| sudo tee /etc/udev/rules.d/70-opal-c1.rules")
        );
        assert!(command.ends_with("--attr-match=idVendor=03e7"), "{command}");
    }
}
