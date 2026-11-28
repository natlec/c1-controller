//! The small part of the kernel's V4L2 interface this app needs.
//!
//! Every `unsafe` block that talks to the kernel lives in this file. Each
//! request is a typed constant ([`Req<T>`]) whose number is derived from the
//! size of `T`, so a request can only be issued with the struct it belongs
//! to. The layouts are checked against the kernel headers in the tests below.

use std::fs::{File, OpenOptions};
use std::io;
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Plain kernel structs: integers only, valid when zeroed.
///
/// # Safety
/// Implement only for `#[repr(C)]` types for which all-zero bytes are valid.
pub unsafe trait Pod: Sized {
    fn zeroed() -> Self {
        // SAFETY: guaranteed by the trait contract.
        unsafe { std::mem::zeroed() }
    }
}

pub struct Req<T>(u32, PhantomData<T>);

// Direction bits as used on x86, ARM and RISC-V.
const WRITE: u32 = 1;
const READ: u32 = 2;

impl<T> Req<T> {
    const fn new(dir: u32, nr: u32) -> Self {
        Req(
            (dir << 30) | ((std::mem::size_of::<T>() as u32) << 16) | ((b'V' as u32) << 8) | nr,
            PhantomData,
        )
    }
}

pub const QUERYCAP: Req<Capability> = Req::new(READ, 0);
pub const ENUM_FMT: Req<FmtDesc> = Req::new(READ | WRITE, 2);
pub const S_FMT: Req<Format> = Req::new(READ | WRITE, 5);
pub const REQBUFS: Req<RequestBuffers> = Req::new(READ | WRITE, 8);
pub const QUERYBUF: Req<Buffer> = Req::new(READ | WRITE, 9);
pub const QBUF: Req<Buffer> = Req::new(READ | WRITE, 15);
pub const DQBUF: Req<Buffer> = Req::new(READ | WRITE, 17);
pub const STREAMON: Req<i32> = Req::new(WRITE, 18);
pub const STREAMOFF: Req<i32> = Req::new(WRITE, 19);
pub const G_CTRL: Req<Control> = Req::new(READ | WRITE, 27);
pub const S_CTRL: Req<Control> = Req::new(READ | WRITE, 28);
pub const QUERYCTRL: Req<QueryCtrl> = Req::new(READ | WRITE, 36);
pub const QUERYMENU: Req<QueryMenu> = Req::new(READ | WRITE, 37);
pub const ENUM_FRAMESIZES: Req<FrmSizeEnum> = Req::new(READ | WRITE, 74);

/// Issue one ioctl, retrying if a signal interrupts it.
pub fn ioctl<T>(fd: RawFd, req: &Req<T>, arg: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: `req` was built for `T`, so the kernel reads and writes
        // exactly `size_of::<T>()` bytes behind a valid, exclusive pointer.
        let r = unsafe { libc::ioctl(fd, req.0 as _, arg as *mut T) };
        if r != -1 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Open a video device node without blocking and without becoming its
/// controlling terminal.
pub fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
}

/// Wait until the device has a frame ready. `Ok(false)` means timeout.
pub fn wait_readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, count of one.
    let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if r < 0 {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(err)
        };
    }
    if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    Ok(r > 0)
}

/// A capture buffer shared with the kernel.
pub struct Mapping {
    ptr: *mut libc::c_void,
    len: usize,
}

// SAFETY: the mapping is owned by this value and only read through `&self`.
unsafe impl Send for Mapping {}

impl Mapping {
    pub fn new(file: &File, offset: u32, len: usize) -> io::Result<Self> {
        // SAFETY: a fresh shared mapping of a driver buffer; the kernel
        // validates offset and length.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mapping { ptr, len })
    }

    /// The first `used` bytes of the buffer. Only call while the buffer is
    /// dequeued (owned by us rather than the driver).
    pub fn bytes(&self, used: usize) -> &[u8] {
        // SAFETY: the mapping is `len` bytes long and lives as long as self.
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, used.min(self.len)) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `new` mapped.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const MEMORY_MMAP: u32 = 1;
pub const CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
pub const CAP_STREAMING: u32 = 0x0400_0000;
pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
pub const BUF_FLAG_ERROR: u32 = 0x40;
pub const FRMSIZE_TYPE_DISCRETE: u32 = 1;

pub const CTRL_FLAG_DISABLED: u32 = 0x01;
pub const CTRL_FLAG_GRABBED: u32 = 0x02;
pub const CTRL_FLAG_READ_ONLY: u32 = 0x04;
pub const CTRL_FLAG_INACTIVE: u32 = 0x10;
pub const CTRL_FLAG_WRITE_ONLY: u32 = 0x40;
pub const CTRL_FLAG_NEXT_CTRL: u32 = 0x8000_0000;

pub const CTRL_TYPE_INTEGER: u32 = 1;
pub const CTRL_TYPE_BOOLEAN: u32 = 2;
pub const CTRL_TYPE_MENU: u32 = 3;
pub const CTRL_TYPE_BUTTON: u32 = 4;

pub const fn fourcc(code: &[u8; 4]) -> u32 {
    code[0] as u32 | (code[1] as u32) << 8 | (code[2] as u32) << 16 | (code[3] as u32) << 24
}
pub const PIX_FMT_NV12: u32 = fourcc(b"NV12");
pub const PIX_FMT_YUYV: u32 = fourcc(b"YUYV");
pub const PIX_FMT_MJPEG: u32 = fourcc(b"MJPG");

pub const COLORSPACE_REC709: u32 = 3;
pub const COLORSPACE_JPEG: u32 = 7;
pub const YCBCR_ENC_709: u32 = 2;
pub const QUANTIZATION_FULL_RANGE: u32 = 1;

#[repr(C)]
pub struct Capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
pub struct FmtDesc {
    pub index: u32,
    pub type_: u32,
    pub flags: u32,
    pub description: [u8; 32],
    pub pixelformat: u32,
    pub mbus_code: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// `struct v4l2_format`, restricted to the single-plane capture member.
#[repr(C)]
pub struct Format {
    pub type_: u32,
    fmt: FormatUnion,
}

#[repr(C)]
union FormatUnion {
    pix: PixFormat,
    raw: [u8; 200],
    // The kernel union holds pointers, which sets its alignment.
    _align: usize,
}

impl Format {
    pub fn capture(pix: PixFormat) -> Self {
        let mut f = Self::zeroed();
        f.type_ = BUF_TYPE_VIDEO_CAPTURE;
        f.fmt.pix = pix;
        f
    }

