//! The app's one audio thread, and the decoder it hands to the device.
//!
//! Opening a device, probing and seeking can each block, so the UI only sends
//! this thread a [`Job`] and reads the job's [`Session`] back. Every stretch of
//! playing has a session of its own: pausing, seeking or closing stops that one
//! and playing again makes another, so nothing left over from an earlier one —
//! another file's, or this file's from before a seek — can touch a later one.

use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, Decoder, DecoderOptions};
use symphonia::core::errors::{Error, SeekErrorKind};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::TimeBase;

/// How long the device is kept after the last sound, so a pause and a resume do
/// not reopen it, and an idle app neither holds it nor keeps the PC awake.
const IDLE: Duration = Duration::from_secs(5);
/// How often the thread looks at the device while it holds one.
const TICK: Duration = Duration::from_millis(100);

/// The file's bytes, shared by the buffer and whatever is decoding them.
#[derive(Clone)]
pub(super) struct Bytes(pub(super) Arc<Vec<u8>>);

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// A file being decoded, one packet at a time.
pub(super) struct Stream {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track: u32,
    time_base: TimeBase,
    /// Samples of the last packet, interleaved, and how many are used up.
    buffer: Vec<f32>,
    at: usize,
    channels: u16,
    rate: u32,
    /// After a seek, the timestamp playing starts at: the demuxer lands on a
    /// packet at or before it.
    from: u64,
}

