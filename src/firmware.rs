//! The DepthAI firmware the camera runs while focus and white balance are
//! adjustable. It is loaded into the camera's memory and is gone when the
//! camera loses power; nothing is written to its flash.
//!
//! Only one build is accepted: the one this program was written against,
//! which is also the build Opal's own application loads. It comes from
//! Luxonis, the firmware's maker, inside an archive. Both the archive and
//! the firmware in it are checked against hashes fixed here, so neither the
//! network nor the server is trusted with what reaches the camera.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use gtk::gio;
use gtk::gio::prelude::*;
use sha2::{Digest, Sha256};
use soup::prelude::*;

/// The firmware's name inside the archive, and the name it is saved under.
pub const NAME: &str = "depthai-device-openvino-2021.4-26f3d76548489ac14bc1c8ea9ef5ffc842e8adf7.cmd";
const SIZE: u64 = 25_205_008;
const SHA256: &str = "a31f3b0f4284ba6352e83f6abae26539098553db5cab9a62294fa37935281f7c";

pub const ARCHIVE_HOST: &str = "artifacts.luxonis.com";
const ARCHIVE_URL: &str = "https://artifacts.luxonis.com/artifactory/luxonis-myriad-snapshot-local/depthai-device-side/\
    26f3d76548489ac14bc1c8ea9ef5ffc842e8adf7/depthai-device-fwp-26f3d76548489ac14bc1c8ea9ef5ffc842e8adf7.tar.xz";
const ARCHIVE_SIZE: usize = 8_367_992;
const ARCHIVE_SHA256: &str = "1c036d6a0434a200b09cca7bbfca2139479e0c9270392ecff12b335e04dae847";

/// `$XDG_DATA_HOME/c1-controller/`[`NAME`], falling back to `~/.local/share`.
pub fn path() -> Option<PathBuf> {
    let absolute = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let data = absolute("XDG_DATA_HOME").or_else(|| Some(absolute("HOME")?.join(".local/share")))?;
    Some(data.join("c1-controller").join(NAME))
}

/// Whether a file of the right size is there. Cheap enough to ask from the
/// UI thread; [`load`] does the real check.
pub fn installed(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|file| file.is_file() && file.len() == SIZE)
}

/// The firmware, or `InvalidData` if the file is not exactly the expected
/// build.
pub fn load(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    // Check the size first, so a wrong file is never read into memory.
    if file.metadata()?.len() != SIZE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut firmware = Vec::with_capacity(SIZE as usize);
    file.take(SIZE).read_to_end(&mut firmware)?;
    verify(&firmware, SHA256)?;
    Ok(firmware)
}

/// Download the archive from Luxonis (8 MB) and save the firmware in it at
/// `path`. Blocks; `cancel` stops it from another thread. Nothing is saved
/// unless every check passes.
pub fn download(path: &Path, cancel: &gio::Cancellable) -> io::Result<()> {
    let archive = fetch(cancel)?;
    // Checked before it is unpacked, so the code below only ever reads the
    // one archive it was tested with.
    verify(&archive, ARCHIVE_SHA256)?;
    let mut unpacked = Vec::new();
    lzma_rs::xz_decompress(&mut archive.as_slice(), &mut unpacked).map_err(|_| invalid())?;
    let firmware = member(&unpacked, NAME).ok_or_else(invalid)?;
    verify(firmware, SHA256)?;

    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    // Written under another name first, so a crash cannot leave half a file.
    let partial = path.with_extension("part");
    fs::write(&partial, firmware)?;
    fs::rename(&partial, path)
}

/// The archive's bytes. Stops reading once more has arrived than the
/// archive is known to hold.
fn fetch(cancel: &gio::Cancellable) -> io::Result<Vec<u8>> {
    let failed = |error: gtk::glib::Error| io::Error::other(error.message().to_string());
    // The timeout is for a connection that goes quiet, in seconds.
    let session = soup::Session::builder().timeout(30).build();
    let message = soup::Message::new("GET", ARCHIVE_URL).map_err(|error| io::Error::other(error.to_string()))?;
    let stream = session.send(&message, Some(cancel)).map_err(failed)?;
    if message.status() != soup::Status::Ok {
        return Err(io::Error::other(format!("the server answered {:?}", message.status())));
    }
    let mut archive = Vec::with_capacity(ARCHIVE_SIZE);
    let mut chunk = [0; 1 << 16];
    loop {
        let count = stream.read(&mut chunk[..], Some(cancel)).map_err(failed)?;
        archive.extend_from_slice(&chunk[..count]);
        if count == 0 {
            return Ok(archive);
        }
        if archive.len() > ARCHIVE_SIZE {
            return Err(invalid());
        }
    }
}

/// The contents of the regular file `name` in a tar archive.
fn member<'a>(tar: &'a [u8], name: &str) -> Option<&'a [u8]> {
    const BLOCK: usize = 512;
    let mut rest = tar;
    loop {
        let (header, after) = rest.split_at_checked(BLOCK)?;
        // Text fields end at the first NUL. Two empty blocks end the archive.
        let text = |field: &'a [u8]| field.split(|&byte| byte == 0).next().unwrap_or_default();
        let entry = text(&header[..100]);
        if entry.is_empty() {
            return None;
        }
        // The size is octal digits.
        let size = std::str::from_utf8(text(&header[124..136])).ok()?;
        let size = usize::from_str_radix(size.trim(), 8).ok()?;
        let regular = matches!(header[156], b'0' | 0);
        if regular && entry == name.as_bytes() {
            return after.get(..size);
        }
        rest = after.get(size.checked_next_multiple_of(BLOCK)?..)?;
    }
}

fn verify(data: &[u8], sha256: &str) -> io::Result<()> {
    if digest(data) == sha256 { Ok(()) } else { Err(invalid()) }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn digest(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_is_lowercase_hex_sha256() {
        assert_eq!(
            digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn other_files_are_refused() {
        assert_eq!(
            verify(b"not firmware", SHA256).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Wrong size: refused without being read.
        let error = load(Path::new("/proc/self/exe")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!installed(Path::new("/proc/self/exe")));
        assert!(!installed(Path::new("/nonexistent")));
    }

    fn tar_entry(name: &str, kind: u8, data: &[u8]) -> Vec<u8> {
        let mut entry = vec![0; 512];
        entry[..name.len()].copy_from_slice(name.as_bytes());
        entry[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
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

    /// Needs the network: `cargo test -- --ignored --nocapture downloads`.
    #[test]
    #[ignore = "downloads 8 MB from Luxonis"]
    fn downloads_and_verifies() {
        let directory = std::env::temp_dir().join(format!("c1-controller-download-{}", std::process::id()));
        let path = directory.join(NAME);
        let start = std::time::Instant::now();
        download(&path, &gio::Cancellable::new()).unwrap();
        eprintln!("downloaded and unpacked in {:.1} s", start.elapsed().as_secs_f32());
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
