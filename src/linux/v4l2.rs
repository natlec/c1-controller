//! Bindings for the subset of V4L2 the application uses.
//!
//! All `unsafe` code for V4L2 is in this file. Each ioctl is a typed constant
//! ([`Req<T>`]) whose request number is derived from the size of `T`, so a
//! request can only be issued with its own argument type. The tests check the
//! numbers and struct layouts against values from the kernel headers.

use std::fs::{File, OpenOptions};
use std::io;
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Marks a kernel struct for which the all-zero bit pattern is valid.
///
/// # Safety
///
/// Implement only for `#[repr(C)]` types made up of integers.
pub unsafe trait Pod: Sized {
    fn zeroed() -> Self {
        // SAFETY: the trait contract guarantees all-zero is a valid value.
        unsafe { std::mem::zeroed() }
    }
}

pub struct Req<T>(u32, PhantomData<T>);

// ioctl direction bits (`_IOC_WRITE`, `_IOC_READ`) on x86, ARM and RISC-V.
const WRITE: u32 = 1;
const READ: u32 = 2;

impl<T> Req<T> {
    const fn new(dir: u32, nr: u32) -> Self {
        Req(
            (dir << 30)
                | ((std::mem::size_of::<T>() as u32) << 16)
                | ((b'V' as u32) << 8)
                | nr,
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
#[cfg(test)]
pub const DQBUF: Req<Buffer> = Req::new(READ | WRITE, 17);
pub const STREAMON: Req<i32> = Req::new(WRITE, 18);
pub const STREAMOFF: Req<i32> = Req::new(WRITE, 19);
pub const G_CTRL: Req<Control> = Req::new(READ | WRITE, 27);
pub const S_CTRL: Req<Control> = Req::new(READ | WRITE, 28);
pub const QUERYCTRL: Req<QueryCtrl> = Req::new(READ | WRITE, 36);
pub const QUERYMENU: Req<QueryMenu> = Req::new(READ | WRITE, 37);
pub const ENUM_FRAMESIZES: Req<FrmSizeEnum> = Req::new(READ | WRITE, 74);

/// Issues an ioctl, retrying on `EINTR`.
pub fn ioctl<T>(fd: RawFd, req: &Req<T>, arg: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: `req` was constructed for `T`, so the kernel reads and writes
        // exactly `size_of::<T>()` bytes through a valid, exclusive pointer.
        let r = unsafe { libc::ioctl(fd, req.0.into(), arg as *mut T) };
        if r != -1 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Opens a video device read-write and non-blocking.
pub fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
}

/// Lists video capture devices as `(name, path)`, in device-number order.
pub fn capture_devices() -> Vec<(String, PathBuf)> {
    let Ok(dir) = std::fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut nodes: Vec<(u32, PathBuf)> = dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let number = name.to_str()?.strip_prefix("video")?.parse().ok()?;
            Some((number, entry.path()))
        })
        .collect();
    nodes.sort();

    nodes
        .into_iter()
        .filter_map(|(_, path)| {
            let file = open(&path).ok()?;
            let mut cap = Capability::zeroed();
            ioctl(file.as_raw_fd(), &QUERYCAP, &mut cap).ok()?;
            // A UVC camera has a second node for metadata. Keep only nodes
            // that can capture and stream video.
            let caps = if cap.capabilities & CAP_DEVICE_CAPS != 0 {
                cap.device_caps
            } else {
                cap.capabilities
            };
            let wanted = CAP_VIDEO_CAPTURE | CAP_STREAMING;
            (caps & wanted == wanted).then(|| (text(&cap.card), path))
        })
        .collect()
}

/// Waits until a frame can be dequeued. Returns `Ok(false)` on timeout and
/// `ENODEV` if the device has gone.
pub fn wait_readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: `pfd` points to one valid `pollfd` and the count is one.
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

/// A running capture stream.
///
/// The application only needs the camera to be streaming (see
/// `opal::hand_back`); its preview goes through PipeWire. Reading frames,
/// and mapping the buffers they arrive in, is compiled for the hardware
/// tests only. Dropping the value stops the stream.
pub struct Capture {
    file: File,
    #[cfg(test)]
    buffers: Vec<Mapping>,
    #[cfg(test)]
    format: PixFormat,
}

impl Capture {
    /// Opens `path`, asks for `fourcc` at `size`, queues `buffers` capture
    /// buffers and starts streaming.
    ///
    /// The driver substitutes the nearest format it supports. Fails with
    /// `EBUSY` if another process is streaming from the device.
    pub fn start(
        path: &Path,
        fourcc: u32,
        (width, height): (u32, u32),
        buffers: u32,
    ) -> io::Result<Self> {
        let file = open(path)?;
        let fd = file.as_raw_fd();
        let mut pix = PixFormat::zeroed();
        (pix.width, pix.height, pix.pixelformat) = (width, height, fourcc);
        let mut format = Format::capture(pix);
        ioctl(fd, &S_FMT, &mut format)?;

        let mut request = RequestBuffers::zeroed();
        (request.count, request.type_, request.memory) =
            (buffers, BUF_TYPE_VIDEO_CAPTURE, MEMORY_MMAP);
        ioctl(fd, &REQBUFS, &mut request)?;
        #[cfg(test)]
        let mut mapped = Vec::new();
        for index in 0..request.count {
            let mut buffer = Buffer::mmap_capture(index);
            ioctl(fd, &QUERYBUF, &mut buffer)?;
            #[cfg(test)]
            mapped.push(Mapping::new(
                &file,
                buffer.offset(),
                buffer.length as usize,
            )?);
            ioctl(fd, &QBUF, &mut buffer)?;
        }
        // Constructed before `STREAMON` so that a failure there still runs
        // `drop`.
        let capture = Self {
            file,
            #[cfg(test)]
            buffers: mapped,
            #[cfg(test)]
            format: format.pix(),
        };
        let mut stream = BUF_TYPE_VIDEO_CAPTURE as i32;
        ioctl(fd, &STREAMON, &mut stream)?;
        Ok(capture)
    }

