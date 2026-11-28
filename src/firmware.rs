//! The DepthAI firmware the camera runs while focus and white balance are
//! adjustable. It is loaded into the camera's memory and is gone when the
//! camera loses power; nothing is written to its flash.
//!
//! This program does not download the file. It only accepts the one build it
//! was written against, the same build Opal's own application loads.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Member of Luxonis's `depthai-device-fwp-26f3d765….tar.xz` archive.
pub const NAME: &str = "depthai-device-openvino-2021.4-26f3d76548489ac14bc1c8ea9ef5ffc842e8adf7.cmd";
const SIZE: u64 = 25_205_008;
const SHA256: &str = "a31f3b0f4284ba6352e83f6abae26539098553db5cab9a62294fa37935281f7c";

/// `$XDG_DATA_HOME/c1-controller/`[`NAME`], falling back to `~/.local/share`.
pub fn path() -> Option<PathBuf> {
    let absolute = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let data = absolute("XDG_DATA_HOME").or_else(|| Some(absolute("HOME")?.join(".local/share")))?;
    Some(data.join("c1-controller").join(NAME))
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
    verify(&firmware)?;
    Ok(firmware)
}

fn verify(firmware: &[u8]) -> io::Result<()> {
    if digest(firmware) == SHA256 {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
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
        assert_eq!(verify(b"not firmware").unwrap_err().kind(), io::ErrorKind::InvalidData);
        // Wrong size: refused without being read.
        let error = load(Path::new("/proc/self/exe")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
