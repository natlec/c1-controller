//! The session with running firmware: starting the webcam pipeline,
//! keeping the firmware serviced, and applying settings.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[cfg(test)]
use super::faults;
use super::rpc::{self, Value};
use super::stage::listed;
use super::xlink::Link;
use super::{Error, GRACE, POLL_PAUSE, control, pipeline, trace};
use crate::linux::usbfs::{self, Device};
use crate::settings::Settings;

/// Logged by the firmware when its camera subsystem has started, normally
/// about 0.3 s after the pipeline starts.
const CAMERA_STARTED: &str = "Starting Guzzi command handling";
/// How long [`Session::start`] waits for `CAMERA_STARTED`.
const STARTED_WITHIN: Duration = Duration::from_secs(3);
/// Logged by the firmware when a host starts a UVC stream.
pub(super) const STREAM_STARTED: &str = "UvcDevice_Start";
/// Delays after `STREAM_STARTED` at which the settings are re-sent. The
/// sensor ignores commands until it has started, which takes a variable
/// time, so they are sent twice. The delays are c1-tune's.
const RESEND_AFTER: [Duration; 2] =
    [Duration::from_millis(800), Duration::from_millis(2500)];
/// Log lines kept for [`Session::take_log`] before the oldest is dropped.
const MAX_LOG: usize = 64;

/// A connection to running firmware with a webcam pipeline started.
pub struct Session {
    link: Link,
    /// Stream number for RPC requests and replies.
    rpc: u32,
    /// Stream number for camera control messages.
    control: u32,
    /// The settings most recently requested.
    settings: Settings,
    resend: Resend,
    log: VecDeque<String>,
}

impl Session {
    /// Connects to newly loaded firmware and starts the webcam pipeline with
    /// `settings`.
    ///
    /// The firmware image must have been patched to advertise the same
    /// output size (see `image::patch_frame_sizes`). The firmware's
    /// watchdog reboots it unless [`Session::idle`] is called at least
    /// twice a second from here on.
    pub fn start(
        firmware: &Device,
        settings: &Settings,
    ) -> Result<Self, Error> {
        // Newly started firmware can reject its first transfers. Retry
        // while it is still on the bus.
        let connect = || {
            #[cfg(test)]
            faults::connection()?;
            let pipe = usbfs::open(firmware)?.claim_bulk(0)?;
            let mut link = Link::connect(pipe, Duration::from_secs(3))?;
            link.open_watchdog(128)?;
            let rpc = link.open_stream("__rpc_main", 5 << 20)?;
            let control = link.open_stream("control", 5 << 20)?;
            Ok((link, rpc, control))
        };
        let (link, rpc, control) =
            retrying(GRACE, || listed(firmware), connect)
                .map_err(|error| Error::Connect(Box::new(error)))?;
        let mut session = Self {
            link,
            rpc,
            control,
            settings: *settings,
            resend: Resend::default(),
            log: VecDeque::new(),
        };

        let camera =
            pipeline::Camera::opal(control::initial(settings), settings.size());
        session
            .request(pipeline::schema_request(&camera), "setPipelineSchema")?;
        // The reply is msgpack `[1, 2, 1, [built, message]]`: bytes 4 and 5
        // are the inner array header and the boolean `true`.
        let built = session.call("buildPipeline", Vec::new())?;
        if built.get(4..6) != Some(&[0x92, 0xc3]) {
            return Err(refusal(
                "buildPipeline",
                built.get(6..).unwrap_or_default(),
            ));
        }
        session.call("startPipeline", Vec::new())?;

        // A successful reply does not mean the camera subsystem started.
        let asked = Instant::now();
        let mut started = false;
        while !started && asked.elapsed() < STARTED_WITHIN {
            session.link.idle(POLL_PAUSE)?;
            started = session.collect_log(Instant::now());
        }
        #[cfg(test)]
        let started = started && !faults::stalled_start();
        trace(|| {
            format!(
                "camera subsystem started: {started}, after {:.2} s",
                asked.elapsed().as_secs_f32()
            )
        });
        if !started {
            return Err(Error::Stalled);
        }
        Ok(session)
    }

