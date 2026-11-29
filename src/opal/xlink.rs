//! A host implementation of XLink, the protocol DepthAI devices speak on
//! their vendor bulk interface.
//!
//! Every message starts with an 84-byte header. A `WRITE` request is
//! followed by a payload. Both sides issue requests and each must answer the
//! other's.
//!
//! [`Link`] is single-threaded. While it waits for the response to one of
//! its own requests it answers requests from the device. The device blocks
//! until it is answered, so the owner should call [`Link::idle`] whenever it
//! has nothing else to do.
//!
//! The header layout, request IDs and reply sequence follow c1-tune by Ryan
//! Kirkman (MIT licence). Data read from the device is not trusted: sizes
//! are bounded and unknown message kinds end the link.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::linux::usb::{self, Pipe};

/// The transfer-oriented channel a [`Link`] runs over.
pub trait Transport {
    /// Writes all of `data` in one transfer.
    fn write(&self, data: &[u8], timeout: Duration) -> Result<(), usb::Error>;

    /// Reads one transfer of at most `buffer.len()` bytes. Returns
    /// `usb::Error::Timeout` if none arrives in time.
    fn read(
        &self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, usb::Error>;
}

impl Transport for Pipe {
    fn write(&self, data: &[u8], timeout: Duration) -> Result<(), usb::Error> {
        Pipe::write(self, data, timeout)
    }

    fn read(
        &self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, usb::Error> {
        Pipe::read(self, buffer, timeout)
    }
}

/// Why an exchange with the device failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("USB transfer failed")]
    Usb(#[source] usb::Error),
    #[error("the device did not answer in time")]
    TimedOut,
    #[error("the device refused the request")]
    Refused,
    #[error("the device sent a message that cannot be parsed")]
    Malformed,
    #[error("every stream number is in use")]
    NoFreeStream,
    #[error("the payload is too large for one message")]
    TooLong,
}

impl From<usb::Error> for Error {
    fn from(error: usb::Error) -> Self {
        match error {
            usb::Error::Timeout => Error::TimedOut,
            _ => Error::Usb(error),
        }
    }
}

const HEADER_LENGTH: usize = 84;
/// Offset and size of the NUL-padded stream name in a header.
const NAME_OFFSET: usize = 8;
const NAME_LENGTH: usize = 64;

/// Largest payload accepted from the device. RPC replies and log lines are
/// far smaller.
const MAX_PAYLOAD: u32 = 1 << 20;
/// Payloads queued for [`Link::read`] before the oldest is dropped.
const MAX_RECEIVED: usize = 64;
/// Log lines queued for [`Link::take_log`] before the oldest is dropped.
const MAX_LOG: usize = 64;
/// Longest log line kept, in bytes. The firmware's start-up lines run to a
/// few kilobytes.
const MAX_LOG_LINE: usize = 64 * 1024;
/// Stream numbers are allocated from `0..MAX_STREAMS`.
const MAX_STREAMS: u32 = 32;

// Request kinds. The response to a request has the same kind plus
// `RESPONSE`.
const WRITE: i32 = 0;
const READ_RELEASE: i32 = 2;
const CREATE_STREAM: i32 = 3;
const CLOSE_STREAM: i32 = 4;
const PING: i32 = 5;
const RESET: i32 = 6;
const RESPONSE: i32 = 8;
const LAST_KIND: i32 = RESET + RESPONSE;

/// Header flag: the request was accepted.
const ACKNOWLEDGED: u32 = 1;
/// Request IDs start here, as they do in c1-tune.
const FIRST_ID: i32 = 0x0b;

const WATCHDOG_STREAM: &str = "__watchdog";
const TIMESYNC_STREAM: &str = "__timesync";
const LOG_STREAM: &str = "__log";
const KEEPALIVE: [u8; 4] = [0; 4];
/// How often the device's watchdog is fed.
const FEED_INTERVAL: Duration = Duration::from_millis(500);
/// Timeout for writing a header, and the minimum for writing a payload.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
/// Timeout for each transfer of an incoming payload.
const PAYLOAD_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, PartialEq, Eq, Debug)]
struct Header {
    id: i32,
    kind: i32,
    /// Stream name, truncated to 63 bytes when encoded.
    name: String,
    stream: u32,
    size: u32,
    flags: u32,
}