fn reader(data: Bytes, extension: &str) -> Option<Box<dyn FormatReader>> {
    let source = MediaSourceStream::new(Box::new(Cursor::new(data)), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(extension);
    symphonia::default::get_probe()
        .format(
            &hint,
            source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()
        .map(|probed| probed.format)
}

impl Stream {
    /// Opens `data` and decodes its first packet, so a file that opens has
    /// sound in it. `None` for one that is damaged or in an unknown codec.
    pub(super) fn open(data: Bytes, extension: &str) -> Option<Self> {
        let reader = reader(data, extension)?;
        let codecs = symphonia::default::get_codecs();
        let track = reader.tracks().iter().find(|t| {
            t.codec_params.codec != CODEC_TYPE_NULL
                && codecs.get_codec(t.codec_params.codec).is_some()
        })?;
        let decoder = codecs
            .make(&track.codec_params, &DecoderOptions::default())
            .ok()?;
        let rate = track.codec_params.sample_rate?;
        let time_base = track
            .codec_params
            .time_base
            .unwrap_or_else(|| TimeBase::new(1, rate.max(1)));
        let mut stream = Self {
            track: track.id,
            time_base,
            reader,
            decoder,
            buffer: Vec::new(),
            at: 0,
            channels: 0,
            rate,
            from: 0,
        };
        matches!(stream.fill(), Ok(true)).then_some(stream)
    }

    /// Decodes on to the next packet that has something to play. `false` at
    /// the end, which is also where a file cut short ends.
    fn fill(&mut self) -> Result<bool, Error> {
        let mut skipped = None;
        loop {
            let packet = match self.reader.next_packet() {
                Ok(packet) => packet,
                // Nothing but bad packets up to the end is damage, not the end.
                Err(e) if is_end(&e) => return skipped.map_or(Ok(false), Err),
                Err(e) => return Err(e),
            };
            if packet.track_id() != self.track {
                continue;
            }
            let decoded = match self.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                // One bad packet is skipped, as players do.
                Err(e @ Error::DecodeError(_)) => {
                    skipped = Some(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let spec = *decoded.spec();
            let channels = spec.channels.count();
            if decoded.frames() == 0 || channels == 0 || spec.rate == 0 {
                continue;
            }
            let early = self.from.saturating_sub(packet.ts());
            let skip = (seconds(self.time_base, early) * f64::from(spec.rate)).round() as usize;
            if skip >= decoded.frames() {
                continue;
            }
            let mut samples = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
            samples.copy_interleaved_ref(decoded);
            self.buffer.clear();
            self.buffer.extend_from_slice(samples.samples());
            self.at = skip * channels;
            self.channels = channels as u16;
            self.rate = spec.rate;
            return Ok(true);
        }
    }

    /// Moves to `to`. `false` when there is nothing left to play from there.
    pub(super) fn seek(&mut self, to: Duration) -> Result<bool, Error> {
        if to.is_zero() {
            return Ok(true);
        }
        let target = SeekTo::Time {
            time: to.into(),
            track_id: Some(self.track),
        };
        let seeked = match self.reader.seek(SeekMode::Accurate, target) {
            Ok(seeked) => seeked,
            Err(e) if is_end(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        self.decoder.reset();
        self.from = seeked.required_ts;
        self.buffer.clear();
        self.at = 0;
        self.fill()
    }
}

/// Whether `e` is how a reader says there is no more, rather than a failure.
/// `ResetRequired` is another song chained on after the first.
fn is_end(e: &Error) -> bool {
    match e {
        Error::IoError(e) => e.kind() == std::io::ErrorKind::UnexpectedEof,
        Error::SeekError(e) => matches!(e, SeekErrorKind::OutOfRange),
        Error::ResetRequired => true,
        _ => false,
    }
}

fn seconds(base: TimeBase, ts: u64) -> f64 {
    let time = base.calc_time(ts);
    time.seconds as f64 + time.frac
}

/// How long the file plays, where that is known without decoding it. MPEG and
/// ADTS streams say so unreliably or not at all, so their packets are counted;
/// only the headers are read for that.
pub(super) fn duration(data: Bytes, extension: &str) -> Option<Duration> {
    let mut reader = reader(data, extension)?;
    let codecs = symphonia::default::get_codecs();
    let track = reader
        .tracks()
        .iter()
        .find(|t| codecs.get_codec(t.codec_params.codec).is_some())?;
    let (id, base, frames) = (
        track.id,
        track.codec_params.time_base?,
        track.codec_params.n_frames,
    );
    let frames = if matches!(extension, "mp3" | "aac") {
        let mut total = 0;
        while let Ok(packet) = reader.next_packet() {
            if packet.track_id() == id {
                total += packet.dur();
            }
        }
        total
    } else {
        frames?
    };
    let length = Duration::from_secs_f64(seconds(base, frames));
    (!length.is_zero()).then_some(length)
}

/// How a stretch of playing is getting on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Playing = 0,
    Ended = 1,
    /// No device, or the one there was has gone.
    NoDevice = 2,
    /// The decoder failed or panicked.
    Broken = 3,
    /// Paused, closed, moved or overtaken by another.
    Stopped = 4,
}

/// One stretch of playing, shared by the view that asked for it and the thread
/// that plays it.
#[derive(Default)]
pub(super) struct Session {
    position_us: AtomicU64,
    status: AtomicU8,
    #[cfg(test)]
    pub(super) sabotage: AtomicBool,
}

impl Session {
    pub(super) fn position(&self) -> Duration {
        Duration::from_micros(self.position_us.load(Ordering::Relaxed))
    }

    fn set_position(&self, at: Duration) {
        self.position_us
            .store(at.as_micros() as u64, Ordering::Relaxed);
    }

    pub(super) fn status(&self) -> Status {
        match self.status.load(Ordering::SeqCst) {
            0 => Status::Playing,
            1 => Status::Ended,
            2 => Status::NoDevice,
            3 => Status::Broken,
            _ => Status::Stopped,
        }
    }

    /// The first verdict stands.
    fn finish(&self, status: Status) {
        let _ = self.status.compare_exchange(
            Status::Playing as u8,
            status as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    pub(super) fn stop(&self) {
        self.finish(Status::Stopped);
    }

    pub(super) fn live(&self) -> bool {
        self.status() == Status::Playing
    }
}

/// A session's samples, as the device pulls them. It runs on the device's own
/// thread and ends as soon as its session is stopped.
pub(super) struct Voice {
    stream: Stream,
    session: Arc<Session>,
    volume: Arc<AtomicU32>,
    start: Duration,
    /// Frames played since `start`.
    frames: u64,
    channel: u16,
}

impl Iterator for Voice {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if !self.session.live() {
            return None;
        }
        if self.stream.at >= self.stream.buffer.len() {
            let stream = &mut self.stream;
            #[cfg(test)]
            let session = &self.session;
            let more = catch_unwind(AssertUnwindSafe(|| {
                #[cfg(test)]
                assert!(!session.sabotage.load(Ordering::SeqCst), "sabotaged");
                stream.fill()
            }));
            match more {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    self.session.finish(Status::Ended);
                    return None;
                }
                Ok(Err(e)) => {
                    log::warn!("editor: audio stopped decoding: {e}");
                    self.session.finish(Status::Broken);
                    return None;
                }
                Err(_) => {
                    log::warn!("editor: an audio decoder panicked");
                    self.session.finish(Status::Broken);
                    return None;
                }
            }
        }
        let sample = *self.stream.buffer.get(self.stream.at)?;
        self.stream.at += 1;
        self.channel += 1;
        if self.channel >= self.stream.channels {
            self.channel = 0;
            self.frames += 1;
            let played = self.frames as f64 / f64::from(self.stream.rate);
            self.session
                .set_position(self.start + Duration::from_secs_f64(played));
        }
        Some(sample * f32::from_bits(self.volume.load(Ordering::Relaxed)))
    }
}

impl rodio::Source for Voice {
    fn current_span_len(&self) -> Option<usize> {
        Some(self.stream.buffer.len())
    }

    fn channels(&self) -> rodio::ChannelCount {
        rodio::ChannelCount::new(self.stream.channels).unwrap_or(rodio::ChannelCount::MIN)
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        rodio::SampleRate::new(self.stream.rate).unwrap_or(rodio::SampleRate::MIN)
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// Where sound goes: an open device, or in tests something standing in for one.
pub(super) trait Output {
    fn play(&mut self, voice: Voice);
    /// Whether the device has gone.
    fn lost(&self) -> bool;
}

/// Opens the current default device. Called on the audio thread.
pub(super) type Opener = Box<dyn FnMut() -> Option<Box<dyn Output>> + Send>;

struct Device {
    sink: rodio::MixerDeviceSink,
    lost: Arc<AtomicBool>,
}

impl Output for Device {
    fn play(&mut self, voice: Voice) {
        self.sink.mixer().add(voice);
    }

    fn lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }
}

fn open_device() -> Option<Box<dyn Output>> {
    // Tests never make a sound, whichever one forgets to stand in for this.
    if cfg!(test) {
        return None;
    }
    let lost = Arc::new(AtomicBool::new(false));
    let report = lost.clone();
    let opened = rodio::DeviceSinkBuilder::from_default_device().and_then(|builder| {
        builder
            .with_error_callback(move |e: rodio::cpal::Error| {
                use rodio::cpal::ErrorKind;
                // A change of route counts too: unplugging headphones must
                // not carry on through the speakers.
                if !matches!(e.kind(), ErrorKind::Xrun | ErrorKind::RealtimeDenied) {
                    log::warn!("editor: the audio device failed: {e}");
                    report.store(true, Ordering::SeqCst);
                }
            })
            .open_sink_or_fallback()
    });
    match opened {
        Ok(mut sink) => {
            sink.log_on_drop(false);
            Some(Box::new(Device { sink, lost }))
        }
        Err(e) => {
            log::warn!("editor: no audio device: {e}");
            None
        }
    }
}

struct Job {
    data: Bytes,
    extension: &'static str,
    from: Duration,
    session: Arc<Session>,
}

/// The way to the audio thread, which ends when this is dropped.
pub(super) struct Player {
    jobs: mpsc::Sender<Job>,
    /// The session started last: starting another stops it.
    current: Weak<Session>,
    /// An `f32`'s bits, one setting for the app's run.
    volume: Arc<AtomicU32>,
}

impl gpui::Global for Player {}

impl Default for Player {
    fn default() -> Self {
        Self::new(Box::new(open_device), IDLE)
    }
}

impl Player {
    pub(super) fn new(open: Opener, idle: Duration) -> Self {
        let (jobs, queue) = mpsc::channel();
        let volume = Arc::new(AtomicU32::new(1f32.to_bits()));
        let shared = volume.clone();
        // Without the thread there is nobody to receive, so every send fails.
        let _ = std::thread::Builder::new()
            .name("tty7-audio".into())
            .spawn(move || run(queue, open, idle, shared));
        Self {
            jobs,
            current: Weak::new(),
            volume,
        }
    }

    pub(super) fn play(
        &mut self,
        data: Bytes,
        extension: &'static str,
        from: Duration,
    ) -> Arc<Session> {
        if let Some(previous) = self.current.upgrade() {
            previous.stop();
        }
        let session = Arc::new(Session::default());
        session.set_position(from);
        self.current = Arc::downgrade(&session);
        let job = Job {
            data,
            extension,
            from,
            session: session.clone(),
        };
        if self.jobs.send(job).is_err() {
            session.finish(Status::NoDevice);
        }
        session
    }

    pub(super) fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    pub(super) fn set_volume(&self, volume: f32) {
        self.volume
            .store(volume.clamp(0., 1.).to_bits(), Ordering::Relaxed);
    }
}

fn run(jobs: mpsc::Receiver<Job>, mut open: Opener, idle: Duration, volume: Arc<AtomicU32>) {
    let mut device: Option<Box<dyn Output>> = None;
    let mut playing: Option<Arc<Session>> = None;
    let mut quiet_since = Instant::now();
    loop {
        // With no device held there is nothing to watch.
        let job = if device.is_none() {
            match jobs.recv() {
                Ok(job) => Some(job),
                Err(_) => return,
            }
        } else {
            match jobs.recv_timeout(TICK) {
                Ok(job) => Some(job),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        };
        if device.as_ref().is_some_and(|d| d.lost()) {
            if let Some(session) = playing.take() {
                session.finish(Status::NoDevice);
            }
            device = None;
        }
        // One already overtaken by another is not worth opening.
        if let Some(job) = job.filter(|job| job.session.live()) {
            let session = job.session.clone();
            let voice = catch_unwind(AssertUnwindSafe(|| {
                let mut stream = Stream::open(job.data, job.extension).ok_or(Status::Broken)?;
                if !stream.seek(job.from).map_err(|_| Status::Broken)? {
                    return Err(Status::Ended);
                }
                Ok(Voice {
                    stream,
                    session: job.session,
                    volume: volume.clone(),
                    start: job.from,
                    frames: 0,
                    channel: 0,
                })
            }))
            .unwrap_or(Err(Status::Broken));
            match voice {
                Ok(voice) => {
                    if device.is_none() {
                        device = catch_unwind(AssertUnwindSafe(&mut open)).unwrap_or_default();
                    }
                    match &mut device {
                        Some(device) => {
                            device.play(voice);
                            playing = Some(session);
                        }
                        None => session.finish(Status::NoDevice),
                    }
                }
                Err(status) => session.finish(status),
            }
        }
        if playing.as_ref().is_some_and(|s| s.live()) {
            quiet_since = Instant::now();
        } else {
            playing = None;
            if quiet_since.elapsed() >= idle {
                device = None;
            }
        }
    }
}