    /// Returns the settings most recently requested.
    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Applies new focus and white balance settings, sending a control
    /// message for each group that changed.
    ///
    /// The firmware drops control messages unless a host is streaming
    /// video. The session keeps the settings and re-sends them when a stream
    /// starts (see [`Session::idle`]).
    pub fn set(&mut self, settings: &Settings) -> Result<(), Error> {
        let old = std::mem::replace(&mut self.settings, *settings);
        if (old.auto_focus, old.lens_position)
            != (settings.auto_focus, settings.lens_position)
        {
            self.send(&control::focus(settings))?;
        }
        if (old.auto_white_balance, old.white_balance)
            != (settings.auto_white_balance, settings.white_balance)
        {
            self.send(&control::white_balance(settings))?;
        }
        Ok(())
    }

    /// Services the firmware for `duration`: feeds its watchdog, answers
    /// its requests, and re-sends the settings after a stream has started.
    pub fn idle(&mut self, duration: Duration) -> Result<(), Error> {
        self.link.idle(duration)?;
        let now = Instant::now();
        self.collect_log(now);
        while self.resend.due(now) {
            self.send(&control::all(&self.settings))?;
        }
        Ok(())
    }

    /// Returns the oldest unread line of the firmware's log.
    pub fn take_log(&mut self) -> Option<String> {
        self.log.pop_front()
    }

    /// Moves new log lines from the link into `self.log`, scheduling a
    /// re-send if a stream started. Returns whether `CAMERA_STARTED` was
    /// among them.
    fn collect_log(&mut self, now: Instant) -> bool {
        let mut started = false;
        while let Some(line) = self.link.take_log() {
            started |= line.contains(CAMERA_STARTED);
            if line.contains(STREAM_STARTED) {
                self.resend.video_started(now);
            }
            if self.log.len() == MAX_LOG {
                self.log.pop_front();
            }
            self.log.push_back(line);
        }
        started
    }

    /// Calls the firmware function `name` and returns the msgpack reply.
    fn call(
        &mut self,
        name: &'static str,
        arguments: Vec<Value>,
    ) -> Result<Vec<u8>, Error> {
        self.request(rpc::request(name, arguments), name)
    }

    /// Sends an encoded RPC request and returns the reply. `name` is only
    /// used in the error.
    fn request(
        &mut self,
        request: Vec<u8>,
        name: &'static str,
    ) -> Result<Vec<u8>, Error> {
        self.link.write(self.rpc, &request, Duration::from_secs(3))?;
        let reply = self.link.read(self.rpc, Duration::from_secs(15))?;
        if !rpc::succeeded(&reply) {
            return Err(refusal(name, reply.get(4..).unwrap_or_default()));
        }
        Ok(reply)
    }

    fn send(&mut self, message: &[u8]) -> Result<(), Error> {
        Ok(self.link.write(self.control, message, Duration::from_secs(2))?)
    }
}

/// The times at which the settings are due to be re-sent.
#[derive(Default)]
struct Resend([Option<Instant>; 2]);

impl Resend {
    /// Schedules a re-send at each of `RESEND_AFTER`, replacing any that
    /// were pending.
    fn video_started(&mut self, now: Instant) {
        self.0 = RESEND_AFTER.map(|delay| Some(now + delay));
    }

    /// Returns whether a re-send is due, and clears it.
    fn due(&mut self, now: Instant) -> bool {
        let due =
            self.0.iter_mut().find(|time| time.is_some_and(|time| now >= time));
        due.map(|time| *time = None).is_some()
    }
}

/// Builds an error from an RPC reply, including any text in it.
fn refusal(call: &'static str, reply: &[u8]) -> Error {
    let text: String = reply
        .iter()
        .filter(|byte| byte.is_ascii_graphic() || **byte == b' ')
        .map(|&byte| char::from(byte))
        .collect();
    Error::Refused { call, text }
}

