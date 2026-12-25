//! The DepthAI firmware image loaded into the camera when it is unlocked.
//!
//! Only one build is accepted: the one the application was written and tested
//! against, which is also the build Opal's own software loaded. It is
//! distributed by Luxonis inside a `.tar.xz` archive.
//!
//! The archive and the firmware inside it are each checked against a SHA-512
//! fixed in this file. Neither the network nor the server is trusted with what
//! gets loaded into the camera.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use gtk::gio;
use gtk::gio::prelude::*;
use sha2::{Digest, Sha512};
use soup::prelude::*;

/// The firmware's file name, both inside the archive and on disk.
pub const NAME: &str = "depthai-device-openvino-2021.4-26f3d76548489ac14bc1c8ea9ef5ffc842e8adf7.cmd";
const SIZE: u64 = 25_205_008;
const SHA512: &str = "11698fcf0692e7b34cb85c2c17e8412e6f59c2252ce92ffef880fe32f1585b32\
     ab27656edba338628355672d795c0f5921e6eb933240dd7ae3505cd46a5a28cc";

pub const ARCHIVE_HOST: &str = "artifacts.luxonis.com";
const ARCHIVE_URL: &str = "https://artifacts.luxonis.com/artifactory/luxonis-myriad-snapshot-local/depthai-device-side/\
    26f3d76548489ac14bc1c8ea9ef5ffc842e8adf7/depthai-device-fwp-26f3d76548489ac14bc1c8ea9ef5ffc842e8adf7.tar.xz";
const ARCHIVE_SIZE: usize = 8_367_992;
const ARCHIVE_SHA512: &str = "e408ab3f2e568bbc259ef2ef5123e8065c8ba3c79c36a66f11f80c59b459bbef\
     23a6ccc92ca8ee0c7b82b881518cc82063136080c5d69654f4a30f4a94439675";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the file is missing")]
    Missing,
    /// A file, archive or archive member did not have the expected size or
    /// SHA-512.
    #[error("not the firmware build this application supports")]
    WrongBuild,
    #[error("the request failed: {0}")]
    Request(String),
    #[error("the server answered {0:?}")]
    Status(soup::Status),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Returns `$XDG_DATA_HOME/c1-controller/`[`NAME`], falling back to
/// `~/.local/share`. Returns `None` if neither variable is an absolute path.
pub fn path() -> Option<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute())
    };
    let data = absolute("XDG_DATA_HOME")
        .or_else(|| Some(absolute("HOME")?.join(".local/share")))?;
    Some(data.join("c1-controller").join(NAME))
}

/// Returns whether a file of the expected size exists at `path`.
///
/// This only checks metadata, so it is cheap enough for the UI thread. [`load`]
/// verifies the contents.
pub fn installed(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|file| file.is_file() && file.len() == SIZE)
}

/// Reads and verifies the firmware.
pub fn load(path: &Path) -> Result<Vec<u8>, Error> {
    let file = File::open(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => Error::Missing,
        _ => Error::Io(error),
    })?;
    // Check the size first so that an unrelated file is not read into memory.
    if file.metadata()?.len() != SIZE {
        return Err(Error::WrongBuild);
    }
    let mut firmware = Vec::with_capacity(SIZE as usize);
    file.take(SIZE).read_to_end(&mut firmware)?;
    verify(&firmware, SHA512)?;
    Ok(firmware)
}

/// Downloads the archive from Luxonis (8 MB), verifies it, and saves the
/// firmware it contains to `path`.
///
/// Blocks until done. `cancel` aborts it from another thread. Nothing is
/// written unless every check passes.
pub fn download(path: &Path, cancel: &gio::Cancellable) -> Result<(), Error> {
    let archive = fetch(cancel)?;
    // Verify the archive before unpacking it, so the decompressor and tar
    // reader only ever see the known archive.
    verify(&archive, ARCHIVE_SHA512)?;
    let mut unpacked = Vec::new();
    lzma_rs::xz_decompress(&mut archive.as_slice(), &mut unpacked)
        .map_err(|_| Error::WrongBuild)?;
    let firmware = member(&unpacked, NAME).ok_or(Error::WrongBuild)?;
    verify(firmware, SHA512)?;

    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    // Write to a temporary name and rename, so a crash cannot leave a truncated
    // file at `path`.
    let partial = path.with_extension("part");
    fs::write(&partial, firmware)?;
    Ok(fs::rename(&partial, path)?)
}

/// Fetches the archive. Stops reading once the response exceeds the archive's
/// known size.
fn fetch(cancel: &gio::Cancellable) -> Result<Vec<u8>, Error> {
    let failed =
        |error: gtk::glib::Error| Error::Request(error.message().to_string());
    // Idle timeout for the connection, in seconds.
    let session = soup::Session::builder().timeout(30).build();
    let message = soup::Message::new("GET", ARCHIVE_URL)
        .map_err(|error| Error::Request(error.to_string()))?;
    let stream = session.send(&message, Some(cancel)).map_err(failed)?;
    if message.status() != soup::Status::Ok {
        return Err(Error::Status(message.status()));
    }
    let mut archive = Vec::with_capacity(ARCHIVE_SIZE);
    let mut chunk = [0; 1 << 16];
    loop {
        let count =
            stream.read(&mut chunk[..], Some(cancel)).map_err(failed)?;
        archive.extend_from_slice(&chunk[..count]);
        if count == 0 {
            return Ok(archive);
        }
        if archive.len() > ARCHIVE_SIZE {
            return Err(Error::WrongBuild);
        }
    }
}

