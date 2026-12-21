// made by CasualArclamp
//! The DecAero receiver engine.
//!
//! One front end thread reads the input in blocks, keeps the spectrum and the
//! waterfall rows, and hands every block (shared, not copied) to a worker
//! thread per carrier, as DecSAT's engine does. A carrier watcher on the
//! averaged spectrum starts a worker on anything new, and a P channel's
//! C-channel assignments start one where a call is about to appear: that is
//! "voice follow".

pub mod channel;
mod corr;
pub mod decsat;
pub mod feed;
pub mod iqrec;
pub mod net;
pub mod scanner;
pub mod smgui;
pub mod stdc;
pub mod survey;
pub mod zoom;

use channel::{ChannelId, ChannelStatus, Event, Kind, Request};
use num_complex::Complex32;
use rustfft::FftPlanner;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The widest vector unit the DSP loops use on this CPU (SSE2, AVX2 or AVX-512).
pub fn vector_level() -> &'static str {
    decaero_dsp::simd::vector_level()
}

/// Where samples come from.
pub trait Source: Send {
    fn rate(&self) -> f64;
    /// Up to `n` samples; `None` at the end.
    fn read(&mut self, n: usize) -> Option<Vec<Complex32>>;
    fn describe(&self) -> String;
    /// A live source cannot be made to wait: a slow worker loses blocks.
    fn live(&self) -> bool {
        false
    }
    /// One real signal rather than I and Q (a receiver's audio): the lower
    /// half of the band is then only the mirror image of the upper.
    fn real(&self) -> bool {
        false
    }
    /// Tune a radio to a new centre frequency (nothing for a recording).
    fn tune(&mut self, _center_hz: f64) {}
    /// The controls a server hands out for its radio (an SDR++ server's
    /// menu), if they are not the ones numbered `seen`: (number, controls).
    fn menu(&self, _seen: u64) -> Option<(u64, Vec<smgui::Widget>)> {
        None
    }
    /// One of those controls was changed.
    fn menu_action(&mut self, _id: &str, _value: &smgui::Value) {}
}

/// A recording played from memory.
pub struct FileSource {
    name: String,
    rate: f64,
    samples: Vec<Complex32>,
    pos: usize,
    pub repeat: bool,
    real: bool,
}

impl FileSource {
    pub fn open(path: &std::path::Path, repeat: bool) -> std::io::Result<Self> {
        let rec = decaero_dsp::wav::read(path)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("recording")
            .to_string();
        Ok(Self {
            name,
            rate: rec.sample_rate,
            real: rec.real,
            samples: rec.samples,
            pos: 0,
            repeat,
        })
    }
}

impl Source for FileSource {
    fn rate(&self) -> f64 {
        self.rate
    }
    fn read(&mut self, n: usize) -> Option<Vec<Complex32>> {
        if self.pos >= self.samples.len() {
            if !self.repeat || self.samples.is_empty() {
                return None;
            }
            self.pos = 0;
        }
        let end = (self.pos + n).min(self.samples.len());
        let out = self.samples[self.pos..end].to_vec();
        self.pos = end;
        Some(out)
    }
    fn describe(&self) -> String {
        format!("{} · {:.0} kS/s", self.name, self.rate / 1e3)
    }
    fn real(&self) -> bool {
        self.real
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub fft_size: usize,
    /// Play a file at the speed it was recorded (otherwise as fast as the
    /// workers take it).
    pub realtime: bool,
    /// Centre frequency of the input in Hz, 0 if unknown. Needed to follow a
    /// P channel's voice assignments.
    pub center_hz: f64,
    /// Start a decoder on every new carrier and every assignment.
    pub follow: bool,
    /// Follow only inside this part of the band (Hz from the centre).
    pub follow_range: Option<(f64, f64)>,
    /// Where the voice frames of 21000 bit/s calls are written as they come
    /// (before the speech decoder), a file a call; nowhere if `None`.
    pub raw_voice_dir: Option<std::path::PathBuf>,
    /// The input is a receiver whose oscillator wanders (an RTL-SDR): the
    /// slow channels' carrier phase is measured more often
    /// (`decaero_dsp::demod::set_noisy_oscillator`).
    pub noisy_oscillator: bool,
    /// Write every such call's frames; if not, only those of calls that
    /// are not speech (fax, data).
    pub raw_voice_all: bool,
    /// dB over the floor a carrier must reach to be given a decoder.
    pub carrier_db: f32,
    /// Where decoded messages and positions are sent on to.
    pub feeds: feed::FeedOptions,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            fft_size: 8192,
            realtime: true,
            center_hz: 0.0,
            follow: true,
            follow_range: None,
            raw_voice_dir: None,
            noisy_oscillator: false,
            raw_voice_all: false,
            carrier_db: 4.0,
            feeds: feed::FeedOptions::default(),
        }
    }
}

/// One line of the message log.
#[derive(Debug, Clone)]
pub struct LogLine {
    pub seq: u64,
    pub seconds: f64,
    pub channel: ChannelId,
    pub kind: Kind,
    pub aes: Option<u32>,
    pub ges: Option<u8>,
    pub title: String,
    pub text: String,
    /// True for ACARS and other user data (the Messages tab), false for
    /// signalling units.
    pub message: bool,
}

/// Waterfall rows made from each block of samples (a block is a twentieth
/// of a second).
const ROWS_PER_BLOCK: usize = 3;

/// One voice call, for the calls table and the activity map.
#[derive(Debug, Clone)]
pub struct Call {
    pub channel: ChannelId,
    pub carrier_hz: f64,
    pub aes: Option<u32>,
    pub ges: Option<u8>,
    pub start_s: f64,
    pub end_s: Option<f64>,
    pub frames: u64,
    /// The last call progress unit seen on the call's channel.
    pub progress: Option<decaero_core::su::CallProgress>,
    /// The last power change asked of the aircraft (a status report), dB,
    /// and the last cause given (a result report).
    pub eirp_db: Option<i8>,
    pub cause: Option<decaero_core::su::Cause>,
    /// What the P channel announced for this aircraft's call (calls from
    /// the ground only: an aircraft's own request is not heard here).
    pub service: Option<decaero_core::su::Announcement>,
}

/// How close to a carrier at `bit_rate` another of its kind can sit: half
/// the spacing of their channels (the slow P and R/T channels are on a
/// 2.5 kHz raster but narrow, the voice channels 5 kHz apart, the 21000 bit/s
/// one is two and a half times as wide).
fn half_raster(bit_rate: u32) -> f64 {
    match bit_rate {
        0..=1200 => 900.0,
        21_000 => 7000.0,
        _ => 2500.0,
    }
}

/// The bit rate a channel runs at, for [`half_raster`] (a correction carrier
/// is about as wide as a voice carrier).
fn kind_rate(s: &ChannelStatus) -> u32 {
    match s.kind {
        Kind::P(r) | Kind::Rt(r) => r,
        Kind::C if s.wide => 21_000,
        _ => 8400,
    }
}