    pub fn pix(&self) -> PixFormat {
        // SAFETY: every bit pattern is a valid PixFormat.
        unsafe { self.fmt.pix }
    }
}

#[repr(C)]
pub struct RequestBuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timecode {
    pub type_: u32,
    pub flags: u32,
    pub frames: u8,
    pub seconds: u8,
    pub minutes: u8,
    pub hours: u8,
    pub userbits: [u8; 4],
}

#[repr(C)]
pub struct Buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    pub timestamp: libc::timeval,
    pub timecode: Timecode,
    pub sequence: u32,
    pub memory: u32,
    m: BufferM,
    pub length: u32,
    pub reserved2: u32,
    pub request_fd: i32,
}

#[repr(C)]
union BufferM {
    offset: u32,
    userptr: libc::c_ulong,
}

impl Buffer {
    pub fn mmap_capture(index: u32) -> Self {
        let mut b = Self::zeroed();
        b.index = index;
        b.type_ = BUF_TYPE_VIDEO_CAPTURE;
        b.memory = MEMORY_MMAP;
        b
    }

    pub fn offset(&self) -> u32 {
        // SAFETY: every bit pattern is a valid u32.
        unsafe { self.m.offset }
    }
}

#[repr(C)]
pub struct Control {
    pub id: u32,
    pub value: i32,
}

#[repr(C)]
pub struct QueryCtrl {
    pub id: u32,
    pub type_: u32,
    pub name: [u8; 32],
    pub minimum: i32,
    pub maximum: i32,
    pub step: i32,
    pub default_value: i32,
    pub flags: u32,
    pub reserved: [u32; 2],
}

#[repr(C, packed)]
pub struct QueryMenu {
    pub id: u32,
    pub index: u32,
    pub name: [u8; 32],
    pub reserved: u32,
}

#[repr(C)]
pub struct FrmSizeEnum {
    pub index: u32,
    pub pixel_format: u32,
    pub type_: u32,
    /// Discrete sizes use `[width, height]`; stepwise sizes use all six.
    pub size: [u32; 6],
    pub reserved: [u32; 2],
}

unsafe impl Pod for Capability {}
unsafe impl Pod for FmtDesc {}
unsafe impl Pod for Format {}
unsafe impl Pod for PixFormat {}
unsafe impl Pod for RequestBuffers {}
unsafe impl Pod for Buffer {}
unsafe impl Pod for Control {}
unsafe impl Pod for QueryCtrl {}
unsafe impl Pod for QueryMenu {}
unsafe impl Pod for FrmSizeEnum {}

/// Kernel strings are NUL-terminated byte arrays.
pub fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;

    /// Values printed by a C program built against <linux/videodev2.h>.
    #[test]
    fn request_numbers_match_kernel_headers() {
        assert_eq!(QUERYCAP.0, 0x8068_5600);
        assert_eq!(ENUM_FMT.0, 0xc040_5602);
        assert_eq!(S_FMT.0, 0xc0d0_5605);
        assert_eq!(REQBUFS.0, 0xc014_5608);
        assert_eq!(QUERYBUF.0, 0xc058_5609);
        assert_eq!(QBUF.0, 0xc058_560f);
        assert_eq!(DQBUF.0, 0xc058_5611);
        assert_eq!(STREAMON.0, 0x4004_5612);
        assert_eq!(STREAMOFF.0, 0x4004_5613);
        assert_eq!(G_CTRL.0, 0xc008_561b);
        assert_eq!(S_CTRL.0, 0xc008_561c);
        assert_eq!(QUERYCTRL.0, 0xc044_5624);
        assert_eq!(QUERYMENU.0, 0xc02c_5625);
        assert_eq!(ENUM_FRAMESIZES.0, 0xc02c_564a);
    }

    #[test]
    fn layouts_match_kernel_headers() {
        assert_eq!(std::mem::size_of::<PixFormat>(), 48);
        assert_eq!(std::mem::offset_of!(Buffer, m), 64);
        assert_eq!(std::mem::offset_of!(Buffer, length), 72);
        assert_eq!(PIX_FMT_NV12, 0x3231_564e);
        assert_eq!(PIX_FMT_YUYV, 0x5659_5559);
        assert_eq!(PIX_FMT_MJPEG, 0x4750_4a4d);
    }
}