/// The pause between attempts in [`retrying`].
const RETRY_PAUSE: Duration = Duration::from_millis(100);

/// Calls `attempt` until it succeeds, fails with a non-transient error, or
/// `patience` runs out. `worth_it` is checked before each retry and stops
/// the loop when it returns false. The last error is returned unchanged.
fn retrying<T>(
    patience: Duration,
    mut worth_it: impl FnMut() -> bool,
    mut attempt: impl FnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    let deadline = Instant::now() + patience;
    loop {
        match attempt() {
            Err(error)
                if error.transient()
                    && Instant::now() < deadline
                    && worth_it() =>
            {
                std::thread::sleep(RETRY_PAUSE);
            }
            done => return done,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    /// The OS error code a failed `retrying` ended with.
    fn code(outcome: Result<(), Error>) -> Option<i32> {
        outcome.unwrap_err().os().and_then(io::Error::raw_os_error)
    }

    fn error(code: i32) -> Error {
        Error::Usb(io::Error::from_raw_os_error(code))
    }

    #[test]
    fn settings_are_sent_again_twice_after_video_starts() {
        let start = Instant::now();
        let after = |milliseconds| start + Duration::from_millis(milliseconds);
        let mut resend = Resend::default();
        assert!(
            !resend.due(after(10_000)),
            "nothing is due before video has started"
        );

        resend.video_started(start);
        assert!(!resend.due(after(799)));
        assert!(resend.due(after(800)));
        assert!(!resend.due(after(2499)), "the first is not sent twice");
        assert!(resend.due(after(2500)));
        assert!(!resend.due(after(60_000)));

        // A second start before the later re-send is due replaces both.
        resend.video_started(start);
        assert!(resend.due(after(1000)));
        resend.video_started(after(1000));
        assert!(!resend.due(after(1700)));
        assert!(resend.due(after(1800)));
        // If both are overdue, both are sent.
        assert!(resend.due(after(60_000)));
        assert!(!resend.due(after(60_000)));
    }

    #[test]
    fn a_refusal_or_three_is_ridden_out() {
        let mut attempts = 0;
        let outcome = retrying(
            Duration::from_secs(5),
            || true,
            || {
                attempts += 1;
                if attempts <= 3 {
                    Err(error(libc::ESHUTDOWN))
                } else {
                    Ok(attempts)
                }
            },
        );
        assert_eq!(outcome.unwrap(), 4);
    }

    #[test]
    fn a_lasting_failure_is_not_tried_again() {
        let mut attempts = 0;
        let outcome: Result<(), Error> = retrying(
            Duration::from_secs(5),
            || true,
            || {
                attempts += 1;
                Err(error(libc::EINVAL))
            },
        );
        assert_eq!((code(outcome), attempts), (Some(libc::EINVAL), 1));
    }

    #[test]
    fn trying_stops_when_time_is_up_or_the_device_has_gone() {
        let began = Instant::now();
        let mut attempts = 0;
        let outcome: Result<(), Error> = retrying(
            Duration::from_millis(350),
            || true,
            || {
                attempts += 1;
                Err(error(libc::ESHUTDOWN))
            },
        );
        // The underlying error is returned, not a generic timeout.
        assert_eq!(code(outcome), Some(libc::ESHUTDOWN));
        assert!((3..=5).contains(&attempts), "{attempts} attempts");
        assert!(began.elapsed() < Duration::from_secs(1));

        let mut attempts = 0;
        let mut present = 2;
        let gone = || {
            present -= 1;
            present > 0
        };
        let outcome: Result<(), Error> =
            retrying(Duration::from_secs(5), gone, || {
                attempts += 1;
                Err(error(libc::ENODEV))
            });
        assert_eq!((code(outcome), attempts), (Some(libc::ENODEV), 2));
    }
}
