//! XLink, the protocol DepthAI devices speak on their vendor bulk interface.
//!
//! Every message is an 84-byte header, and a write carries a payload after
//! it. Both ends send requests and must answer the other's. This host runs
//! on one thread: while it waits for the answer to its own request it
//! answers whatever the device sends in between, and the rest of the time
//! it should be listening in [`Link::idle`].
//!
//! The header layout, request IDs and replies follow c1-tune by Ryan Kirkman
//! (MIT licence). Everything read from the device is treated as untrusted.

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use crate::usbfs::Pipe;

const HEADER_LENGTH: usize = 84;
/// Largest payload accepted from the device. Its replies and log lines are
/// far smaller.
const MAX_PAYLOAD: u32 = 1 << 20;
/// Packets kept for the caller before the oldest is dropped.
const MAX_RECEIVED: usize = 64;
const MAX_STREAMS: u32 = 32;

// Requests. The response to each is the same number plus eight.
const WRITE: i32 = 0;
const READ_RELEASE: i32 = 2;
const CREATE_STREAM: i32 = 3;
const CLOSE_STREAM: i32 = 4;
const PING: i32 = 5;
const RESET: i32 = 6;
const RESPONSE: i32 = 8;
const LAST_EVENT: i32 = RESET + RESPONSE;

const ACKNOWLEDGED: u32 = 1;
const KEEPALIVE: [u8; 4] = [0; 4];
const FEED_INTERVAL: Duration = Duration::from_millis(500);
/// Lines of the device's log kept before the oldest is dropped.
const MAX_LOG: usize = 64;
const FIRST_ID: i32 = 0x0b;

#[derive(Clone, PartialEq, Eq, Debug)]
struct Header {
    id: i32,
    kind: i32,
    /// Stream name, at most 63 bytes.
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

    fn encode(&self) -> [u8; HEADER_LENGTH] {
        let mut out = [0; HEADER_LENGTH];
        out[0..4].copy_from_slice(&self.id.to_le_bytes());
        out[4..8].copy_from_slice(&self.kind.to_le_bytes());
        let name = &self.name.as_bytes()[..self.name.len().min(63)];
        out[8..8 + name.len()].copy_from_slice(name);
        out[72..76].copy_from_slice(&self.stream.to_le_bytes());
        out[76..80].copy_from_slice(&self.size.to_le_bytes());
        out[80..84].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8; HEADER_LENGTH]) -> Self {
        let word = |at: usize| [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]];
        let name = &bytes[8..72];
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

/// An open link to the camera in one of its boot stages.
pub struct Link {
    pipe: Pipe,
    next_id: i32,
    /// Stream names and the number the device uses for each.
    streams: Vec<(String, u32)>,
    /// Packets the device wrote, oldest first, as `(stream, data)`.
    received: VecDeque<(u32, Vec<u8>)>,
    /// What the device printed on its log stream, oldest first.
    log: VecDeque<String>,
    /// The stream the device's watchdog is fed on, once opened.
    watchdog: Option<u32>,
    /// When the watchdog was last fed.
    fed: Instant,
    started: Instant,
}

impl Link {
    /// Start a link by checking that the device answers a ping.
    pub fn connect(pipe: Pipe, timeout: Duration) -> io::Result<Self> {
        let mut link = Self {
            pipe,
            next_id: FIRST_ID,
            streams: Vec::new(),
            received: VecDeque::new(),
            log: VecDeque::new(),
            watchdog: None,
            fed: Instant::now(),
            started: Instant::now(),
        };
        link.exchange(Header::new(PING), &[], timeout)?;
        Ok(link)
    }

    /// Create a named stream, or join it if the device already has it.
    /// Returns the number to write to.
    pub fn open_stream(&mut self, name: &str, size: u32) -> io::Result<u32> {
        let mut request = Header::new(CREATE_STREAM);
        request.name = name.to_string();
        request.stream = self.stream_number(name);
        request.size = size.next_multiple_of(64);
        // Reserve the number before asking. The device may create streams of
        // its own while this request is in flight, and must not be handed
        // the same one.
        self.name_stream(name, request.stream);
        let response = self.exchange(request, &[], Duration::from_secs(3))?;
        if response.flags & ACKNOWLEDGED == 0 {
            return Err(refused());
        }
        self.name_stream(name, response.stream);
        Ok(response.stream)
    }