impl Header {
    fn new(kind: i32) -> Self {
        Self {
            id: 0,
            kind,
            name: String::new(),
            stream: 0,
            size: 0,
            flags: ACKNOWLEDGED,
        }
    }

    /// Builds a response to `request`. Only the kind and ID are filled in.
    fn response_to(request: &Header) -> Self {
        Self { id: request.id, ..Self::new(request.kind + RESPONSE) }
    }

    fn encode(&self) -> [u8; HEADER_LENGTH] {
        let mut out = [0; HEADER_LENGTH];
        out[0..4].copy_from_slice(&self.id.to_le_bytes());
        out[4..8].copy_from_slice(&self.kind.to_le_bytes());
        // Leave at least one NUL terminator.
        let name =
            &self.name.as_bytes()[..self.name.len().min(NAME_LENGTH - 1)];
        out[NAME_OFFSET..NAME_OFFSET + name.len()].copy_from_slice(name);
        out[72..76].copy_from_slice(&self.stream.to_le_bytes());
        out[76..80].copy_from_slice(&self.size.to_le_bytes());
        out[80..84].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8; HEADER_LENGTH]) -> Self {
        let word = |at: usize| {
            [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]
        };
        let name = &bytes[NAME_OFFSET..NAME_OFFSET + NAME_LENGTH];
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        Self {
            id: i32::from_le_bytes(word(0)),
            kind: i32::from_le_bytes(word(4)),
            name: String::from_utf8_lossy(&name[..end]).into_owned(),
            stream: u32::from_le_bytes(word(72)),
            size: u32::from_le_bytes(word(76)),
            flags: u32::from_le_bytes(word(80)),
        }
    }
}

/// An XLink connection to the camera's bootloader or firmware.
pub struct Link<T = Pipe> {
    pipe: T,
    next_id: i32,
    /// Open streams as `(name, number)`. Holds at most `MAX_STREAMS`
    /// entries.
    streams: Vec<(String, u32)>,
    /// Payloads the device wrote, oldest first, as `(stream, data)`.
    received: VecDeque<(u32, Vec<u8>)>,
    /// Lines from the device's log stream, oldest first.
    log: VecDeque<String>,
    /// The watchdog stream, once [`Link::open_watchdog`] has opened it.
    watchdog: Option<u32>,
    /// When the watchdog was last fed.
    fed: Instant,
    /// When the link was created. Used as the clock for timesync replies.
    started: Instant,
}

impl<T: Transport> Link<T> {
    /// Creates a link and checks that the device answers a ping within
    /// `timeout`.
    pub fn connect(pipe: T, timeout: Duration) -> Result<Self, Error> {
        let now = Instant::now();
        let mut link = Self {
            pipe,
            next_id: FIRST_ID,
            streams: Vec::new(),
            received: VecDeque::new(),
            log: VecDeque::new(),
            watchdog: None,
            fed: now,
            started: now,
        };
        link.exchange(Header::new(PING), &[], timeout)?;
        Ok(link)
    }

    /// Opens a named stream, or joins it if it already exists, and returns
    /// its number.
    pub fn open_stream(&mut self, name: &str, size: u32) -> Result<u32, Error> {
        let number = self.stream_number(name).ok_or(Error::NoFreeStream)?;
        // Record the number before sending the request. The device can
        // create streams of its own while the request is in flight, and
        // those must not be allocated the same number.
        self.name_stream(name, number);
        let request = Header {
            name: name.to_string(),
            stream: number,
            size: size.next_multiple_of(64),
            ..Header::new(CREATE_STREAM)
        };
        let response = self.exchange(request, &[], Duration::from_secs(3))?;
        if response.flags & ACKNOWLEDGED == 0 {
            return Err(Error::Refused);
        }
        self.name_stream(name, response.stream);
        Ok(response.stream)
    }