    /// Returns the format the driver chose.
    #[cfg(test)]
    pub fn format(&self) -> PixFormat {
        self.format
    }

    /// Waits until a frame can be dequeued. Returns `Ok(false)` on timeout
    /// and `ENODEV` if the device has gone.
    pub fn wait(&self, timeout_ms: i32) -> io::Result<bool> {
        wait_readable(self.file.as_raw_fd(), timeout_ms)
    }

    /// Dequeues a frame, passes it to `read`, and queues its buffer again.
    /// Returns `Ok(None)` without calling `read` if no frame is ready.
    ///
    /// `read` is given `None` for a frame the driver flagged as corrupt.
    #[cfg(test)]
    pub fn frame<R>(
        &mut self,
        read: impl FnOnce(Option<&[u8]>) -> R,
    ) -> io::Result<Option<R>> {
        let fd = self.file.as_raw_fd();
        let mut buffer = Buffer::mmap_capture(0);
        match ioctl(fd, &DQBUF, &mut buffer) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        let intact = buffer.flags & BUF_FLAG_ERROR == 0;
        // The buffer is dequeued from here until `QBUF`, so the driver is
        // not writing to it.
        let data = self
            .buffers
            .get(buffer.index as usize)
            .filter(|_| intact)
            .map(|mapping| mapping.bytes(buffer.bytesused as usize));
        let result = read(data);
        ioctl(fd, &QBUF, &mut buffer)?;
        Ok(Some(result))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let mut stream = BUF_TYPE_VIDEO_CAPTURE as i32;
        let _ = ioctl(self.file.as_raw_fd(), &STREAMOFF, &mut stream);
    }
}

/// A driver capture buffer mapped into this process.
#[cfg(test)]
struct Mapping {
    ptr: *mut libc::c_void,
    len: usize,
}

// SAFETY: the mapping is owned by this value and only read through `&self`.
#[cfg(test)]
unsafe impl Send for Mapping {}

#[cfg(test)]
impl Mapping {
    fn new(file: &File, offset: u32, len: usize) -> io::Result<Self> {
        // SAFETY: creates a new mapping at an address the kernel chooses. The
        // kernel validates the offset and length.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                libc::off_t::from(offset),
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mapping { ptr, len })
    }

    /// Returns the first `used` bytes of the buffer, clamped to its length.
    ///
    /// Only call this while the buffer is dequeued. While it is queued the
    /// driver may be writing to it.
    fn bytes(&self, used: usize) -> &[u8] {
        // SAFETY: the mapping is `len` bytes long and lives as long as `self`.
        unsafe {
            std::slice::from_raw_parts(
                self.ptr as *const u8,
                used.min(self.len),
            )
        }
    }
}

#[cfg(test)]
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the range `new` mapped.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const MEMORY_MMAP: u32 = 1;
pub const CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
pub const CAP_STREAMING: u32 = 0x0400_0000;
pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
#[cfg(test)]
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
    code[0] as u32
        | (code[1] as u32) << 8
        | (code[2] as u32) << 16
        | (code[3] as u32) << 24
}
pub const PIX_FMT_NV12: u32 = fourcc(b"NV12");
pub const PIX_FMT_YUYV: u32 = fourcc(b"YUYV");
pub const PIX_FMT_MJPEG: u32 = fourcc(b"MJPG");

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

/// `struct v4l2_format`, with only the single-plane capture member of its
/// union.
#[repr(C)]
pub struct Format {
    pub type_: u32,
    fmt: FormatUnion,
}

#[repr(C)]
union FormatUnion {
    pix: PixFormat,
    raw: [u8; 200],
    // The kernel's union contains pointers, which gives it pointer alignment.
    _align: usize,
}

impl Format {
    pub fn capture(pix: PixFormat) -> Self {
        let mut f = Self::zeroed();
        f.type_ = BUF_TYPE_VIDEO_CAPTURE;
        f.fmt.pix = pix;
        f
    }

    #[cfg(test)]
    pub fn pix(&self) -> PixFormat {
        // SAFETY: every bit pattern is a valid `PixFormat`.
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

    #[cfg(test)]
    pub fn offset(&self) -> u32 {
        // SAFETY: every bit pattern is a valid `u32`.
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
    /// For discrete sizes, `[width, height]`. Stepwise sizes use all six words.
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

/// Converts a NUL-terminated byte array from the kernel to a string.
pub fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;

    /// Expected values are from a C program built against
    /// `<linux/videodev2.h>`.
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