    /// Write one packet and wait for the device to acknowledge it.
    pub fn write(&mut self, stream: u32, data: &[u8], timeout: Duration) -> io::Result<()> {
        let mut request = Header::new(WRITE);
        request.stream = stream;
        request.size = u32::try_from(data.len()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let response = self.exchange(request, data, timeout)?;
        if response.flags & ACKNOWLEDGED == 0 {
            return Err(refused());
        }
        Ok(())
    }

    /// Open the stream the device's watchdog listens on. From then on the
    /// link must be kept busy with [`Link::idle`] or [`Link::read`], which
    /// feed it, or the device restarts itself.
    pub fn open_watchdog(&mut self, size: u32) -> io::Result<()> {
        let stream = self.open_stream("__watchdog", size)?;
        self.watchdog = Some(stream);
        self.fed = Instant::now();
        self.write(stream, &KEEPALIVE, Duration::from_secs(1))
    }

    /// Spend `duration` answering whatever the device sends, and feeding
    /// its watchdog. The device is kept waiting until it gets its answers,
    /// so a link should spend its spare time here.
    pub fn idle(&mut self, duration: Duration) -> io::Result<()> {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.pump(deadline)?;
        }
        Ok(())
    }

    /// Wait for the device to write a packet on `stream`.
    pub fn read(&mut self, stream: u32, timeout: Duration) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(index) = self.received.iter().position(|(from, _)| *from == stream) {
                return Ok(self.received.remove(index).map(|(_, data)| data).unwrap_or_default());
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.pump(deadline)?;
        }
    }

    /// Feed the watchdog if it is due; otherwise handle one message from
    /// the device, waiting for it until `deadline` or the next feed.
    fn pump(&mut self, deadline: Instant) -> io::Result<()> {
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
            // A response nobody is waiting for any more.
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// The oldest line of the device's log not yet taken.
    pub fn take_log(&mut self) -> Option<String> {
        self.log.pop_front()
    }

    /// Stream names and numbers, for diagnosis.
    pub fn streams(&self) -> &[(String, u32)] {
        &self.streams
    }

    pub fn stream_name(&self, stream: u32) -> Option<&str> {
        let (name, _) = self.streams.iter().find(|(_, number)| *number == stream)?;
        Some(name)
    }

    /// Send a request and wait for its response, answering the device's own
    /// requests meanwhile.
    fn exchange(&mut self, mut request: Header, payload: &[u8], timeout: Duration) -> io::Result<Header> {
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

    fn send(&mut self, header: &Header, payload: &[u8], timeout: Duration) -> io::Result<()> {
        let patience = Duration::from_secs(2);
        self.pipe.write(&header.encode(), patience)?;
        if !payload.is_empty() {
            self.pipe.write(payload, timeout.max(patience))?;
        }
        Ok(())
    }

    fn read_header(&mut self, deadline: Instant) -> io::Result<Header> {
        let mut bytes = [0; HEADER_LENGTH];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // Anything shorter than a header is a zero-length packet.
            if self.pipe.read(&mut bytes, left)? != HEADER_LENGTH {
                continue;
            }
            let header = Header::decode(&bytes);
            // An implausible header means we are no longer in step with the
            // device, and nothing after it can be trusted.
            let known = (0..=LAST_EVENT).contains(&header.kind) && header.kind != RESPONSE - 1;
            if !known || (header.kind == WRITE && header.size > MAX_PAYLOAD) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            return Ok(header);
        }
    }

    /// Reply to a request from the device.
    fn answer(&mut self, request: Header) -> io::Result<()> {
        let mut reply = Header::new(request.kind + RESPONSE);
        reply.id = request.id;
        match request.kind {
            WRITE => {
                let data = self.read_payload(request.size)?;
                reply.stream = request.stream;
                reply.size = request.size;
                self.send(&reply, &[], Duration::ZERO)?;
                match self.stream_name(request.stream) {
                    Some("__timesync") => {
                        // The device asks what time it is here: any steady
                        // clock, as seconds then nanoseconds.
                        let now = self.started.elapsed();
                        let mut time = [0; 16];
                        time[..8].copy_from_slice(&now.as_secs().to_le_bytes());
                        time[8..].copy_from_slice(&u64::from(now.subsec_nanos()).to_le_bytes());
                        let mut answer = Header::new(WRITE);
                        answer.id = self.take_id();
                        answer.stream = request.stream;
                        answer.size = time.len() as u32;
                        self.send(&answer, &time, Duration::ZERO)?;
                    }
                    Some("__log") => {
                        if self.log.len() == MAX_LOG {
                            self.log.pop_front();
                        }
                        self.log.push_back(printable(&data));
                    }
                    _ => {
                        if self.received.len() == MAX_RECEIVED {
                            self.received.pop_front();
                        }
                        self.received.push_back((request.stream, data));
                    }
                }
                // Tell the device it can free its copy.
                let mut release = Header::new(READ_RELEASE);
                release.id = self.take_id();
                release.stream = request.stream;
                release.size = request.size;
                self.send(&release, &[], Duration::ZERO)
            }
            CREATE_STREAM => {
                reply.stream = self.stream_number(&request.name);
                reply.size = request.size;
                self.name_stream(&request.name, reply.stream);
                reply.name = request.name;
                self.send(&reply, &[], Duration::ZERO)
            }
            CLOSE_STREAM => {
                reply.stream = request.stream;
                self.send(&reply, &[], Duration::ZERO)
            }
            READ_RELEASE | PING | RESET => self.send(&reply, &[], Duration::ZERO),
            _ => Ok(()),
        }
    }

    fn read_payload(&mut self, size: u32) -> io::Result<Vec<u8>> {
        // `size` was checked against MAX_PAYLOAD when the header was read.
        let mut data = vec![0; size as usize];
        let mut filled = 0;
        while filled < data.len() {
            filled += self.pipe.read(&mut data[filled..], Duration::from_secs(3))?;
        }
        Ok(data)
    }

    fn name_stream(&mut self, name: &str, number: u32) {
        self.streams.retain(|(known, _)| known != name);
        self.streams.push((name.to_string(), number));
    }

    /// The number a stream already has, or the lowest one not in use.
    fn stream_number(&self, name: &str) -> u32 {
        let used = |number| self.streams.iter().any(|(_, n)| *n == number);
        match self.streams.iter().find(|(known, _)| known == name) {
            Some((_, number)) => *number,
            None => (0..MAX_STREAMS).find(|n| !used(*n)).unwrap_or(MAX_STREAMS - 1),
        }
    }

    fn take_id(&mut self) -> i32 {
        let id = self.next_id;
        self.next_id = if id == i32::MAX { FIRST_ID } else { id + 1 };
        id
    }
}

/// The readable words in a log packet, which is text among binary fields.
fn printable(data: &[u8]) -> String {
    let words = data
        .split(|byte| !byte.is_ascii_graphic())
        .filter(|word| !word.is_empty());
    let words: Vec<_> = words.map(String::from_utf8_lossy).collect();
    words.join(" ")
}

fn refused() -> io::Error {
    io::Error::from_raw_os_error(libc::ECONNREFUSED)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // No terminator and not UTF-8: still decodes.
        bytes[8..72].fill(0xff);
        assert_eq!(Header::decode(&bytes).name.chars().count(), 64);
    }

    #[test]
    fn log_packets_keep_only_their_text() {
        assert_eq!(printable(b"\x01\x00UvcDevice_Start\x00\xff ok\n"), "UvcDevice_Start ok");
        assert_eq!(printable(&[0, 1, 2]), "");
    }
}