    /// Writes one payload to a stream and waits for the device to
    /// acknowledge it.
    pub fn write(
        &mut self,
        stream: u32,
        data: &[u8],
        timeout: Duration,
    ) -> Result<(), Error> {
        let size = u32::try_from(data.len()).map_err(|_| Error::TooLong)?;
        let request = Header { stream, size, ..Header::new(WRITE) };
        let response = self.exchange(request, data, timeout)?;
        if response.flags & ACKNOWLEDGED == 0 {
            return Err(Error::Refused);
        }
        Ok(())
    }

    /// Opens the device's watchdog stream and feeds it once.
    ///
    /// After this the device restarts itself unless the watchdog is fed
    /// every `FEED_INTERVAL`, which [`Link::idle`] and [`Link::read`] do.
    pub fn open_watchdog(&mut self, size: u32) -> Result<(), Error> {
        let stream = self.open_stream(WATCHDOG_STREAM, size)?;
        self.watchdog = Some(stream);
        self.fed = Instant::now();
        self.write(stream, &KEEPALIVE, Duration::from_secs(1))
    }

    /// Services the link for `duration`: answers requests from the device
    /// and feeds the watchdog.
    pub fn idle(&mut self, duration: Duration) -> Result<(), Error> {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.pump(deadline)?;
        }
        Ok(())
    }

    /// Returns the next payload the device writes to `stream`, servicing the
    /// link while waiting.
    pub fn read(
        &mut self,
        stream: u32,
        timeout: Duration,
    ) -> Result<Vec<u8>, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            let queued =
                self.received.iter().position(|(from, _)| *from == stream);
            if let Some((_, data)) =
                queued.and_then(|index| self.received.remove(index))
            {
                return Ok(data);
            }
            if Instant::now() >= deadline {
                return Err(Error::TimedOut);
            }
            self.pump(deadline)?;
        }
    }

    /// Returns the oldest unread line of the device's log.
    pub fn take_log(&mut self) -> Option<String> {
        self.log.pop_front()
    }

    /// Returns the name of an open stream.
    pub fn stream_name(&self, stream: u32) -> Option<&str> {
        let (name, _) =
            self.streams.iter().find(|(_, number)| *number == stream)?;
        Some(name)
    }

    /// Feeds the watchdog if it is due. Otherwise handles at most one
    /// message from the device, waiting until `deadline` or the next feed,
    /// whichever is sooner.
    fn pump(&mut self, deadline: Instant) -> Result<(), Error> {
        let mut until = deadline;
        if let Some(stream) = self.watchdog {
            let due = self.fed + FEED_INTERVAL;
            if Instant::now() >= due {
                self.fed = Instant::now();
                return self.write(stream, &KEEPALIVE, Duration::from_secs(1));
            }
            until = until.min(due);
        }
        match self.read_header(until) {
            Ok(header) if header.kind < RESPONSE => self.answer(header),
            // A response whose request has already timed out.
            Ok(_) => Ok(()),
            Err(Error::TimedOut) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Sends a request and returns its response. Requests from the device
    /// that arrive in between are answered.
    fn exchange(
        &mut self,
        mut request: Header,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Header, Error> {
        request.id = self.take_id();
        self.send(&request, payload, timeout)?;
        let deadline = Instant::now() + timeout;
        loop {
            let header = self.read_header(deadline)?;
            if header.kind < RESPONSE {
                self.answer(header)?;
            } else if header.id == request.id {
                return Ok(header);
            }
        }
    }

    fn send(
        &mut self,
        header: &Header,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<(), Error> {
        self.pipe.write(&header.encode(), SEND_TIMEOUT)?;
        if !payload.is_empty() {
            self.pipe.write(payload, timeout.max(SEND_TIMEOUT))?;
        }
        Ok(())
    }

    fn send_header(&mut self, header: &Header) -> Result<(), Error> {
        self.send(header, &[], SEND_TIMEOUT)
    }

    /// Reads and validates the next header.
    fn read_header(&mut self, deadline: Instant) -> Result<Header, Error> {
        let mut bytes = [0; HEADER_LENGTH];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::TimedOut);
            }
            // A transfer shorter than a header is a zero-length packet
            // terminating an earlier transfer.
            if self.pipe.read(&mut bytes, left)? != HEADER_LENGTH {
                continue;
            }
            let header = Header::decode(&bytes);
            // An unknown kind or an oversized payload means the stream is
            // out of sync or the device is misbehaving. Either way nothing
            // after this point can be parsed reliably.
            let known = (0..=LAST_KIND).contains(&header.kind)
                && header.kind != RESPONSE - 1;
            if !known || (header.kind == WRITE && header.size > MAX_PAYLOAD) {
                return Err(Error::Malformed);
            }
            return Ok(header);
        }
    }

    /// Answers a request from the device.
    fn answer(&mut self, request: Header) -> Result<(), Error> {
        let mut reply = Header::response_to(&request);
        match request.kind {
            WRITE => {
                let data = self.read_payload(request.size)?;
                reply.stream = request.stream;
                reply.size = request.size;
                self.send_header(&reply)?;
                self.accept_payload(request.stream, data)?;
                // Tell the device it can free its copy of the payload.
                let release = Header {
                    id: self.take_id(),
                    stream: request.stream,
                    size: request.size,
                    ..Header::new(READ_RELEASE)
                };
                self.send_header(&release)
            }
            CREATE_STREAM => {
                match self.stream_number(&request.name) {
                    Some(number) => {
                        self.name_stream(&request.name, number);
                        reply.stream = number;
                    }
                    // The stream table is full.
                    None => reply.flags = 0,
                }
                reply.size = request.size;
                reply.name = request.name;
                self.send_header(&reply)
            }
            CLOSE_STREAM => {
                reply.stream = request.stream;
                self.send_header(&reply)
            }
            READ_RELEASE | PING | RESET => self.send_header(&reply),
            // `read_header` rejects every other kind.
            _ => Ok(()),
        }
    }

    /// Handles a payload the device wrote to `stream`.
    fn accept_payload(
        &mut self,
        stream: u32,
        data: Vec<u8>,
    ) -> Result<(), Error> {
        match self.stream_name(stream) {
            Some(TIMESYNC_STREAM) => {
                // The device is asking for the host's time. It needs a
                // monotonic clock, not wall-clock time, as two little-endian
                // u64s: seconds, then nanoseconds.
                let now = self.started.elapsed();
                let mut time = [0; 16];
                time[..8].copy_from_slice(&now.as_secs().to_le_bytes());
                time[8..].copy_from_slice(
                    &u64::from(now.subsec_nanos()).to_le_bytes(),
                );
                let answer = Header {
                    id: self.take_id(),
                    stream,
                    size: 16,
                    ..Header::new(WRITE)
                };
                // The device's response to this write is ignored by `pump`.
                self.send(&answer, &time, SEND_TIMEOUT)
            }
            Some(LOG_STREAM) => {
                if self.log.len() == MAX_LOG {
                    self.log.pop_front();
                }
                self.log.push_back(printable(&data));
                Ok(())
            }
            _ => {
                if self.received.len() == MAX_RECEIVED {
                    self.received.pop_front();
                }
                self.received.push_back((stream, data));
                Ok(())
            }
        }
    }

    fn read_payload(&mut self, size: u32) -> Result<Vec<u8>, Error> {
        // `read_header` has checked `size` against `MAX_PAYLOAD`.
        let mut data = vec![0; size as usize];
        let mut filled = 0;
        while filled < data.len() {
            filled += self.pipe.read(&mut data[filled..], PAYLOAD_TIMEOUT)?;
        }
        Ok(data)
    }

    /// Records `number` as the number of the stream called `name`.
    fn name_stream(&mut self, name: &str, number: u32) {
        self.streams.retain(|(known, _)| known != name);
        self.streams.push((name.to_string(), number));
    }

    /// Returns the number of the stream called `name`, allocating the
    /// lowest free number if it is not open. Returns `None` if every number
    /// is in use.
    fn stream_number(&self, name: &str) -> Option<u32> {
        if let Some((_, number)) =
            self.streams.iter().find(|(known, _)| known == name)
        {
            return Some(*number);
        }
        let used = |number| self.streams.iter().any(|(_, n)| *n == number);
        (0..MAX_STREAMS).find(|number| !used(*number))
    }

    fn take_id(&mut self) -> i32 {
        let id = self.next_id;
        self.next_id = if id == i32::MAX { FIRST_ID } else { id + 1 };
        id
    }
}