/// The voice channel a call release is for: a release heard on a voice
/// channel is for that channel, one heard on a P channel for the call that
/// aircraft is on (with the same call reference, where the call has shown
/// one). `None` for any other unit.
fn released_channel(
    kind: Kind,
    channel: ChannelId,
    bytes: &[u8; decaero_core::pframe::SU_BYTES],
    calls: &[Call],
) -> Option<ChannelId> {
    let p = decaero_core::su::call_progress(bytes).filter(|p| p.report == 5)?;
    if kind == Kind::C {
        return Some(channel);
    }
    calls
        .iter()
        .rev()
        .filter(|c| c.end_s.is_none() && c.aes == Some(p.aes))
        .find(|c| c.progress.is_none_or(|q| q.call_ref == p.call_ref))
        .map(|c| c.channel)
}

/// A snapshot for the GUI.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub source: String,
    pub rate: f64,
    pub center_hz: f64,
    /// Averaged spectrum in dB, lowest frequency first.
    pub spectrum_db: Vec<f32>,
    pub floor_db: f32,
    pub row_seq: u64,
    pub seconds: f64,
    pub ended: bool,
    pub paused: bool,
    pub channels: Vec<ChannelStatus>,
    pub calls: Vec<Call>,
    pub log_seq: u64,
    /// Blocks a live input could not hand to a busy worker.
    pub dropped_blocks: u64,
    /// Front end load, share of one core.
    pub load: f32,
    pub listening: Option<ChannelId>,
    /// The input is one real signal: only the upper half of the band counts.
    pub real: bool,
    /// A radio or a network input, which can be tuned (a recording cannot).
    pub live: bool,
    /// The radio's controls as an SDR++ server hands them out, numbered so
    /// a change is seen.
    pub menu: Vec<smgui::Widget>,
    pub menu_seq: u64,
    /// An I/Q recording being made: its file and its length in seconds.
    /// When it ends, `iq_note` says where it went (or why it failed).
    pub iq_recording: Option<(std::path::PathBuf, f64)>,
    pub iq_note: String,
    /// The satellites the system table has named, by number, with when
    /// each was last heard (seconds into the input).
    pub satellites: Vec<(decaero_core::su::Satellite, f64)>,
    /// How the feeds out are doing.
    pub feeds: feed::FeedCounts,
    /// The averaged spectrum again, finer, for the part of the band on
    /// screen when that is zoomed in past `spectrum_db`'s bins.
    pub zoom: Option<zoom::ZoomRow>,
}

/// One row of the waterfall: the whole band (dB, lowest frequency first)
/// and, zoomed in, the part on screen again at a finer resolution.
#[derive(Debug, Clone)]
pub struct Row {
    pub db: Vec<f32>,
    pub zoom: Option<zoom::ZoomRow>,
}

pub enum Command {
    /// Start a decoder on whatever Aero carrier lies within `width_hz`
    /// around this offset from the centre: it works out the bit rate itself.
    Add {
        offset_hz: f64,
        width_hz: f64,
    },
    Remove(ChannelId),
    Listen(Option<ChannelId>),
    Scan(bool),
    Follow(bool),
    /// Follow only inside this part of the band (Hz from the centre), or
    /// everywhere again.
    FollowRange(Option<(f64, f64)>),
    Pause(bool),
    SetCenter(f64),
    /// Start recording this part of the band (Hz from the centre) as I/Q to
    /// this file, or stop the recording being made.
    RecordIq(Option<(std::path::PathBuf, f64, f64)>),
    /// A control of the server's menu was changed.
    Menu {
        id: String,
        value: smgui::Value,
    },
    /// Change where the feeds go.
    Feeds(feed::FeedOptions),
    /// What the window shows: this part of the band (Hz from the centre)
    /// across this many screen pixels. The engine makes a finer spectrum of
    /// it when the band's own bins are wider than a pixel.
    Show {
        lo_hz: f64,
        hi_hz: f64,
        pixels: usize,
    },
}

/// End the I/Q recording, if one is being made, and say where it went.
fn iq_stop(iq: &mut Option<iqrec::IqRecorder>, shared: &Shared) {
    if let Some(r) = iq.take() {
        let (rate, seconds) = (r.rate(), r.seconds());
        let note = match r.finish() {
            Ok(path) => format!(
                "I/Q saved: {} ({seconds:.0} s at {rate} S/s)",
                path.display()
            ),
            Err(e) => format!("I/Q recording failed: {e}"),
        };
        let mut v = shared.view.lock().unwrap();
        v.iq_recording = None;
        v.iq_note = note;
    }
}

/// A voice frame came on this channel: its call goes on, or a new one begins.
fn note_call(calls: &mut Vec<Call>, workers: &[Worker], channel: ChannelId) {
    match calls
        .iter_mut()
        .rev()
        .find(|c| c.channel == channel && c.end_s.is_none())
    {
        Some(c) => c.frames += 1,
        None => {
            let (carrier_hz, start_s) = workers
                .iter()
                .find(|w| w.id == channel)
                .map(|w| w.status.lock().unwrap())
                .map(|s| (s.carrier_hz, s.last_good_s))
                .unwrap_or((0.0, 0.0));
            calls.push(Call {
                channel,
                carrier_hz,
                aes: None,
                ges: None,
                start_s,
                end_s: None,
                frames: 1,
                progress: None,
                eirp_db: None,
                cause: None,
                service: None,
            });
        }
    }
}

/// The voice frames of 21000 bit/s calls, kept as they come: one file a
/// call, 24 octets a frame, 50 frames a second.
struct RawVoice {
    dir: Option<std::path::PathBuf>,
    all: bool,
    /// Calls announced on the P channel lately, with when (s).
    announced: Vec<(decaero_core::su::Announcement, f64)>,
    files: std::collections::HashMap<ChannelId, std::fs::File>,
}

impl RawVoice {
    fn write(&mut self, channel: ChannelId, workers: &[Worker], frames: &[[u8; 24]]) {
        use std::io::Write;
        let Some(dir) = &self.dir else { return };
        let file = self.files.entry(channel).or_insert_with(|| {
            let khz = workers
                .iter()
                .find(|w| w.id == channel)
                .map_or(0.0, |w| w.status.lock().unwrap().carrier_hz / 1e3);
            let unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let _ = std::fs::create_dir_all(dir);
            let path = dir.join(format!("voice21k_{unix}_{khz:+.1}kHz.bin"));
            // If it cannot be made the frames go nowhere, quietly.
            std::fs::File::create(&path)
                .or_else(|_| std::fs::File::create(if cfg!(windows) { "NUL" } else { "/dev/null" }))
                .expect("the null device opens")
        });
        for f in frames {
            let _ = file.write_all(f);
        }
    }
}

struct Worker {
    id: ChannelId,
    offset_hz: f64,
    width_hz: f64,
    tx: SyncSender<Arc<Vec<Complex32>>>,
    status: Arc<Mutex<ChannelStatus>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    closed: bool,
    /// The bit rate the deep scan named, the worker then starting on the
    /// carrier at once.
    named: Option<u32>,
    /// A voice channel a P channel has assigned (exactly where it is).
    assigned: bool,
}

