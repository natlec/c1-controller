//! Persistent settings for the Opal C1: focus, white balance and output size.
//!
//! The firmware does not store them, so they are kept in a `key=value` text
//! file and applied each time the firmware is loaded.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const WHITE_BALANCE_MIN: u16 = 1000;
pub const WHITE_BALANCE_MAX: u16 = 12000;

/// The output sizes the firmware supports, as `(width, height)`, largest first.
pub const SIZES: [(u16, u16); 4] =
    [(3840, 2160), (2560, 1440), (1920, 1080), (1280, 720)];
const DEFAULT_HEIGHT: u16 = 1080;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settings {
    pub auto_focus: bool,
    /// Manual lens position, from 0 (far) to 255 (near).
    pub lens_position: u8,
    pub auto_white_balance: bool,
    /// Manual white balance in the firmware's units, which approximate Kelvin.
    pub white_balance: u16,
    /// Height of the output video. Always the height of one of [`SIZES`]. The
    /// firmware produces a single size for every application, so the default is
    /// 1080p, which all of them handle.
    pub resolution: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_focus: true,
            lens_position: 130,
            auto_white_balance: true,
            white_balance: 4500,
            resolution: DEFAULT_HEIGHT,
        }
    }
}

impl Settings {
    /// Returns the output size as `(width, height)`.
    pub fn size(&self) -> (u16, u16) {
        let chosen =
            SIZES.iter().find(|(_, height)| *height == self.resolution);
        *chosen.unwrap_or(&(1920, DEFAULT_HEIGHT))
    }

    /// Returns `$XDG_CONFIG_HOME/c1-controller/settings`, falling back to
    /// `~/.config`. Returns `None` if neither variable is an absolute path.
    pub fn path() -> Option<PathBuf> {
        let absolute = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let config = absolute("XDG_CONFIG_HOME")
            .or_else(|| Some(absolute("HOME")?.join(".config")))?;
        Some(config.join("c1-controller").join("settings"))
    }

    /// Loads settings from `path`. A missing file, unknown keys and unparsable
    /// values all fall back to the defaults.
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    /// Saves settings to `path`, creating its directory. Writes a temporary
    /// file and renames it, so a crash cannot leave a truncated file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let temporary = path.with_extension("tmp");
        fs::write(&temporary, self.text())?;
        fs::rename(&temporary, path)
    }

    fn text(&self) -> String {
        format!(
            "auto_focus={}\nlens_position={}\nauto_white_balance={}\nwhite_balance={}\nresolution={}\n",
            self.auto_focus,
            self.lens_position,
            self.auto_white_balance,
            self.white_balance,
            self.resolution
        )
    }

    /// Parses the file format. Out-of-range values are clamped or replaced with
    /// the default.
    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('='))
        {
            let value = value.trim();
            match key.trim() {
                "auto_focus" => {
                    s.auto_focus = value.parse().unwrap_or(s.auto_focus)
                }
                "lens_position" => {
                    s.lens_position = value.parse().unwrap_or(s.lens_position)
                }
                "auto_white_balance" => {
                    s.auto_white_balance =
                        value.parse().unwrap_or(s.auto_white_balance)
                }
                "white_balance" => {
                    s.white_balance = value.parse().unwrap_or(s.white_balance)
                }
                "resolution" => {
                    s.resolution = value.parse().unwrap_or(s.resolution)
                }
                _ => {}
            }
        }
        s.white_balance =
            s.white_balance.clamp(WHITE_BALANCE_MIN, WHITE_BALANCE_MAX);
        s.resolution = s.size().1;
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_settings_load_back() {
        let dir = std::env::temp_dir()
            .join(format!("c1-controller-test-{}", std::process::id()));
        let path = dir.join("nested").join("settings");
        let settings = Settings {
            auto_focus: false,
            lens_position: 200,
            auto_white_balance: false,
            white_balance: 6000,
            resolution: 2160,
        };
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path), settings);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_file_gives_defaults() {
        assert_eq!(
            Settings::load(Path::new("/nonexistent/settings")),
            Settings::default()
        );
    }

    #[test]
    fn damaged_text_keeps_defaults_and_ranges() {
        let s = Settings::parse(
            "auto_focus=false\nlens_position=900\nwhite_balance=99\nbogus=1\nnonsense\n",
        );
        assert!(!s.auto_focus);
        assert_eq!(s.lens_position, Settings::default().lens_position);
        assert_eq!(s.white_balance, WHITE_BALANCE_MIN);
        assert!(s.auto_white_balance);
    }

    #[test]
    fn only_sizes_the_firmware_knows_are_kept() {
        assert_eq!(Settings::default().size(), (1920, 1080));
        assert_eq!(Settings::parse("resolution=2160").size(), (3840, 2160));
        assert_eq!(Settings::parse("resolution=720").size(), (1280, 720));
        for nonsense in [
            "resolution=1081",
            "resolution=0",
            "resolution=4K",
            "resolution=-720",
        ] {
            assert_eq!(
                Settings::parse(nonsense).resolution,
                1080,
                "{nonsense}"
            );
        }
        // A file written before the setting existed.
        assert_eq!(Settings::parse("auto_focus=false\n").resolution, 1080);
    }
}