/// Extracts the printable words from a log payload, which mixes text with
/// binary fields, and joins them with spaces. The result is truncated to
/// `MAX_LOG_LINE` bytes.
fn printable(data: &[u8]) -> String {
    let mut line = String::new();
    let words = data
        .split(|byte| !byte.is_ascii_graphic())
        .filter(|word| !word.is_empty());
    for word in words {
        if line.len() + word.len() >= MAX_LOG_LINE {
            break;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        // `word` is ASCII, so this never replaces anything.
        line.push_str(&String::from_utf8_lossy(word));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// A fake device for the other end of a link. It answers host requests as
    /// the camera does, and can be configured to reproduce the behaviours that
    /// have caused bugs.
    #[derive(Default)]
    struct Device {
        /// Transfers waiting for the host to read.
        outgoing: RefCell<VecDeque<Vec<u8>>>,
        /// A `WRITE` header from the host whose payload has not arrived yet.
        awaiting: RefCell<Option<Header>>,
        /// Everything the host has sent.
        heard: RefCell<Vec<(Header, Vec<u8>)>>,
        /// Requests to send before the response to the host's next
        /// `CREATE_STREAM`.
        interject: RefCell<Vec<Header>>,
        /// Whether to send `READ_RELEASE` after acknowledging each host write.
        asks_release: Cell<bool>,
    }

    impl Device {
        fn say(&self, header: &Header) {
            self.outgoing.borrow_mut().push_back(header.encode().to_vec());
        }

        /// Queues an unsolicited write to the host.
        fn writes(&self, stream: u32, data: &[u8]) {
            let mut header = Header::new(WRITE);
            (header.id, header.stream, header.size) =
                (900, stream, data.len() as u32);
            self.say(&header);
            self.outgoing.borrow_mut().push_back(data.to_vec());
        }

        fn creates(name: &str) -> Header {
            let mut header = Header::new(CREATE_STREAM);
            (header.id, header.name, header.size) = (901, name.into(), 64);
            header
        }

        fn hears(&self, header: Header, payload: Vec<u8>) {
            let mut reply = Header::new(header.kind + RESPONSE);
            (reply.id, reply.stream, reply.size) =
                (header.id, header.stream, header.size);
            match header.kind {
                CREATE_STREAM => {
                    for request in self.interject.borrow_mut().drain(..) {
                        self.say(&request);
                    }
                    reply.name = header.name.clone();
                    self.say(&reply);
                }
                WRITE => {
                    self.say(&reply);
                    if self.asks_release.get() {
                        let mut release = Header::new(READ_RELEASE);
                        (release.id, release.stream, release.size) =
                            (902, header.stream, header.size);
                        self.say(&release);
                    }
                }
                PING | READ_RELEASE => self.say(&reply),
                _ => {}
            }
            self.heard.borrow_mut().push((header, payload));
        }

        /// Returns the messages of `kind` the host has sent.
        fn heard(&self, kind: i32) -> Vec<(Header, Vec<u8>)> {
            let heard = self.heard.borrow();
            heard
                .iter()
                .filter(|(header, _)| header.kind == kind)
                .cloned()
                .collect()
        }
    }

    impl Transport for &Device {
        fn write(&self, data: &[u8], _: Duration) -> Result<(), usb::Error> {
            if let Some(header) = self.awaiting.take() {
                assert_eq!(data.len(), header.size as usize, "payload length");
                self.hears(header, data.to_vec());
                return Ok(());
            }
            let header =
                Header::decode(data.try_into().expect("a header is 84 bytes"));
            if header.kind == WRITE && header.size > 0 {
                self.awaiting.replace(Some(header));
            } else {
                self.hears(header, Vec::new());
            }
            Ok(())
        }

        fn read(
            &self,
            buffer: &mut [u8],
            _: Duration,
        ) -> Result<usize, usb::Error> {
            let Some(transfer) = self.outgoing.borrow_mut().pop_front() else {
                std::thread::sleep(Duration::from_millis(1));
                return Err(usb::Error::Timeout);
            };
            assert!(
                transfer.len() <= buffer.len(),
                "the host asked for too little"
            );
            buffer[..transfer.len()].copy_from_slice(&transfer);
            Ok(transfer.len())
        }
    }

    const SOON: Duration = Duration::from_millis(100);

    fn connect(device: &Device) -> Link<&Device> {
        Link::connect(device, SOON).expect("the device answers pings")
    }

    #[test]
    fn connecting_pings_and_silence_times_out() {
        let device = Device::default();
        let link = connect(&device);
        assert_eq!(device.heard(PING).len(), 1);
        drop(link);

        // A device that accepts the ping and never responds.
        struct Mute;
        impl Transport for Mute {
            fn write(&self, _: &[u8], _: Duration) -> Result<(), usb::Error> {
                Ok(())
            }
            fn read(
                &self,
                _: &mut [u8],
                _: Duration,
            ) -> Result<usize, usb::Error> {
                Err(usb::Error::Timeout)
            }
        }
        let error =
            Link::connect(Mute, Duration::from_millis(20)).err().unwrap();
        assert!(matches!(error, Error::TimedOut), "{error:?}");
    }

    /// Regression test. The firmware creates streams of its own while the host
    /// is opening one. It used to be allocated the number the host had just
    /// requested, so a control message written to that number reached the
    /// firmware's timesync handler and crashed it.
    #[test]
    fn a_stream_the_device_creates_mid_request_gets_its_own_number() {
        let device = Device::default();
        let mut link = connect(&device);
        let first = link.open_stream("__rpc_main", 64).unwrap();
        device.interject.borrow_mut().push(Device::creates("__timesync"));
        let control = link.open_stream("control", 64).unwrap();

        let granted = device.heard(CREATE_STREAM + RESPONSE);
        let (timesync, _) = granted
            .iter()
            .find(|(header, _)| header.name == "__timesync")
            .unwrap();
        assert_ne!(timesync.stream, control);
        assert_ne!(timesync.stream, first);
        assert_eq!(link.stream_name(timesync.stream), Some("__timesync"));
        assert_eq!(link.stream_name(control), Some("control"));

        // Opening an existing stream returns the same number.
        assert_eq!(link.open_stream("control", 64).unwrap(), control);
    }

    /// Regression test. After acknowledging a command the bootloader sends
    /// `READ_RELEASE` and restarts if it gets no response. The link therefore
    /// has to be serviced after `write` returns.
    #[test]
    fn a_release_request_after_the_acknowledgement_is_answered() {
        let device = Device::default();
        device.asks_release.set(true);
        let mut link = connect(&device);
        let stream = link.open_stream("__bootloader", 64).unwrap();
        link.write(stream, &[0; 4], SOON).unwrap();
        assert_eq!(device.heard(WRITE)[0].1, [0; 4]);
        assert!(
            device.heard(READ_RELEASE + RESPONSE).is_empty(),
            "nothing has listened yet"
        );
        link.idle(Duration::from_millis(20)).unwrap();
        assert_eq!(device.heard(READ_RELEASE + RESPONSE).len(), 1);
    }

    #[test]
    fn the_clock_is_answered_on_its_own_stream() {
        let device = Device::default();
        device.interject.borrow_mut().push(Device::creates("__timesync"));
        let mut link = connect(&device);
        let control = link.open_stream("control", 64).unwrap();
        let granted = device.heard(CREATE_STREAM + RESPONSE);
        let timesync = granted
            .iter()
            .find(|(header, _)| header.name == "__timesync")
            .unwrap()
            .0
            .stream;

        device.writes(timesync, &[0; 8]);
        link.idle(Duration::from_millis(20)).unwrap();
        let answers = device.heard(WRITE);
        assert_eq!(answers.len(), 1);
        assert_eq!((answers[0].0.stream, answers[0].1.len()), (timesync, 16));
        assert_ne!(answers[0].0.stream, control);
        // The device's write is acknowledged and released, and is not queued
        // for `Link::read`.
        assert_eq!(device.heard(WRITE + RESPONSE).len(), 1);
        assert_eq!(device.heard(READ_RELEASE).len(), 1);
        let error = link.read(control, Duration::from_millis(10)).unwrap_err();
        assert!(matches!(error, Error::TimedOut), "{error:?}");
    }

    #[test]
    fn packets_are_kept_per_stream_and_the_log_apart() {
        let device = Device::default();
        device.interject.borrow_mut().push(Device::creates("__log"));
        let mut link = connect(&device);
        let rpc = link.open_stream("__rpc_main", 64).unwrap();
        let other = link.open_stream("other", 64).unwrap();
        let log = device.heard(CREATE_STREAM + RESPONSE)[0].0.stream;

        device.writes(other, b"for other");
        device.writes(log, b"\x01\x02UvcDevice_Start\x00");
        device.writes(rpc, b"reply");
        assert_eq!(link.read(rpc, SOON).unwrap(), b"reply");
        assert_eq!(link.read(other, SOON).unwrap(), b"for other");
        assert_eq!(link.take_log().as_deref(), Some("UvcDevice_Start"));
        assert_eq!(link.take_log(), None);
    }

    #[test]
    fn the_watchdog_is_fed_while_idle_and_while_waiting() {
        let device = Device::default();
        let mut link = connect(&device);
        link.open_watchdog(64).unwrap();
        let rpc = link.open_stream("__rpc_main", 64).unwrap();
        let fed = |device: &Device| {
            device
                .heard(WRITE)
                .iter()
                .filter(|(_, data)| data == &KEEPALIVE)
                .count()
        };
        assert_eq!(fed(&device), 1);
        link.idle(FEED_INTERVAL + Duration::from_millis(100)).unwrap();
        assert_eq!(fed(&device), 2);
        // The watchdog is also fed while `read` waits for a payload.
        assert!(
            link.read(rpc, FEED_INTERVAL + Duration::from_millis(100)).is_err()
        );
        assert_eq!(fed(&device), 3);
    }

    #[test]
    fn nonsense_from_the_device_ends_the_link() {
        for (kind, size) in [(7, 0), (15, 0), (-1, 0), (WRITE, MAX_PAYLOAD + 1)]
        {
            let device = Device::default();
            let mut link = connect(&device);
            let mut header = Header::new(kind);
            header.size = size;
            device.say(&header);
            let error = link.idle(Duration::from_millis(20)).unwrap_err();
            assert!(
                matches!(error, Error::Malformed),
                "kind {kind}, size {size}: {error:?}"
            );
        }
        // A payload of exactly `MAX_PAYLOAD` is accepted.
        let device = Device::default();
        let mut link = connect(&device);
        let stream = link.open_stream("big", 64).unwrap();
        device.writes(stream, &vec![7; MAX_PAYLOAD as usize]);
        assert_eq!(
            link.read(stream, SOON).unwrap().len(),
            MAX_PAYLOAD as usize
        );
    }

    #[test]
    fn a_refused_write_is_an_error() {
        // Clears `ACKNOWLEDGED` on every write response.
        struct Refusing<'a>(&'a Device);
        impl Transport for Refusing<'_> {
            fn write(
                &self,
                data: &[u8],
                timeout: Duration,
            ) -> Result<(), usb::Error> {
                self.0.write(data, timeout)?;
                let mut outgoing = self.0.outgoing.borrow_mut();
                if let Some(last) = outgoing
                    .back_mut()
                    .filter(|last| i32::from(last[4]) == WRITE + RESPONSE)
                {
                    last[80] = 0;
                }
                Ok(())
            }
            fn read(
                &self,
                buffer: &mut [u8],
                timeout: Duration,
            ) -> Result<usize, usb::Error> {
                self.0.read(buffer, timeout)
            }
        }
        let device = Device::default();
        let mut link = Link::connect(Refusing(&device), SOON).unwrap();
        let stream = link.open_stream("control", 64).unwrap();
        let error = link.write(stream, b"x", SOON).unwrap_err();
        assert!(matches!(error, Error::Refused), "{error:?}");
    }

    #[test]
    fn header_layout() {
        let header = Header {
            id: 0x0b,
            kind: CREATE_STREAM,
            name: "__bootloader".into(),
            stream: 2,
            size: 0x0050_0000,
            flags: ACKNOWLEDGED,
        };
        let bytes = header.encode();
        assert_eq!(bytes[0..8], [0x0b, 0, 0, 0, 3, 0, 0, 0]);
        assert_eq!(&bytes[8..20], b"__bootloader");
        assert!(bytes[20..72].iter().all(|&b| b == 0));
        assert_eq!(bytes[72..84], [2, 0, 0, 0, 0, 0, 0x50, 0, 1, 0, 0, 0]);
        assert_eq!(Header::decode(&bytes), header);
    }

    #[test]
    fn names_are_cut_to_fit_and_survive_bad_bytes() {
        let mut header = Header::new(CREATE_STREAM);
        header.name = "x".repeat(100);
        let mut bytes = header.encode();
        assert_eq!(Header::decode(&bytes).name.len(), 63);
        // A name with no terminator that is not valid UTF-8 still decodes.
        bytes[8..72].fill(0xff);
        assert_eq!(Header::decode(&bytes).name.chars().count(), 64);
    }

    #[test]
    fn log_packets_keep_only_their_text() {
        assert_eq!(
            printable(b"\x01\x00UvcDevice_Start\x00\xff ok\n"),
            "UvcDevice_Start ok"
        );
        assert_eq!(printable(&[0, 1, 2]), "");
    }

    /// The stream table and log lines grow with what the device sends, so both
    /// are bounded.
    #[test]
    fn a_device_cannot_grow_the_stream_table_or_a_log_line_without_limit() {
        let device = Device::default();
        let mut link = connect(&device);
        for index in 0..MAX_STREAMS + 8 {
            device.say(&Device::creates(&format!("stream-{index}")));
        }
        link.idle(Duration::from_millis(50)).unwrap();
        let replies = device.heard(CREATE_STREAM + RESPONSE);
        let granted: Vec<u32> = replies
            .iter()
            .filter(|(header, _)| header.flags & ACKNOWLEDGED != 0)
            .map(|(header, _)| header.stream)
            .collect();
        assert_eq!(granted, (0..MAX_STREAMS).collect::<Vec<_>>());
        assert_eq!(replies.len() as u32, MAX_STREAMS + 8);
        assert_eq!(link.streams.len() as u32, MAX_STREAMS);
        // The host cannot open a stream either once the table is full.
        let error = link.open_stream("one-more", 64).unwrap_err();
        assert!(matches!(error, Error::NoFreeStream), "{error:?}");
        // An existing stream can still be joined.
        assert_eq!(link.open_stream("stream-3", 64).unwrap(), 3);

        let long = printable(&b"word ".repeat(MAX_LOG_LINE));
        assert!(
            long.len() <= MAX_LOG_LINE && long.len() > MAX_LOG_LINE - 8,
            "{}",
            long.len()
        );
        assert!(long.ends_with("word"));
    }
}