struct Shared {
    view: Mutex<View>,
    rows: Mutex<VecDeque<(u64, Row)>>,
    log: Mutex<VecDeque<LogLine>>,
    /// Inmarsat-C messages, oldest first.
    stdc: Mutex<VecDeque<stdc::StdcMessage>>,
    commands: Mutex<Vec<Command>>,
    /// Decoded audio of the channel being listened to, 8 kHz.
    audio: Mutex<VecDeque<i16>>,
    /// Voice for the recorder: (channel, samples), drained by the app.
    recorded: Mutex<Vec<(ChannelId, Vec<i16>)>>,
    stop: AtomicBool,
}

pub struct Engine {
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(source: Box<dyn Source>, options: Options) -> Self {
        // Before any decoder is made. (One setting for the program: there is
        // one input at a time.)
        decaero_dsp::demod::set_noisy_oscillator(options.noisy_oscillator);
        let shared = Arc::new(Shared {
            view: Mutex::new(View {
                source: source.describe(),
                rate: source.rate(),
                center_hz: options.center_hz,
                live: source.live(),
                ..View::default()
            }),
            rows: Mutex::new(VecDeque::new()),
            log: Mutex::new(VecDeque::new()),
            stdc: Mutex::new(VecDeque::new()),
            commands: Mutex::new(Vec::new()),
            audio: Mutex::new(VecDeque::new()),
            recorded: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        });
        let s = shared.clone();
        let join = std::thread::Builder::new()
            .name("front-end".into())
            .spawn(move || front_end(source, options, s))
            .expect("start the front end thread");
        Self {
            shared,
            join: Some(join),
        }
    }

    pub fn view(&self) -> View {
        self.shared.view.lock().unwrap().clone()
    }