/// Returns the contents of the regular file `name` in a tar archive, or `None`
/// if it is absent or the archive is malformed.
fn member<'a>(tar: &'a [u8], name: &str) -> Option<&'a [u8]> {
    const BLOCK: usize = 512;
    let mut rest = tar;
    loop {
        let (header, after) = rest.split_at_checked(BLOCK)?;
        // Text fields are NUL-terminated. An entry with an empty name marks the
        // end of the archive.
        let text = |field: &'a [u8]| {
            field.split(|&byte| byte == 0).next().unwrap_or_default()
        };
        let entry = text(&header[..100]);
        if entry.is_empty() {
            return None;
        }
        // The size field is ASCII octal.
        let size = std::str::from_utf8(text(&header[124..136])).ok()?;
        let size = usize::from_str_radix(size.trim(), 8).ok()?;
        let regular = matches!(header[156], b'0' | 0);
        if regular && entry == name.as_bytes() {
            return after.get(..size);
        }
        rest = after.get(size.checked_next_multiple_of(BLOCK)?..)?;
    }
}

fn verify(data: &[u8], sha512: &str) -> Result<(), Error> {
    if digest(data) == sha512 { Ok(()) } else { Err(Error::WrongBuild) }
}

fn digest(data: &[u8]) -> String {
    Sha512::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_is_lowercase_hex_sha512() {
        assert_eq!(
            digest(b"abc"),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
    }

    #[test]
    fn other_files_are_refused() {
        let error = verify(b"not firmware", SHA512).unwrap_err();
        assert!(matches!(error, Error::WrongBuild), "{error:?}");
        // A file of the wrong size is rejected without being read.
        let error = load(Path::new("/proc/self/exe")).unwrap_err();
        assert!(matches!(error, Error::WrongBuild), "{error:?}");
        let error = load(Path::new("/nonexistent")).unwrap_err();
        assert!(matches!(error, Error::Missing), "{error:?}");
        assert!(!installed(Path::new("/proc/self/exe")));
        assert!(!installed(Path::new("/nonexistent")));
    }

    fn tar_entry(name: &str, kind: u8, data: &[u8]) -> Vec<u8> {
        let mut entry = vec![0; 512];
        entry[..name.len()].copy_from_slice(name.as_bytes());
        entry[124..135]
            .copy_from_slice(format!("{:011o}", data.len()).as_bytes());
        entry[156] = kind;
        entry.extend_from_slice(data);
        entry.resize(512 + data.len().next_multiple_of(512), 0);
        entry
    }

    #[test]
    fn tar_members_are_found_by_name() {
        let mut tar = tar_entry("first.patch", b'0', &[1; 700]);
        tar.extend(tar_entry("wanted", b'2', b"a link, not a file"));
        tar.extend(tar_entry("wanted", b'0', b"contents"));
        tar.extend([0; 1024]);
        assert_eq!(member(&tar, "wanted"), Some(&b"contents"[..]));
        assert_eq!(member(&tar, "first.patch").map(<[u8]>::len), Some(700));
        assert_eq!(member(&tar, "missing"), None);
    }

    #[test]
    fn damaged_tar_is_survived() {
        let tar = tar_entry("wanted", b'0', &[7; 600]);
        for end in 0..tar.len() {
            let found = member(&tar[..end], "wanted");
            assert_eq!(found.is_some(), end >= 512 + 600);
        }
        let mut huge = tar.clone();
        huge[124..135].copy_from_slice(b"77777777777");
        assert_eq!(member(&huge, "wanted"), None);
        let mut nonsense = tar;
        nonsense[124..135].copy_from_slice(b"not a size ");
        assert_eq!(member(&nonsense, "wanted"), None);
    }

    /// Downloads the real archive. Needs network access:
    ///
    /// ```text
    /// cargo test -- --ignored --nocapture downloads
    /// ```
    #[test]
    #[ignore = "downloads 8 MB from Luxonis"]
    fn downloads_and_verifies() {
        let directory = std::env::temp_dir()
            .join(format!("c1-controller-download-{}", std::process::id()));
        let path = directory.join(NAME);
        let start = std::time::Instant::now();
        download(&path, &gio::Cancellable::new()).unwrap();
        eprintln!(
            "downloaded and unpacked in {:.1} s",
            start.elapsed().as_secs_f32()
        );
        assert!(installed(&path));
        assert_eq!(load(&path).unwrap().len() as u64, SIZE);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);

        let cancelled = gio::Cancellable::new();
        cancelled.cancel();
        assert!(download(&directory.join("other"), &cancelled).is_err());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(directory).unwrap();
    }
}