    /// Waterfall rows newer than `after` (dB, lowest frequency first).
    pub fn rows_after(&self, after: u64) -> Vec<(u64, Row)> {
        self.shared
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|(seq, _)| *seq > after)
            .cloned()
            .collect()
    }

    /// Log lines newer than `after`.
    pub fn log_after(&self, after: u64) -> Vec<LogLine> {
        self.shared
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.seq > after)
            .cloned()
            .collect()
    }

    /// Inmarsat-C messages newer than `after` (their `seq`).
    pub fn stdc_after(&self, after: u64) -> Vec<stdc::StdcMessage> {
        self.shared
            .stdc
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.seq > after)
            .cloned()
            .collect()
    }

    pub fn send(&self, command: Command) {
        self.shared.commands.lock().unwrap().push(command);
    }

    /// Take up to `max` samples of the listened channel's audio (8 kHz).
    pub fn take_audio(&self, max: usize) -> Vec<i16> {
        let mut a = self.shared.audio.lock().unwrap();
        let n = max.min(a.len());
        a.drain(..n).collect()
    }

    /// A handle the audio callback can pull from without the engine.
    pub fn audio_tap(&self) -> AudioTap {
        AudioTap {
            shared: self.shared.clone(),
        }
    }

    /// Voice decoded since the last call, per channel, for the recorder.
    pub fn take_recorded(&self) -> Vec<(ChannelId, Vec<i16>)> {
        std::mem::take(&mut *self.shared.recorded.lock().unwrap())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Lets the sound card's callback fetch audio (it must not block for long).
#[derive(Clone)]
pub struct AudioTap {
    shared: Arc<Shared>,
}

impl AudioTap {
    /// Pop one 8 kHz sample, if there is one.
    pub fn pop(&self) -> Option<i16> {
        self.shared.audio.lock().ok()?.pop_front()
    }
    pub fn buffered(&self) -> usize {
        self.shared.audio.lock().map(|a| a.len()).unwrap_or(0)
    }
}

fn front_end(mut source: Box<dyn Source>, mut options: Options, shared: Arc<Shared>) {
    let rate = source.rate();
    let block_len = (rate / 20.0) as usize;
    // No longer than about two blocks, so a narrow input (a receiver's audio)
    // still gets several waterfall rows a second.
    // Bins of about 60 Hz whatever the rate, so a 600 bit/s carrier is a
    // clear lump from a radio at several MS/s too.
    let wanted = ((rate / 60.0) as usize)
        .next_power_of_two()
        .clamp(options.fft_size, 1 << 16);
    let n = wanted.min(block_len.next_power_of_two()).max(256);
    let mut fft_in: Vec<Complex32> = Vec::new();
    let fft = FftPlanner::<f32>::new().plan_fft_forward(n);
    let window: Vec<f32> = (0..n)
        .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos())
        .collect();
    let mut buf = vec![Complex32::default(); n];
    let mut average = vec![0f32; n];
    let mut have_average = false;
    // The part of the band on screen, and the finer spectrum of it.
    let mut shown: Option<(f64, f64, usize)> = None;
    let mut zoom: Option<zoom::Zoom> = None;
    let base_s = n as f64 / rate;

    let (event_tx, event_rx) = mpsc::channel::<Event>();
    let mut workers: Vec<Worker> = Vec::new();
    // Places that turned out not to be Aero: (offset, seconds when tried).
    let mut rejected: Vec<(f64, f64)> = Vec::new();
    // Places the deep scan named where nothing then decoded.
    let mut scan_rejected: Vec<(f64, f64)> = Vec::new();
    // Decoders the user deleted: (offset, reach). Nothing is started there
    // again by itself until the user adds one or a call is assigned there.
    let mut deleted: Vec<(f64, f64)> = Vec::new();
    // Voice channels whose call was released (Hz from the centre, and
    // when): left alone for a while, as the carrier can linger.
    let mut released: Vec<(f64, f64)> = Vec::new();
    let mut deleted_ids: Vec<ChannelId> = Vec::new();
    let mut feeds = feed::Feeds::start(options.feeds.clone());
    let mut next_id: ChannelId = 1;
    let mut row_seq = 0u64;
    let mut log_seq = 0u64;
    let mut seconds = 0.0f64;
    let mut blocks = 0u64;
    let mut paused = false;
    let mut scan = true;
    let mut listening: Option<ChannelId> = None;
    let mut calls: Vec<Call> = Vec::new();
    let mut dropped = 0u64;
    let started = Instant::now();
    let mut load = 0f32;
    let samples_seen = Arc::new(AtomicU64::new(0));

    let mirror_below = source.real();
    let by_hand = std::cell::Cell::new(false);
    let spawn = |workers: &mut Vec<Worker>,
                 next_id: &mut ChannelId,
                 offset_hz: f64,
                 width_hz: f64,
                 rates: Vec<u32>,
                 seconds: f64,
                 known_rate: Option<u32>| {
        // The lower half of a real input is the upper half again, backwards.
        if mirror_below && offset_hz < 0.0 {
            by_hand.set(false);
            return 0;
        }
        let id = *next_id;
        *next_id += 1;
        if std::env::var("AERO_FOLLOW_TRACE").is_ok() {
            eprintln!(
                "{seconds:6.1} spawn #{id} at {offset_hz:9.1} width {width_hz:.0} rates {rates:?} known {known_rate:?}"
            );
        }
        let (tx, rx) = mpsc::sync_channel(64);
        let status = Arc::new(Mutex::new(ChannelStatus::new(id, offset_hz, seconds)));
        let stop = Arc::new(AtomicBool::new(false));
        // A voice channel a P channel has just assigned: the carrier comes
        // up some seconds later, and a call may be short.
        let eager = known_rate.is_none() && rates == [8400, 21_000];
        let req = Request {
            id,
            in_rate: rate,
            offset_hz,
            rates,
            eager,
            search_hz: (width_hz * 0.75).max(700.0),
            width_hz,
            started_s: seconds,
            known_rate,
            // Set just before a decoder the user placed is started.
            persistent: by_hand.replace(false),
        };
        let (st, ev, sp, seen) = (
            status.clone(),
            event_tx.clone(),
            stop.clone(),
            samples_seen.clone(),
        );
        let join = std::thread::Builder::new()
            .name(format!("channel-{id}"))
            .spawn(move || channel::run(req, rx, st, ev, sp, seen))
            .ok();
        workers.push(Worker {
            id,
            offset_hz,
            width_hz,
            tx,
            status,
            stop,
            join,
            closed: false,
            named: known_rate,
            assigned: eager,
        });
        id
    };

    // The deep scan has its own thread and takes what it can keep up with.
    let (scan_tx, scan_rx) = mpsc::sync_channel::<Arc<Vec<Complex32>>>(64);
    let scan_stop = Arc::new(AtomicBool::new(false));
    let scan_join = {
        let (ev, sp) = (event_tx.clone(), scan_stop.clone());
        std::thread::Builder::new()
            .name("deep-scan".into())
            .spawn(move || scanner::run(rate, scan_rx, ev, sp))
            .ok()
    };

    let mut menu_seen = 0;
    let mut raw_voice = RawVoice {
        dir: options.raw_voice_dir.clone(),
        all: options.raw_voice_all,
        announced: Vec::new(),
        files: std::collections::HashMap::new(),
    };
    // Where follow may start decoders (Hz from the centre); everywhere if none.
    let mut follow_range: Option<(f64, f64)> = options.follow_range;
    let mut iq: Option<iqrec::IqRecorder> = None;
    while !shared.stop.load(Ordering::Relaxed) {
        // Commands from the GUI.
        let mut retune = None;
        for c in std::mem::take(&mut *shared.commands.lock().unwrap()) {
            match c {
                Command::Add {
                    offset_hz,
                    width_hz,
                } => {
                    // A narrow box can only hold a slow carrier; a wide one
                    // may hold anything, the fast rates being likeliest.
                    by_hand.set(true);
                    let width = width_hz.clamp(1000.0, 40_000.0);
                    deleted.retain(|(hz, reach)| (hz - offset_hz).abs() > reach + width / 2.0);
                    let rates = if width < 2500.0 {
                        vec![600, 1200]
                    } else if width > 12_000.0 {
                        // Wide enough for the older voice channel.
                        vec![21_000, 8400, 10500, 1200, 600]
                    } else {
                        vec![8400, 10500, 1200, 600]
                    };
                    spawn(
                        &mut workers,
                        &mut next_id,
                        offset_hz,
                        width,
                        rates,
                        seconds,
                        None,
                    );
                }
                Command::Remove(id) => {
                    for w in workers.iter().filter(|w| w.id == id) {
                        w.stop.store(true, Ordering::Relaxed);
                        // Where the carrier was found, which may be off the
                        // place the decoder was put.
                        let carrier = w.status.lock().unwrap().carrier_hz;
                        let reach = w.width_hz / 2.0 + 1000.0;
                        deleted.push((w.offset_hz, reach));
                        if (carrier - w.offset_hz).abs() > 200.0 {
                            deleted.push((carrier, reach));
                        }
                        deleted_ids.push(id);
                    }
                }
                Command::Listen(id) => {
                    listening = id;
                    scan = false;
                    shared.audio.lock().unwrap().clear();
                }
                Command::Feeds(o) => feeds.configure(o),
                Command::Scan(on) => scan = on,
                Command::Follow(on) => options.follow = on,
                Command::FollowRange(range) => follow_range = range,
                Command::Pause(on) => paused = on,
                Command::Show {
                    lo_hz,
                    hi_hz,
                    pixels,
                } => shown = Some((lo_hz, hi_hz, pixels.max(1))),
                Command::SetCenter(hz) => retune = Some(hz),
                Command::RecordIq(Some((path, lo, hi))) => {
                    iq_stop(&mut iq, &shared);
                    match iqrec::IqRecorder::new(&path, rate, lo, hi) {
                        Ok(r) => iq = Some(r),
                        Err(e) => {
                            shared.view.lock().unwrap().iq_note =
                                format!("{}: {e}", path.display());
                        }
                    }
                }
                Command::RecordIq(None) => iq_stop(&mut iq, &shared),
                Command::Menu { id, value } => source.menu_action(&id, &value),
            }
        }
        // The last of them only: a drag sends many.
        if let Some(hz) = retune {
            let moved = hz - options.center_hz;
            options.center_hz = hz;
            source.tune(hz);
            // A live input has really moved, and every carrier with it: the
            // decoders are stopped (the scan finds what is in the band now)
            // and the averaged spectrum starts again.
            if source.live() && moved.abs() >= 100.0 {
                // What was being recorded is no longer where it was.
                iq_stop(&mut iq, &shared);
                for w in &workers {
                    w.stop.store(true, Ordering::Relaxed);
                    deleted_ids.push(w.id);
                }
                deleted.clear();
                rejected.clear();
                scan_rejected.clear();
                have_average = false;
            }
        }
        if let Some((seq, menu)) = source.menu(menu_seen) {
            menu_seen = seq;
            let mut v = shared.view.lock().unwrap();
            (v.menu, v.menu_seq) = (menu, seq);
        }
        if paused {
            shared.view.lock().unwrap().paused = true;
            std::thread::sleep(Duration::from_millis(30));
            continue;
        }
        let Some(block) = source.read(block_len) else {
            // End of a file: let the workers finish what they have.
            iq_stop(&mut iq, &shared);
            for w in &workers {
                w.stop.store(true, Ordering::Relaxed);
            }
            drain_events(
                &event_rx,
                &shared,
                &mut log_seq,
                &mut calls,
                &workers,
                listening,
                options.center_hz,
                &mut Vec::new(),
                &mut Vec::new(),
                &feeds,
                &mut raw_voice,
                &mut Vec::new(),
            );
            let mut v = shared.view.lock().unwrap();
            v.ended = true;
            v.channels = workers
                .iter()
                .map(|w| w.status.lock().unwrap().clone())
                .collect();
            v.calls.clone_from(&calls);
            drop(v);
            std::thread::sleep(Duration::from_millis(50));
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            continue;
        };
        let began = Instant::now();
        blocks += 1;
        seconds += block.len() as f64 / rate;

        // Three waterfall rows per block (60 a second, one for every frame
        // the screen draws): each from the newest samples, a third of a block
        // on from the last, so the transforms overlap where they are longer
        // than that. Shorter ones are averaged over the step.
        fft_in.extend_from_slice(&block);
        let step = (block_len / ROWS_PER_BLOCK).max(1);
        // Zoomed in past the band's own bins (a pixel is narrower than one):
        // a finer spectrum of the view. The stretch transformed grows as the
        // square root of the zoom, from the band's own length at the point
        // where a pixel is one bin: finer bins come at the price of slower
        // ones, and this keeps a bin about as wide on screen as it is tall.
        // One that still serves the view is kept, so its samples are not
        // thrown away by every small move.
        let fine_s = shown
            .map(|(lo, hi, pixels)| (base_s * pixels as f64 / (hi - lo).max(1.0)).sqrt())
            .filter(|s| *s > base_s * 1.25);
        match (fine_s, shown) {
            (Some(_), Some((lo, hi, _))) => {
                if !zoom.as_ref().is_some_and(|z| z.fits(lo, hi)) {
                    zoom = zoom::Zoom::new(rate, lo, hi);
                }
            }
            _ => zoom = None,
        }
        if let Some(z) = &mut zoom {
            z.feed(&block);
        }
        if let Some(r) = &mut iq {
            match r.feed(&block) {
                Ok(()) => {
                    shared.view.lock().unwrap().iq_recording =
                        Some((r.path().to_path_buf(), r.seconds()));
                }
                Err(e) => {
                    let note = format!("{}: {e}", r.path().display());
                    iq_stop(&mut iq, &shared);
                    shared.view.lock().unwrap().iq_note = note;
                }
            }
        }
        let mut rows_made = 0;
        let segments = (step / n).max(1);
        while fft_in.len() >= segments * n {
            let mut power = vec![0f32; n];
            for seg in fft_in[..segments * n].chunks_exact(n) {
                for ((b, &s), &w) in buf.iter_mut().zip(seg).zip(&window) {
                    *b = s * w;
                }
                fft.process(&mut buf);
                for (p, b) in power.iter_mut().zip(&buf) {
                    *p += b.norm_sqr();
                }
            }
            fft_in.drain(..step.min(fft_in.len()));
            let scale = 1.0 / (segments as f32 * n as f32 * n as f32 * 0.375);
            let row: Vec<f32> = (0..n)
                .map(|i| 10.0 * (power[(i + n / 2) % n] * scale).max(1e-20).log10())
                .collect();
            if have_average {
                for (a, &r) in average.iter_mut().zip(&row) {
                    *a += 0.08 / ROWS_PER_BLOCK as f32 * (r - *a);
                }
            } else {
                average.clone_from(&row);
                have_average = true;
            }
            // The finer row ends where this one does: the block's rows are
            // a third of a block apart.
            let back_s = (ROWS_PER_BLOCK - 1).saturating_sub(rows_made) as f64 * step as f64 / rate;
            rows_made += 1;
            let fine = match (&mut zoom, fine_s) {
                (Some(z), Some(s)) => z.row(back_s, s, base_s),
                _ => None,
            };
            let row = Row {
                db: row,
                zoom: fine,
            };
            row_seq += 1;
            let mut rows = shared.rows.lock().unwrap();
            rows.push_back((row_seq, row));
            while rows.len() > 600 {
                rows.pop_front();
            }
        }

        // Hand the block to every worker.
        let block = Arc::new(block);
        if source.live() {
            let _ = scan_tx.try_send(block.clone());
        } else {
            let _ = scan_tx.send(block.clone());
        }
        for w in workers.iter_mut().filter(|w| !w.closed) {
            if source.live() {
                match w.tx.try_send(block.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => dropped += 1,
                    Err(TrySendError::Disconnected(_)) => w.closed = true,
                }
            } else if w.tx.send(block.clone()).is_err() {
                w.closed = true;
            }
        }

        // What the workers found.
        let mut assignments = Vec::new();
        let mut finds = Vec::new();
        drain_events(
            &event_rx,
            &shared,
            &mut log_seq,
            &mut calls,
            &workers,
            listening,
            options.center_hz,
            &mut assignments,
            &mut finds,
            &feeds,
            &mut raw_voice,
            &mut released,
        );

        // Voice follow, part three: what the deep scan found under the noise.
        if options.follow {
            for (offset, bit_rate) in finds {
                // A find in the mirror half of a real input is the carrier
                // at the same distance above the centre.
                let offset = if mirror_below { offset.abs() } else { offset };
                let wide = bit_rate > 1200;
                // The 21000 bit/s voice carrier is 2.5 times the others' width.
                let widest = bit_rate == 21_000;
                let reach = if widest {
                    10_000.0
                } else if wide {
                    4000.0
                } else {
                    900.0
                };
                // Two carriers squared together leave a line pair half way
                // between them: not a carrier. Unless they are two voice
                // channels or more apart, when a real voice carrier fits
                // there too (three calls side by side on the 5 kHz raster);
                // a ghost there gets a decoder that soon gives up.
                let carriers: Vec<f64> = workers
                    .iter()
                    .filter(|w| !w.closed)
                    .map(|w| w.status.lock().unwrap())
                    .filter(|s| s.locked)
                    .map(|s| s.carrier_hz)
                    .collect();
                let room = if bit_rate <= 1200 {
                    f64::INFINITY
                } else {
                    4.0 * half_raster(bit_rate) - 500.0
                };
                let ghost = carriers.iter().enumerate().any(|(i, a)| {
                    carriers[i + 1..]
                        .iter()
                        .any(|b| ((a + b) / 2.0 - offset).abs() < 300.0 && (a - b).abs() < room)
                });
                // A known carrier seen again through the scan's filter bank.
                let step = scanner::alias_step(rate);
                let echo = workers.iter().filter(|w| !w.closed).any(|w| {
                    let s = w.status.lock().unwrap();
                    let same_rate = matches!(s.kind, Kind::P(r) | Kind::Rt(r) if r == bit_rate)
                        || (s.kind == Kind::C && bit_rate == if s.wide { 21_000 } else { 8400 });
                    let steps = (offset - s.carrier_hz) / step;
                    same_rate && steps.round() != 0.0 && (steps - steps.round()).abs() * step < 8.0
                });
                let outside = follow_range.is_some_and(|(lo, hi)| offset < lo || offset > hi);
                if std::env::var("AERO_FOLLOW_TRACE").is_ok() {
                    eprintln!(
                        "{seconds:6.1} find {offset:9.1} {bit_rate} ghost {ghost} echo {echo} outside {outside} deleted {} released {}",
                        deleted.iter().any(|(hz, r)| (hz - offset).abs() < *r),
                        released.iter().any(|(hz, _)| (hz - offset).abs() < 4000.0)
                    );
                }
                if ghost
                    || echo
                    || outside
                    || deleted.iter().any(|(hz, r)| (hz - offset).abs() < *r)
                    || released.iter().any(|(hz, _)| (hz - offset).abs() < 4000.0)
                {
                    continue;
                }
                // A decoder still searching here gives way: the scan knows
                // what the carrier is.
                //
                // A decoder that knows its carrier (locked on it, or put on
                // it by the scan and not yet started) holds only that
                // carrier: voice channels sit 5 kHz apart, closer than the
                // reach of a box still being searched. So does a voice
                // channel assigned by a P channel, whose place is exact.
                let held_by = |w: &Worker, s: &ChannelStatus| -> Option<(f64, f64)> {
                    let held = |rate: u32| half_raster(bit_rate).max(half_raster(rate));
                    if s.locked {
                        Some((s.carrier_hz, held(kind_rate(s))))
                    } else if let Some(rate) = w.named {
                        Some((w.offset_hz, held(rate)))
                    } else if w.assigned {
                        Some((w.offset_hz, held(8400)))
                    } else {
                        None
                    }
                };
                let busy = workers.iter().filter(|w| !w.closed).any(|w| {
                    let s = w.status.lock().unwrap();
                    match held_by(w, &s) {
                        Some((hz, reach)) => (hz - offset).abs() < reach,
                        None => {
                            s.kind != Kind::Searching
                                && (w.offset_hz - offset).abs() < reach + w.width_hz / 2.0
                        }
                    }
                });
                if !busy {
                    for w in workers.iter().filter(|w| !w.closed) {
                        let s = w.status.lock().unwrap();
                        if held_by(w, &s).is_none()
                            && s.kind == Kind::Searching
                            && (w.offset_hz - offset).abs() < reach + w.width_hz / 2.0
                        {
                            w.stop.store(true, Ordering::Relaxed);
                        }
                    }
                }
                // The survey's verdict does not count here: it gives up on a
                // weak carrier that the scan can still name.
                if busy
                    || scan_rejected
                        .iter()
                        .any(|(hz, _)| (hz - offset).abs() < 1000.0)
                {
                    continue;
                }
                spawn(
                    &mut workers,
                    &mut next_id,
                    offset,
                    if widest {
                        24_000.0
                    } else if wide {
                        6000.0
                    } else {
                        1500.0
                    },
                    vec![bit_rate],
                    seconds,
                    Some(bit_rate),
                );
            }
        }

        // Voice follow, part one: go where a P channel sends an aircraft.
        if options.follow && options.center_hz > 0.0 {
            for a in assignments {
                let offset = a.rx_mhz * 1e6 - options.center_hz;
                let busy = workers
                    .iter()
                    .any(|w| !w.closed && (w.offset_hz - offset).abs() < 4000.0);
                let inside = follow_range.is_none_or(|(lo, hi)| (lo..=hi).contains(&offset));
                if offset.abs() < rate / 2.0 - 5000.0 && !busy && inside {
                    // A new call there is news: the deletion no longer holds,
                    // nor does a release.
                    deleted.retain(|(hz, reach)| (hz - offset).abs() > *reach);
                    released.retain(|(hz, _)| (hz - offset).abs() > 4000.0);
                    spawn(
                        &mut workers,
                        &mut next_id,
                        offset,
                        6000.0,
                        // The assignment does not say which voice channel.
                        vec![8400, 21_000],
                        seconds,
                        None,
                    );
                }
            }
        }

        // Voice follow, part two: a decoder for every new carrier.
        if blocks.is_multiple_of(10) && have_average {
            let found = survey::carriers(&average, rate, options.carrier_db);
            rejected.retain(|(_, when)| seconds - when < 60.0);
            scan_rejected.retain(|(_, when)| seconds - when < 60.0);
            // Half a minute: a released carrier is gone well before, and a new
            // call on the channel not seen being assigned is then picked up.
            released.retain(|(_, when)| seconds - when < 30.0);
            if options.follow {
                // Widest first: the few always-on correction carriers then get a
                // worker before the cap on workers is taken up by the many narrow
                // places still being looked at.
                let mut by_width: Vec<&survey::Carrier> = found.carriers.iter().collect();
                by_width.sort_by(|a, b| b.width_hz.total_cmp(&a.width_hz));
                for c in by_width {
                    let near = |hz: f64, reach: f64| (hz - c.center_hz).abs() < reach;
                    let busy = workers.iter().any(|w| {
                        !w.closed && near(w.offset_hz, (w.width_hz + c.width_hz) / 2.0 + 300.0)
                    });
                    if busy
                        || follow_range.is_some_and(|(lo, hi)| c.center_hz < lo || c.center_hz > hi)
                        || rejected.iter().any(|(hz, _)| near(*hz, 1000.0))
                        || released.iter().any(|(hz, _)| near(*hz, 4000.0))
                        || deleted.iter().any(|(hz, r)| near(*hz, *r))
                        || workers.iter().filter(|w| !w.closed).count() >= 48
                    {
                        continue;
                    }
                    // Wide carriers are left to the deep scan, which names a
                    // weak one far more surely than a short look here can.
                    // Between the slow Aero rates and the fast ones sit the
                    // L-band correction carriers (about 2.5 to 4.5 kHz): a
                    // worker with no Aero rate to look for goes straight to
                    // the check for those.
                    if c.width_hz >= 5000.0 {
                        continue;
                    }
                    let rates = if c.width_hz >= 2200.0 {
                        Vec::new()
                    } else {
                        vec![600, 1200]
                    };
                    spawn(
                        &mut workers,
                        &mut next_id,
                        c.center_hz,
                        c.width_hz,
                        rates,
                        seconds,
                        None,
                    );
                }
            }
            shared.view.lock().unwrap().floor_db = found.floor_db;
        }

        // Retire finished workers (their last status stays visible a while).
        for w in &mut workers {
            if w.closed
                && let Some(j) = w.join.take()
            {
                let _ = j.join();
            }
        }
        let now = seconds;
        workers.retain(|w| {
            if !w.closed {
                return true;
            }
            // Deleted by the user: gone at once.
            if let Some(i) = deleted_ids.iter().position(|id| *id == w.id) {
                deleted_ids.swap_remove(i);
                return false;
            }
            let s = w.status.lock().unwrap();
            if std::env::var("AERO_FOLLOW_TRACE").is_ok() {
                eprintln!(
                    "{now:6.1} closed #{} {:?} at {:.1} frames {} Eb/N0 {:.1} uw {}/{}",
                    w.id, s.kind, s.carrier_hz, s.frames, s.eb_n0_db, s.uw_wrong, s.uw_bits
                );
            }
            // A voice channel whose call is over: gone at once (the call
            // stays in the calls table). One that never decoded a frame was
            // not a call: leave the place a minute, as below.
            if s.kind == Kind::C {
                if s.frames == 0 {
                    scan_rejected.push((w.offset_hz, now));
                }
                return false;
            }
            // Nothing there, or nothing that ever decoded: leave the place
            // alone for a minute.
            if s.kind == Kind::NotAero {
                rejected.push((w.offset_hz, now));
                return false;
            }
            if s.frames == 0 {
                // Named by the scan but never decoded: leave it a minute. A
                // search that was stopped to make way is simply dropped.
                if s.kind != Kind::Ended {
                    scan_rejected.push((w.offset_hz, now));
                }
                return false;
            }
            now - s.last_good_s < 20.0
        });

        // Which call the loudspeaker gets.
        let alive = |id: ChannelId| workers.iter().any(|w| w.id == id && !w.closed);
        if scan && listening.is_none_or(|id| !alive(id)) {
            listening = workers
                .iter()
                .filter(|w| !w.closed)
                .filter(|w| {
                    let s = w.status.lock().unwrap();
                    s.kind == Kind::C && s.locked
                })
                .map(|w| w.id)
                .next_back();
        }

        load = 0.9 * load + 0.1 * (began.elapsed().as_secs_f64() * 20.0) as f32;
        {
            let mut v = shared.view.lock().unwrap();
            v.spectrum_db.clone_from(&average);
            v.zoom = zoom.as_ref().and_then(|z| z.average().cloned());
            v.row_seq = row_seq;
            v.seconds = seconds;
            v.paused = false;
            v.ended = false;
            v.center_hz = options.center_hz;
            v.channels = workers
                .iter()
                .map(|w| w.status.lock().unwrap().clone())
                .collect();
            v.calls.clone_from(&calls);
            v.log_seq = log_seq;
            v.dropped_blocks = dropped;
            v.load = load;
            v.listening = listening;
            v.feeds = feeds.counts();
            v.real = mirror_below;
            // A live source says here when its link has gone.
            if source.live() {
                v.source = source.describe();
            }
        }

        // A file is played at the speed it was recorded.
        if options.realtime && !source.live() {
            let due = Duration::from_secs_f64(blocks as f64 / 20.0);
            if let Some(wait) = due.checked_sub(started.elapsed()) {
                std::thread::sleep(wait.min(Duration::from_millis(200)));
            }
        }
    }
    scan_stop.store(true, Ordering::Relaxed);
    drop(scan_tx);
    if let Some(j) = scan_join {
        let _ = j.join();
    }
    for w in &workers {
        w.stop.store(true, Ordering::Relaxed);
    }
    for mut w in workers {
        drop(w.tx);
        if let Some(j) = w.join.take() {
            let _ = j.join();
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[allow(clippy::too_many_arguments)]
fn drain_events(
    rx: &mpsc::Receiver<Event>,
    shared: &Shared,
    log_seq: &mut u64,
    calls: &mut Vec<Call>,
    workers: &[Worker],
    listening: Option<ChannelId>,
    center_hz: f64,
    assignments: &mut Vec<decaero_core::su::CAssignment>,
    finds: &mut Vec<(f64, u32)>,
    feeds: &feed::Feeds,
    raw_voice: &mut RawVoice,
    released: &mut Vec<(f64, f64)>,
) {
    let mut stdc_messages = Vec::new();
    let mut lines = Vec::new();
    let mut line =
        |seconds: f64, channel, kind, aes, ges, title: String, text: String, message: bool| {
            *log_seq += 1;
            lines.push(LogLine {
                seq: *log_seq,
                seconds,
                channel,
                kind,
                aes,
                ges,
                title,
                text,
                message,
            });
        };
    while let Ok(ev) = rx.try_recv() {
        match ev {
            Event::Unit {
                channel,
                kind,
                seconds,
                bytes,
                name,
            } => {
                let (aes, ges) = match decaero_core::su::p_meaning(&bytes) {
                    decaero_core::su::Meaning::Aircraft { aes, ges } => (Some(aes), Some(ges)),
                    decaero_core::su::Meaning::Assignment(a) => (Some(a.aes), Some(a.ges)),
                    _ if kind == Kind::C && matches!(bytes[0], 0x30 | 0x60) => (
                        Some(
                            (u32::from(bytes[1]) << 16)
                                | (u32::from(bytes[2]) << 8)
                                | u32::from(bytes[3]),
                        ),
                        Some(bytes[4]),
                    ),
                    _ => (None, None),
                };
                let detail = match decaero_core::su::p_meaning(&bytes) {
                    decaero_core::su::Meaning::Assignment(a) if kind != Kind::C => {
                        format!(
                            "rx {:.4} MHz  tx {:.4} MHz{}",
                            a.rx_mhz,
                            a.tx_mhz,
                            if a.spot_beam { "  spot beam" } else { "" }
                        )
                    }
                    decaero_core::su::Meaning::Channel {
                        ges, mhz, bit_rate, ..
                    } if kind != Kind::C => {
                        format!("GES {ges:02X}  {mhz:.4} MHz at {bit_rate} bit/s")
                    }
                    decaero_core::su::Meaning::Satellite(sat) if kind != Kind::C => {
                        let mut v = shared.view.lock().unwrap();
                        match v.satellites.iter_mut().find(|(s, _)| s.id == sat.id) {
                            Some(entry) => *entry = (sat, seconds),
                            None => {
                                v.satellites.push((sat, seconds));
                                v.satellites.sort_by_key(|(s, _)| s.id);
                            }
                        }
                        sat.describe()
                    }
                    _ => match decaero_core::su::call_progress(&bytes) {
                        Some(p) => format!("{}\n{}", p.describe(), hex(&bytes[..10])),
                        None => hex(&bytes[..10]),
                    },
                };
                // A call announced to an aircraft: what its voice channel
                // will carry, kept until that channel names the aircraft.
                let announced = decaero_core::su::announcement(&bytes).filter(|_| kind != Kind::C);
                let (aes, ges, detail) = match announced {
                    Some(a) => {
                        raw_voice
                            .announced
                            .retain(|(b, when)| b.aes != a.aes && seconds - when < 300.0);
                        raw_voice.announced.push((a, seconds));
                        (
                            Some(a.aes),
                            Some(a.ges),
                            format!("{}\n{detail}", a.describe()),
                        )
                    }
                    None => (aes, ges, detail),
                };
                if let Some(c) = calls
                    .iter_mut()
                    .rev()
                    .find(|c| c.channel == channel && c.end_s.is_none())
                {
                    c.aes = aes.or(c.aes);
                    c.ges = ges.or(c.ges);
                    if c.service.is_none() {
                        c.service = raw_voice
                            .announced
                            .iter()
                            .find(|(a, _)| Some(a.aes) == c.aes)
                            .map(|(a, _)| *a);
                    }
                    if kind == Kind::C
                        && let Some(p) = decaero_core::su::call_progress(&bytes)
                    {
                        c.eirp_db = p.eirp_db.or(c.eirp_db);
                        c.cause = p.cause.or(c.cause);
                        c.progress = Some(p);
                    }
                }
                line(
                    seconds,
                    channel,
                    kind,
                    aes,
                    ges,
                    name.to_string(),
                    detail,
                    false,
                );
                // A call released: its voice decoder is closed now, not
                // after the carrier has been gone some seconds.
                if let Some(voice) = released_channel(kind, channel, &bytes, calls)
                    && let Some(w) = workers.iter().find(|w| w.id == voice && !w.closed)
                    && w.status.lock().unwrap().kind == Kind::C
                    && !w.stop.swap(true, Ordering::Relaxed)
                {
                    let carrier = w.status.lock().unwrap().carrier_hz;
                    released.push((carrier, seconds));
                    line(
                        seconds,
                        voice,
                        Kind::C,
                        aes,
                        ges,
                        "voice decoder closed".to_string(),
                        format!("call released ({:+.2} kHz)", carrier / 1e3),
                        false,
                    );
                }
            }
            Event::Acars {
                channel,
                seconds,
                link,
                acars,
            } => {
                // What an aircraft's own text says: its flight and, in an
                // ADS-C report, where it is.
                let down = link
                    .from_aircraft
                    .then(|| decaero_core::adsc::parse(&acars.text));
                feeds.acars(&link, &acars, down.as_ref());
                let title = format!(
                    "ACARS {} label {} block {}{}",
                    acars.registration,
                    acars.label,
                    acars.block_id,
                    if acars.parity_ok {
                        ""
                    } else {
                        " (parity error)"
                    }
                );
                let mut text = acars.text;
                if let Some(d) = down.filter(|d| !d.groups.is_empty()) {
                    text = format!(
                        "{}
ADS-C {}",
                        text.trim_end(),
                        d.describe()
                    );
                }
                line(
                    seconds,
                    channel,
                    Kind::P(0),
                    Some(link.aes),
                    Some(link.ges),
                    title,
                    text,
                    true,
                );
            }
            Event::Data {
                channel,
                seconds,
                aes,
                ges,
                bytes,
            } => {
                line(
                    seconds,
                    channel,
                    Kind::P(0),
                    Some(aes),
                    Some(ges),
                    format!("user data, {} octets", bytes.len()),
                    hex(&bytes),
                    true,
                );
            }
            Event::Assignment {
                channel,
                seconds,
                assignment,
            } => {
                let where_ = if center_hz > 0.0 {
                    format!(
                        "{:+.1} kHz from centre",
                        (assignment.rx_mhz * 1e6 - center_hz) / 1e3
                    )
                } else {
                    "set the centre frequency to follow it".to_string()
                };
                line(
                    seconds,
                    channel,
                    Kind::P(0),
                    Some(assignment.aes),
                    Some(assignment.ges),
                    "voice channel assigned".into(),
                    format!("rx {:.4} MHz  {where_}", assignment.rx_mhz),
                    true,
                );
                assignments.push(assignment);
            }
            Event::RawVoice {
                channel,
                frames,
                data,
                held,
            } => {
                if !held {
                    note_call(calls, workers, channel);
                }
                if if raw_voice.all { !held } else { data } {
                    raw_voice.write(channel, workers, &frames);
                }
            }
            Event::Voice { channel, pcm } => {
                note_call(calls, workers, channel);
                if listening == Some(channel) {
                    let mut a = shared.audio.lock().unwrap();
                    a.extend(pcm.iter().copied());
                    // Never more than two seconds behind.
                    while a.len() > 16_000 {
                        a.pop_front();
                    }
                }
                shared.recorded.lock().unwrap().push((channel, pcm));
            }
            Event::Found {
                offset_hz,
                bit_rate,
                ..
            } => finds.push((offset_hz, bit_rate)),
            Event::Log {
                channel,
                kind,
                seconds,
                aes,
                ges,
                title,
                text,
            } => line(seconds, channel, kind, aes, ges, title, text, false),
            Event::Stdc(m) => stdc_messages.push(m),
            Event::Closed { channel } => {
                if let Some(c) = calls
                    .iter_mut()
                    .rev()
                    .find(|c| c.channel == channel && c.end_s.is_none())
                {
                    let end = workers
                        .iter()
                        .find(|w| w.id == channel)
                        .map(|w| w.status.lock().unwrap().last_good_s)
                        .unwrap_or(c.start_s);
                    c.end_s = Some(end);
                }
            }
        }
    }
    if !stdc_messages.is_empty() {
        // Numbered with the log lines, so one counter orders both.
        let mut all = shared.stdc.lock().unwrap();
        for mut m in stdc_messages {
            *log_seq += 1;
            m.seq = *log_seq;
            all.push_back(m);
        }
        while all.len() > 1000 {
            all.pop_front();
        }
    }
    if !lines.is_empty() {
        let mut log = shared.log.lock().unwrap();
        log.extend(lines);
        while log.len() > 4000 {
            log.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_release_closes_the_right_voice_channel() {
        use super::*;
        let call = |channel: ChannelId, aes: u32, call_ref: Option<u8>, ended: bool| Call {
            channel,
            carrier_hz: 0.0,
            aes: Some(aes),
            ges: Some(0x90),
            start_s: 0.0,
            end_s: ended.then_some(5.0),
            frames: 0,
            progress: call_ref.map(|r| decaero_core::su::CallProgress {
                aes,
                ges: 0x90,
                q_no: 0xD,
                call_ref: r,
                report: 1,
                eirp_db: None,
                cause: None,
            }),
            eirp_db: None,
            cause: None,
            service: None,
        };
        let unit = |aes: u32, call_ref: u8, report: u8| {
            let mut b = [0u8; decaero_core::pframe::SU_BYTES];
            b[..8].copy_from_slice(&[
                0x30,
                (aes >> 16) as u8,
                (aes >> 8) as u8,
                aes as u8,
                0x90,
                0xD0 | call_ref,
                report,
                0,
            ]);
            b
        };
        let calls = vec![
            call(4, 0x8963E6, Some(9), true),
            call(7, 0x8963E6, Some(9), false),
            call(8, 0x71F00F, None, false),
        ];
        // Heard on the voice channel itself: that channel.
        assert_eq!(
            released_channel(Kind::C, 7, &unit(0x123456, 0, 5), &calls),
            Some(7)
        );
        // Heard on a P channel: the open call of that aircraft and call.
        assert_eq!(
            released_channel(Kind::P(600), 1, &unit(0x8963E6, 9, 5), &calls),
            Some(7)
        );
        assert_eq!(
            released_channel(Kind::P(600), 1, &unit(0x71F00F, 2, 5), &calls),
            Some(8)
        );
        // Another call of that aircraft, or another aircraft: none.
        assert_eq!(
            released_channel(Kind::P(600), 1, &unit(0x8963E6, 3, 5), &calls),
            None
        );
        assert_eq!(
            released_channel(Kind::P(600), 1, &unit(0x111111, 9, 5), &calls),
            None
        );
        // Not a release (a status report): none.
        assert_eq!(
            released_channel(Kind::C, 7, &unit(0x8963E6, 9, 1), &calls),
            None
        );
    }
}
