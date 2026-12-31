// made by CasualArclamp
//! DecAero's window: three columns in DecSAT's colours on a desktop, and a
//! layout for fingers (`touch.rs`) on a phone.
//!
//! Left: the channels and, for the selected one, the constellation with a
//! margin bar and every figure of its decoder. Middle: the band (spectrum and
//! waterfall with a mark per decoder), the calls and the channel activity.
//! Right: messages and the aircraft seen.
//!
//! On Android the same code is started by `apps/decaero-android`, which hands
//! over what a phone does differently in a [`Platform`].
//!
//! `decaero-gui [--no-follow] [--noisy-osc] [--touch [--panel chan|log|planes|calls|input|more] [--keys]] [--size WxH] [FILE.wav | --net URL [--rate HZ] [--iq int8|uint8|int16|float32] [--password PW] | --radio hackrf|airspy|pluto|sdrplay|fobos|rtl|uhd [--rate HZ] [--bias-tee]] [--center MHZ] [--fast] [--screenshot OUT.png --after SECS [--step SECS:HZ] [--record-iq OUT.wav]] [--select HZ] [--view LO_HZ:HI_HZ] [--follow-range LO_HZ:HI_HZ] [--add HZ:WIDTH] [--out-dir DIR] [--activity FILE] [--prefs FILE | --no-prefs]`

mod about;
mod acarslog;
mod activity;
mod aircraft;
mod audio;
mod band;
mod freq_display;
mod prefs;
mod recorder;
mod stdc;
mod theme;
mod touch;

use decaero_engine::channel::{ChannelId, ChannelStatus, Kind};
use decaero_engine::feed::FeedOptions;
use decaero_engine::smgui::{self, Value, Widget};
use decaero_engine::{Command, Engine, FileSource, LogLine, Options, Source, View, net};
use eframe::egui::{
    self, Align2, Color32, FontId, Frame, Margin, RichText, Sense, Stroke, Ui, pos2, vec2,
};
use num_complex::Complex32;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use theme::*;

/// What the program is running on, where that is not a desktop.
#[derive(Default)]
pub struct Platform {
    /// Lay the window out for fingers (`--touch` does the same).
    pub touch: bool,
    /// Where the settings, the aircraft database and the recordings go, when
    /// not in the desktop's usual places.
    pub data_dir: Option<PathBuf>,
    /// The system's own way of picking a recording, in place of the desktop
    /// file dialog.
    pub picker: Option<Box<dyn Picker>>,
    /// The handle Android gives a native program; the window is made from it.
    #[cfg(target_os = "android")]
    pub android_app: Option<AndroidApp>,
}

#[cfg(target_os = "android")]
pub use winit::platform::android::activity::AndroidApp;

/// A file chooser that answers later: `ask` opens it, `poll` (called every
/// frame) gives the file once the user has picked one.
///
/// Rust note: a trait object (`Box<dyn Picker>`) lets the Android app hand in
/// its own type without this crate knowing it.
pub trait Picker {
    fn ask(&mut self);
    fn poll(&mut self) -> Option<PathBuf>;
}

/// `Platform::data_dir`, for the modules that work out a default path.
static DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub(crate) fn data_dir() -> Option<&'static PathBuf> {
    DATA_DIR.get()
}

/// Points kept for the constellation (it is redrawn every frame; the trail
/// is what makes it look alive between the decoder's updates).
const TRAIL: usize = 1800;

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Messages,
    Signalling,
}

/// What the space under the band shows.
#[derive(PartialEq, Clone, Copy)]
enum Lower {
    Calls,
    Activity,
    /// Inmarsat-C messages (`stdc.rs`).
    Stdc,
}

/// A DecSAT server's radios, or why it gave none.
type RadioList = std::result::Result<Vec<decaero_engine::decsat::RadioInfo>, String>;

/// A live input once it is open: the source, and a radio's gain control.
type Opened = Result<
    (
        Box<dyn Source>,
        Option<Arc<dyn decaero_radio::RadioControl>>,
    ),
    String,
>;

/// Which aircraft to list.
#[derive(PartialEq, Clone, Copy)]
enum Filter {
    All,
    Us,
    Military,
}

/// What the command line set, which the kept settings must not undo.
struct Given {
    center: bool,
    net: bool,
    feeds: bool,
    radio: bool,
}

struct Shot {
    path: PathBuf,
    after: f64,
    requested: Option<Instant>,
    /// For trying a retune unattended: after this many seconds, move the
    /// centre by this many hertz.
    step: Option<(f64, f64)>,
    /// For trying the I/Q recorder unattended: record what is on screen
    /// to this file, from three seconds in.
    record_iq: Option<PathBuf>,
    /// Frames drawn and the time they took, for a line on how evenly the
    /// window was drawn: (frames, seconds, longest frame, frames over 25 ms).
    frames: (u32, f32, f32, u32),
}

struct App {
    engine: Option<Engine>,
    view: View,
    band: band::Band,
    /// The view last told to the engine.
    shown_sent: Option<(f64, f64, usize)>,
    rows_seen: u64,
    log: VecDeque<LogLine>,
    log_seen: u64,
    selected: Option<ChannelId>,
    /// Where messages and positions are sent on to, as in use and as being
    /// typed in the Feeds window.
    feeds: FeedOptions,
    feeds_edit: FeedOptions,
    feeds_open: bool,
    /// The About window is open.
    about_open: bool,
    select_hz: Option<f64>,
    tab: Tab,
    center_text: String,
    follow: bool,
    scan: bool,
    fast: bool,
    paused: bool,
    volume: f32,
    audio: Option<audio::Output>,
    /// Saves each call as Ogg Opus; `None` on unattended runs.
    recorder: Option<recorder::Recorder>,
    trail: VecDeque<Complex32>,
    trail_of: Option<ChannelId>,
    last_scatter: Vec<Complex32>,
    shot: Option<Shot>,
    started: Instant,
    error: Option<String>,
    aircraft: aircraft::Lookup,
    /// The network input: its URL, and for a plain stream its rate (kS/s)
    /// and sample format.
    net_url: String,
    net_rate_text: String,
    net_format: net::Format,
    net_eight_bit: bool,
    /// A DecSAT server's password: from `--password` or DECSAT_PASSWORD,
    /// or typed; never saved.
    net_password: String,
    /// A DecSAT server's radio: the key picked (empty for the first radio
    /// that covers the frequency), the radios the server listed (key, name)
    /// and a list that is on its way.
    decsat_radio: String,
    decsat_radios: Vec<decaero_engine::decsat::RadioInfo>,
    /// Power the antenna port of the server's radio. Off unless ticked.
    decsat_bias: bool,
    decsat_listing: Option<std::sync::mpsc::Receiver<RadioList>>,
    connecting: Option<std::sync::mpsc::Receiver<Opened>>,
    /// The radios this build drives, which one is picked, its rate and gains.
    radios: Vec<decaero_radio::RadioInfo>,
    radio_pick: usize,
    radio_rate: f64,
    radio_gains: Vec<decaero_radio::Gain>,
    /// Power on the antenna port for an LNA, applied when the radio starts.
    radio_bias: bool,
    /// Gain control of the radio that is running.
    radio_control: Option<Arc<dyn decaero_radio::RadioControl>>,
    /// An SDR++ server's controls for its radio, as last sent (and as
    /// changed here since), with the number of the copy.
    menu: Vec<Widget>,
    /// The input is a network one, connected.
    net_on: bool,
    /// Follow voice was just turned on: the next drag on the band is the
    /// range it looks in. And that range, Hz from the centre.
    follow_pick: bool,
    follow_range: Option<(f64, f64)>,
    /// `--follow-range`: the range for the first input.
    follow_range_arg: Option<(f64, f64)>,
    menu_seq: u64,
    /// A radio was asked for on the command line: show its gains at once.
    radio_arg: bool,
    /// The engine is on a live input (no pause, no file speed).
    live: bool,
    /// Which aircraft the right-hand table shows.
    filter: Filter,
    /// Leave out of the message log the messages that carry no text (most
    /// are acknowledgements, label `_d`).
    hide_empty: bool,
    /// ACARS messages with text written to a file a day as they come
    /// (`None`: the box is not ticked).
    acars_log: Option<acarslog::AcarsLog>,
    /// Settings kept between runs, where they are kept (`None`: this run
    /// neither reads nor writes them), and when they were last looked at.
    prefs: prefs::Prefs,
    prefs_path: Option<PathBuf>,
    prefs_checked: Instant,
    /// Which frequencies were in use when: the history, its picture, the
    /// file a live input's history is kept in, and (for a recording) the
    /// clock time its first sample is taken to have.
    lower: Lower,
    activity: activity::Activity,
    activity_panel: activity::Panel,
    stdc_panel: stdc::StdcPanel,
    activity_path: Option<PathBuf>,
    activity_always: bool,
    file_began: f64,
    /// The layout for fingers: on, which side panel is open, the on-screen
    /// keys while a box is being filled in, and the platform's file chooser.
    touch: bool,
    panel: Option<touch::Panel>,
    keypad: Option<touch::Keypad>,
    picker: Option<Box<dyn Picker>>,
    /// The input's oscillator wanders (an RTL-SDR, or `--noisy-osc` for a
    /// recording made with one): told to the engine when it starts.
    noisy_oscillator: bool,
    /// For the touch layout's line of figures: how long frames take.
    frames: touch::Frames,
}

impl App {
    /// A new centre frequency: kept, and sent to the engine (which tunes a
    /// live input to it).
    fn set_centre(&mut self, hz: f64) {
        let hz = hz.clamp(0.0, 99_999_999_999.0);
        // A live input really moves: the follow range stays on the same
        // frequencies.
        let moved = hz - self.center_hz();
        if self.live
            && let Some((lo, hi)) = self.follow_range
        {
            let range = (lo - moved, hi - moved);
            self.follow_range = Some(range);
            self.band.follow_range = Some(range);
            self.send(Command::FollowRange(Some(range)));
        }
        let text = format!("{:.6}", hz / 1e6);
        self.center_text = text.trim_end_matches('0').trim_end_matches('.').to_string();
        self.send(Command::SetCenter(hz));
    }

    /// A name for an I/Q recording of `lo..hi` (Hz from the centre): the
    /// time, where its middle is, and how wide it is.
    fn iq_path(&self, lo: f64, hi: f64) -> PathBuf {
        let (y, mo, d, h, mi, s) = recorder::civil(recorder::unix_now() as i64);
        let middle = (lo + hi) / 2.0;
        let place = if self.center_hz() > 0.0 {
            format!("{:.4}MHz", (self.center_hz() + middle) / 1e6)
        } else {
            format!("{:+.1}kHz", middle / 1e3)
        };
        recorder::Recorder::default_dir()
            .with_file_name("iq")
            .join(format!(
                "{y:04}{mo:02}{d:02}_{h:02}{mi:02}{s:02}Z_{place}_{:.0}kHz-wide.wav",
                (hi - lo) / 1e3
            ))
    }

    fn center_hz(&self) -> f64 {
        self.center_text
            .trim()
            .parse::<f64>()
            .map(|m| m * 1e6)
            .unwrap_or(0.0)
    }

    /// Start the engine on a source, a recording or a live one.
    fn start(&mut self, source: Box<dyn Source>) {
        let live = source.live();
        // The part of the band follow is kept to: as it was, or as the
        // settings or the command line gave it for the first input.
        self.follow_range = self.follow_range_arg.take().or(self.follow_range);
        // A new input: whatever menu it has is new too.
        self.menu.clear();
        self.menu_seq = u64::MAX;
        let engine = Engine::start(
            source,
            Options {
                realtime: !self.fast,
                center_hz: self.center_hz(),
                // Not while the range is still to be dragged.
                follow: self.follow && !self.follow_pick,
                follow_range: self.follow_range,
                // Beside the calls: the frames of 21000 bit/s calls that are
                // fax or data, whose layout is not known yet.
                raw_voice_dir: self.recorder.as_ref().map(|r| r.dir().join("21k")),
                noisy_oscillator: self.noisy_oscillator,
                feeds: self.feeds.clone(),
                ..Options::default()
            },
        );
        if let Some(a) = &mut self.audio {
            a.attach(engine.audio_tap());
        }
        self.engine = Some(engine);
        // A live input carries on the kept history; a recording gets a
        // history of its own, as if it had begun just now.
        self.file_began = recorder::unix_now();
        self.activity = match &self.activity_path {
            Some(path) if live || self.activity_always => {
                activity::Activity::kept(path, (self.file_began / 60.0) as u32)
            }
            _ => activity::Activity::new(),
        };
        self.band.follow_range = self.follow_range;
        // The engine starts with scan on.
        if !self.scan {
            self.send(Command::Scan(false));
        }
        self.live = live;
        // A live input that is not one of this machine's radios came in
        // over the network.
        self.net_on = live && self.radio_control.is_none();
        self.paused = false;
        self.band.clear();
        self.shown_sent = None;
        self.rows_seen = 0;
        self.log.clear();
        self.log_seen = 0;
        self.stdc_panel.clear();
        self.selected = None;
        self.error = None;
    }

    /// Ask for a recording: the platform's own chooser, or the desktop's
    /// file dialog.
    fn ask_file(&mut self) {
        match &mut self.picker {
            Some(p) => p.ask(),
            None => self.file_dialog(),
        }
    }

    #[cfg(not(target_os = "android"))]
    fn file_dialog(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("recordings", &["wav"])
            .pick_file()
        {
            self.open(&path);
        }
    }

    #[cfg(target_os = "android")]
    fn file_dialog(&mut self) {}

    fn open(&mut self, path: &std::path::Path) {
        match FileSource::open(path, true) {
            Ok(source) => self.start(Box::new(source)),
            Err(e) => self.error = Some(format!("{}: {e}", path.display())),
        }
    }

    /// Connect to the network input in the URL box. Connecting can take a
    /// while (or fail slowly), so it is done on a thread and picked up when
    /// it is ready.
    fn connect(&mut self) {
        let url = self.net_url.trim().to_string();
        let rate = self
            .net_rate_text
            .trim()
            .parse::<f64>()
            .map(|k| k * 1e3)
            .unwrap_or(0.0);
        let format = self.net_format;
        if url.starts_with("decsat://") {
            // A DecSAT server: its radio is started at the wanted rate (or
            // the next one up), on this centre frequency.
            let options = decaero_engine::decsat::DecsatOptions {
                center_hz: self.center_hz(),
                rate,
                bits: if self.net_eight_bit { 8 } else { 16 },
                password: Some(self.net_password.clone()).filter(|p| !p.is_empty()),
                // A `?radio=KEY` in the URL comes before this pick.
                radio: Some(self.decsat_radio.clone()).filter(|k| !k.is_empty()),
                // A `bias=on` in the URL switches it on too.
                bias_tee: self.decsat_bias,
                ..Default::default()
            };
            let (tx, rx) = std::sync::mpsc::channel();
            // A link that opens also brings the server's list of radios.
            let (list_tx, list_rx) = std::sync::mpsc::channel();
            self.decsat_listing = Some(list_rx);
            std::thread::spawn(move || {
                let opened = decaero_engine::decsat::open(&url, &options)
                    .inspect(|s| {
                        let radios = s.radios().to_vec();
                        let _ = list_tx.send(Ok(radios));
                    })
                    .map(|s| (Box::new(s) as Box<dyn Source>, None))
                    .map_err(|e| format!("{url}: {e}"));
                let _ = tx.send(opened);
            });
            self.connecting = Some(rx);
            self.error = None;
            return;
        }
        if !url.starts_with("sdrpp://") && rate <= 0.0 {
            self.error = Some("give the sample rate in kS/s for a plain stream".into());
            return;
        }
        let options = net::SdrppOptions {
            center_hz: self.center_hz(),
            eight_bit: self.net_eight_bit,
            compressed: true,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let opened = net::open(&url, rate, format, options)
                .map(|s| (Box::new(s) as Box<dyn Source>, None))
                .map_err(|e| format!("{url}: {e}"));
            let _ = tx.send(opened);
        });
        self.connecting = Some(rx);
        self.error = None;
    }

    /// Let go of the network input: the engine stops and the connection is
    /// closed. What is on screen stays.
    fn disconnect(&mut self) {
        self.engine = None;
        self.net_on = false;
        self.live = false;
        self.menu.clear();
        self.view.source = "disconnected".into();
    }

    /// Open the picked radio. This takes the device, so it happens only on
    /// the user's click (or `--radio`), and on a thread: some take a while.
    fn start_radio(&mut self) {
        let Some(info) = self.radios.get(self.radio_pick).cloned() else {
            return;
        };
        // Let go of whatever is running first: it may be this same radio.
        self.engine = None;
        self.radio_control = None;
        // The RTL-SDR's tuner wanders at L-band (docs/DESIGN.md).
        self.noisy_oscillator = info.key == "rtl";
        let request = decaero_radio::RadioRequest {
            key: info.key.clone(),
            center_hz: self.center_hz(),
            sample_rate: self.radio_rate,
            gains: self
                .radio_gains
                .iter()
                .map(|g| (g.name.clone(), g.value))
                .collect(),
            bias_tee: self.radio_bias,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let opened = decaero_radio::open(&request)
                .map(|s| {
                    let control = s.control();
                    (Box::new(s) as Box<dyn Source>, control)
                })
                .map_err(|e| format!("{}: {e}", info.name));
            let _ = tx.send(opened);
        });
        self.connecting = Some(rx);
        self.error = None;
    }

    /// The picked radio changed: take its lowest rate and its default gains.
    fn pick_radio(&mut self, index: usize) {
        self.radio_pick = index;
        if let Some(info) = self.radios.get(index) {
            self.radio_rate = info.rates.first().copied().unwrap_or(2e6);
            self.radio_gains = info.gains.clone();
            // What was last used with this radio, where it still fits.
            if let Some(rate) = self.prefs.read::<f64>(&format!("rate.{}", info.key))
                && info.rates.iter().any(|r| (r - rate).abs() < 1.0)
            {
                self.radio_rate = rate;
            }
            for g in &mut self.radio_gains {
                if let Some(v) = self
                    .prefs
                    .read::<f64>(&format!("gain.{}.{}", info.key, g.name))
                {
                    g.value = v.clamp(g.min, g.max);
                }
            }
        }
    }

    /// Put the settings as they are now into `prefs`.
    fn remember(&mut self) {
        let p = &mut self.prefs;
        p.set("center_mhz", self.center_text.trim());
        p.set("follow", self.follow && !self.follow_pick);
        p.set(
            "follow_range",
            self.follow_range
                .map_or(String::new(), |(lo, hi)| format!("{lo:.0}:{hi:.0}")),
        );
        p.set("scan", self.scan);
        p.set("hide_empty", self.hide_empty);
        p.set("acars_log", self.acars_log.is_some());
        p.set("live_lookup", self.aircraft.live());
        p.set("volume", format!("{:.2}", self.volume));
        p.set(
            "tab",
            match self.tab {
                Tab::Messages => "messages",
                Tab::Signalling => "signalling",
            },
        );
        p.set(
            "aircraft",
            match self.filter {
                Filter::All => "all",
                Filter::Us => "us",
                Filter::Military => "military",
            },
        );
        p.set(
            "lower",
            match self.lower {
                Lower::Calls => "calls",
                Lower::Activity => "activity",
                Lower::Stdc => "stdc",
            },
        );
        p.set("stdc_log", self.stdc_panel.log.is_some());
        p.set("activity_span", self.activity_panel.span.label());
        p.set("net_url", &self.net_url);
        p.set("net_rate_ks", self.net_rate_text.trim());
        p.set("net_format", self.net_format.label());
        p.set("net_8bit", self.net_eight_bit);
        p.set("decsat_radio", &self.decsat_radio);
        p.set("decsat_bias_tee", self.decsat_bias);
        p.set("json_udp", &self.feeds.json_udp);
        p.set("sbs", &self.feeds.sbs);
        p.set("station", &self.feeds.station);
        p.set("bias_tee", self.radio_bias);
        if let Some(info) = self.radios.get(self.radio_pick) {
            p.set("radio", &info.key);
            p.set(&format!("rate.{}", info.key), self.radio_rate);
            for g in &self.radio_gains {
                p.set(&format!("gain.{}.{}", info.key, g.name), g.value);
            }
        }
    }

    /// Take the settings of the last run. What the command line gave stays.
    fn recall(&mut self, given: &Given) {
        let p = self.prefs.clone();
        if !given.center
            && let Some(v) = p.get("center_mhz")
        {
            self.center_text = v.to_string();
        }
        self.follow = p.read("follow").unwrap_or(self.follow);
        self.scan = p.read("scan").unwrap_or(self.scan);
        self.volume = p
            .read::<f32>("volume")
            .unwrap_or(self.volume)
            .clamp(0.0, 1.0);
        if let Some(a) = &self.audio {
            a.set_volume(self.volume);
        }
        if p.get("tab") == Some("signalling") {
            self.tab = Tab::Signalling;
        }
        self.hide_empty = p.read("hide_empty").unwrap_or(false);
        if p.read("acars_log").unwrap_or(false) && self.acars_log.is_none() {
            self.acars_log = Some(acarslog::AcarsLog::new(acarslog::AcarsLog::default_dir()));
        }
        // On unless turned off: asked for (2026-11-21) to correct the
        // database's military marks.
        self.aircraft
            .set_live(p.read("live_lookup").unwrap_or(true));
        self.filter = match p.get("aircraft") {
            Some("us") => Filter::Us,
            Some("military") => Filter::Military,
            _ => Filter::All,
        };
        if self.follow_range_arg.is_none()
            && let Some((lo, hi)) = p.get("follow_range").and_then(|v| v.split_once(':'))
            && let (Ok(lo), Ok(hi)) = (lo.parse::<f64>(), hi.parse::<f64>())
        {
            self.follow_range_arg = Some((lo, hi));
        }
        match p.get("lower") {
            Some("activity") => self.lower = Lower::Activity,
            Some("stdc") => self.lower = Lower::Stdc,
            _ => {}
        }
        if p.read("stdc_log").unwrap_or(false) && self.stdc_panel.log.is_none() {
            self.stdc_panel.log = Some(stdc::StdcLog::new(stdc::StdcLog::default_dir()));
        }
        if let Some(span) = p.get("activity_span").and_then(activity::Span::parse) {
            self.activity_panel.span = span;
        }
        if !given.net {
            if let Some(v) = p.get("net_url").filter(|v| !v.is_empty()) {
                self.net_url = v.to_string();
            }
            if let Some(v) = p.get("net_rate_ks").filter(|v| !v.is_empty()) {
                self.net_rate_text = v.to_string();
            }
            if let Some(f) = p.get("net_format").and_then(net::Format::parse) {
                self.net_format = f;
            }
            self.net_eight_bit = p.read("net_8bit").unwrap_or(false);
        }
        // Kept with a URL from the command line too: a `?radio=` there wins.
        self.decsat_radio = p.get("decsat_radio").unwrap_or_default().to_string();
        self.decsat_bias = p.read("decsat_bias_tee").unwrap_or(false);
        if !given.feeds {
            self.feeds = FeedOptions {
                json_udp: p.get("json_udp").unwrap_or_default().to_string(),
                sbs: p.get("sbs").unwrap_or_default().to_string(),
                station: p.get("station").unwrap_or_default().to_string(),
            };
            self.feeds_edit = self.feeds.clone();
        }
        if !given.radio {
            // Only a choice: no radio is opened until Start radio is pressed.
            self.radio_bias = p.read("bias_tee").unwrap_or(false);
            if let Some(i) = p
                .get("radio")
                .and_then(|key| self.radios.iter().position(|r| r.key == key))
            {
                self.pick_radio(i);
            }
        }
    }

    /// Once a second: write the settings if they have changed.
    fn keep_prefs(&mut self) {
        let Some(path) = self.prefs_path.clone() else {
            return;
        };
        if self.prefs_checked.elapsed().as_secs_f32() < 1.0 {
            return;
        }
        self.prefs_checked = Instant::now();
        let before = self.prefs.clone();
        self.remember();
        if self.prefs != before
            && let Err(e) = self.prefs.save(&path)
        {
            self.error = Some(format!("settings not saved to {}: {e}", path.display()));
            // Do not try again every second.
            self.prefs_path = None;
        }
    }

    /// The time on the activity history's clock: the real one for a live
    /// input, the recording's own for a file (so a fast or paused playback
    /// is laid out as it was recorded).
    fn activity_now(&self) -> f64 {
        if self.live {
            recorder::unix_now()
        } else {
            self.file_began + self.view.seconds
        }
    }

    fn send(&self, c: Command) {
        if let Some(e) = &self.engine {
            e.send(c);
        }
    }

    /// Ask the DecSAT server in the URL box which radios it has. The answer
    /// arrives in `pull`.
    fn list_decsat_radios(&mut self) {
        let url = self.net_url.trim().to_string();
        let options = decaero_engine::decsat::DecsatOptions {
            password: Some(self.net_password.clone()).filter(|p| !p.is_empty()),
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let radios = decaero_engine::decsat::probe(&url, &options)
                .map(|info| info.radios)
                .map_err(|e| format!("{url}: {e}"));
            let _ = tx.send(radios);
        });
        self.decsat_listing = Some(rx);
        self.error = None;
    }

    /// The DecSAT server's radio: a list to pick from and a button that
    /// asks the server for it. Both layouts draw this.
    fn decsat_radio_ui(&mut self, ui: &mut egui::Ui, width: f32) {
        const AUTO: &str = "radio: first that fits";
        let shown = if self.decsat_radio.is_empty() {
            AUTO.to_string()
        } else {
            // The server's name for the key, or the key when no list is here.
            self.decsat_radios
                .iter()
                .find(|r| r.key == self.decsat_radio)
                .map_or(self.decsat_radio.clone(), |r| r.name.clone())
        };
        egui::ComboBox::from_id_salt("decsat-radio")
            .selected_text(shown)
            .width(width)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.decsat_radio, String::new(), AUTO);
                for r in &self.decsat_radios {
                    ui.selectable_value(&mut self.decsat_radio, r.key.clone(), &r.name);
                }
                if self.decsat_radios.is_empty() {
                    ui.weak("List asks the server for its radios");
                }
            })
            .response
            .on_hover_text("The server's radio. A server lists each radio type it can drive, also when that radio is not connected.");
        if self.decsat_listing.is_some() && self.connecting.is_none() {
            ui.label(RichText::new("asking…").color(WARN));
        } else if ui
            .add_enabled(
                !self.net_on && self.connecting.is_none(),
                egui::Button::new("List"),
            )
            .on_hover_text("Ask the server which radios it has")
            .clicked()
        {
            self.list_decsat_radios();
        }
        // The bias tee of the picked radio. With no list, or no pick, the
        // box is there and the server refuses a radio that has none.
        let picked = self
            .decsat_radios
            .iter()
            .find(|r| r.key == self.decsat_radio);
        let label = match picked.map(|r| &r.bias_tee) {
            Some(None) => None,
            Some(Some(volts)) => Some(format!("bias-T {volts}")),
            None => Some("bias-T".to_string()),
        };
        match label {
            Some(label) => {
                ui.add_enabled(!self.net_on, egui::Checkbox::new(&mut self.decsat_bias, label))
                    .on_hover_text("Power the antenna port of the server's radio. It is set when the link opens: disconnect, change it, connect again. Only for an aerial or amplifier that needs the power.")
                    .on_disabled_hover_text("Set when the link opens: disconnect to change it.");
            }
            // This radio has no bias tee.
            None => self.decsat_bias = false,
        }
    }

    fn pull(&mut self) {
        // A DecSAT server's list of radios.
        if let Some(rx) = &self.decsat_listing {
            use std::sync::mpsc::TryRecvError;
            match rx.try_recv() {
                Ok(Ok(radios)) => {
                    self.decsat_radios = radios;
                    self.decsat_listing = None;
                }
                Ok(Err(e)) => {
                    self.error = Some(e);
                    self.decsat_listing = None;
                }
                // A link that did not open sends no list.
                Err(TryRecvError::Disconnected) => self.decsat_listing = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        // A recording picked with the platform's chooser.
        if let Some(path) = self.picker.as_mut().and_then(|p| p.poll()) {
            self.open(&path);
        }
        // A connection that was being made.
        if let Some(rx) = &self.connecting
            && let Ok(result) = rx.try_recv()
        {
            self.connecting = None;
            match result {
                Ok((source, control)) => {
                    self.radio_control = control;
                    self.start(source);
                }
                Err(e) => self.error = Some(e),
            }
        }
        let Some(engine) = &self.engine else { return };
        self.view = engine.view();
        let rows = engine.rows_after(self.rows_seen);
        if let Some((seq, _)) = rows.last() {
            self.rows_seen = *seq;
        }
        self.band.push_rows(
            rows.into_iter().map(|(_, r)| r),
            self.view.floor_db,
            if self.view.live {
                self.view.center_hz
            } else {
                0.0
            },
        );
        // Tell the engine what is on screen when that changes: zoomed in,
        // it makes a finer spectrum of just that part.
        if self.band.shown != self.shown_sent
            && let Some((lo_hz, hi_hz, pixels)) = self.band.shown
        {
            self.shown_sent = self.band.shown;
            engine.send(Command::Show {
                lo_hz,
                hi_hz,
                pixels,
            });
        }
        for line in engine.log_after(self.log_seen) {
            self.log_seen = line.seq;
            if let Some(log) = &mut self.acars_log
                && acarslog::AcarsLog::wanted(&line)
            {
                let info = line.aes.map(|a| self.aircraft.get(a)).unwrap_or_default();
                let mhz = match self.view.channels.iter().find(|c| c.id == line.channel) {
                    Some(c) if self.view.center_hz > 0.0 => {
                        (self.view.center_hz + c.carrier_hz) / 1e6
                    }
                    _ => 0.0,
                };
                // When it was heard: the recording's own clock for a file.
                if let Err(e) = log.write(self.file_began + line.seconds, &line, &info, mhz) {
                    self.error = Some(e);
                    self.acars_log = None;
                }
            }
            self.log.push_back(line);
        }
        for m in engine.stdc_after(self.stdc_panel.seen) {
            if let Some(log) = &mut self.stdc_panel.log {
                let mhz = match self.view.channels.iter().find(|c| c.id == m.channel) {
                    Some(c) if self.view.center_hz > 0.0 => {
                        (self.view.center_hz + c.carrier_hz) / 1e6
                    }
                    _ => 0.0,
                };
                if let Err(e) = log.write(self.file_began + m.seconds, &m, mhz) {
                    self.error = Some(e);
                    self.stdc_panel.log = None;
                }
            }
            self.stdc_panel.push(m);
        }
        while self.log.len() > 3000 {
            self.log.pop_front();
        }
        // Every call goes to its own Ogg Opus file.
        let voice = engine.take_recorded();
        if let Some(rec) = &mut self.recorder {
            for (channel, pcm) in &voice {
                let hz = self
                    .view
                    .channels
                    .iter()
                    .find(|c| c.id == *channel)
                    .map_or(0.0, |c| c.carrier_hz);
                rec.feed(*channel, hz, pcm);
            }
            rec.center_hz = self.view.center_hz;
            let ended: Vec<_> = self
                .view
                .calls
                .iter()
                .filter(|c| c.end_s.is_some() && rec.recording(c.channel))
                .map(|c| recorder::Ended {
                    channel: c.channel,
                    aes: c.aes,
                    ges: c.ges,
                    aircraft: c
                        .aes
                        .map(|a| self.aircraft.get(a).short())
                        .unwrap_or_default(),
                })
                .collect();
            rec.tidy(&ended);
        }
        // Which frequencies are in use, for the activity map.
        let now = self.activity_now();
        self.activity
            .note(now, self.view.center_hz, &self.view.channels);
        if let Some(e) = self.activity.error.take() {
            self.error = Some(e);
        }

        // Keep a selection: the one asked for on the command line, else the
        // call being listened to, else the first channel.
        if let Some(hz) = self.select_hz
            && let Some(c) = self.view.channels.iter().min_by(|a, b| {
                (a.carrier_hz - hz)
                    .abs()
                    .total_cmp(&(b.carrier_hz - hz).abs())
            })
            && (c.carrier_hz - hz).abs() < 3000.0
        {
            self.selected = Some(c.id);
        }
        if self
            .selected
            .is_none_or(|id| !self.view.channels.iter().any(|c| c.id == id))
        {
            self.selected = self
                .view
                .listening
                .or_else(|| self.view.channels.first().map(|c| c.id));
        }
        if self.trail_of != self.selected {
            self.trail.clear();
            self.trail_of = self.selected;
            self.last_scatter.clear();
        }
        if let Some(c) = self
            .selected
            .and_then(|id| self.view.channels.iter().find(|c| c.id == id))
            && c.scatter != self.last_scatter
        {
            self.last_scatter.clone_from(&c.scatter);
            self.trail.extend(c.scatter.iter().copied());
            while self.trail.len() > TRAIL {
                self.trail.pop_front();
            }
        }
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        if let Some(shot) = &mut self.shot
            && let Some((at, by)) = shot.step
            && self.started.elapsed().as_secs_f64() >= at
        {
            shot.step = None;
            self.set_centre(self.center_hz() + by);
        }
        if let Some(shot) = &mut self.shot
            && self.started.elapsed().as_secs_f64() >= 3.0
            && let Some((lo, hi, _)) = self.band.shown
            && let Some(path) = shot.record_iq.take()
        {
            self.send(Command::RecordIq(Some((path, lo, hi))));
        }
        let Some(shot) = &mut self.shot else { return };
        // The first seconds (start-up, textures being made) are left out.
        let dt = ctx.input(|i| i.unstable_dt);
        if self.started.elapsed().as_secs_f32() > 3.0 && shot.requested.is_none() {
            let f = &mut shot.frames;
            *f = (f.0 + 1, f.1 + dt, f.2.max(dt), f.3 + u32::from(dt > 0.025));
        }
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = image {
            let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
            match image::save_buffer(
                &shot.path,
                &rgba,
                image.size[0] as u32,
                image.size[1] as u32,
                image::ColorType::Rgba8,
            ) {
                Ok(()) => {
                    let (n, total, worst, slow) = shot.frames;
                    eprintln!(
                        "frames: {n}, mean {:.1} ms, longest {:.1} ms, {slow} over 25 ms",
                        total / n.max(1) as f32 * 1e3,
                        worst * 1e3
                    );
                    eprintln!("screenshot saved to {}", shot.path.display())
                }
                Err(e) => eprintln!("cannot save {}: {e}", shot.path.display()),
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if shot.requested.is_none() && self.started.elapsed().as_secs_f64() >= shot.after {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            shot.requested = Some(Instant::now());
        } else if shot.requested.is_some_and(|t| t.elapsed().as_secs() > 3) {
            eprintln!("screenshot not delivered; quitting");
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn selected(&self) -> Option<&ChannelStatus> {
        self.selected
            .and_then(|id| self.view.channels.iter().find(|c| c.id == id))
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let running = self.engine.is_some() && !self.paused;
            let label = if running { "⏸ Pause" } else { "▶ Play" };
            let button = egui::Button::new(RichText::new(label).size(15.0).color(if running { GOOD } else { TEXT }))
                .fill(if running { GREEN_FILL } else { PANEL2 });
            if ui.add(button).clicked() && self.engine.is_some() {
                self.paused = !self.paused;
                self.send(Command::Pause(self.paused));
            }
            // Record the part of the band on screen as I/Q, to work on later.
            let recording = self.view.iq_recording.is_some();
            let label = if recording { "■ I/Q" } else { "● I/Q" };
            let hint = "Record the part of the band on screen as I/Q (a 16-bit WAV in Documents/DecAero/iq). Zoom in on what you want first.";
            if self.engine.is_some() && ui.selectable_label(recording, label).on_hover_text(hint).clicked() {
                if recording {
                    self.send(Command::RecordIq(None));
                } else if let Some((lo, hi, _)) = self.band.shown {
                    self.send(Command::RecordIq(Some((self.iq_path(lo, hi), lo, hi))));
                }
            }
            if ui.button("Open…").clicked() {
                self.ask_file();
            }
            ui.separator();
            ui.add(egui::TextEdit::singleline(&mut self.net_url).desired_width(170.0).hint_text("sdrpp://host:5259"))
                .on_hover_text("sdrpp://HOST[:5259] for an SDR++ server; decsat://HOST[:5262][?radio=KEY] for a DecSAT server; tcp://HOST:PORT, listen://ADDR:PORT or udp://ADDR:PORT for plain I/Q");
            if self.net_url.trim().starts_with("decsat://") {
                self.decsat_radio_ui(ui, 150.0);
                ui.checkbox(&mut self.net_eight_bit, "8 bit").on_hover_text("Half the traffic; 16 bits if not ticked");
                ui.add(egui::TextEdit::singleline(&mut self.net_rate_text).desired_width(46.0))
                    .on_hover_text("sample rate wanted, kS/s: the radio's next rate up is used");
                ui.add(egui::TextEdit::singleline(&mut self.net_password).password(true).desired_width(70.0).hint_text("password"))
                    .on_hover_text("The server's password, if it has one. It is not saved.");
            } else if self.net_url.trim().starts_with("sdrpp://") {
                ui.checkbox(&mut self.net_eight_bit, "8 bit").on_hover_text("Half the traffic; each block is scaled to its peak");
            } else {
                ui.add(egui::TextEdit::singleline(&mut self.net_rate_text).desired_width(46.0)).on_hover_text("sample rate, kS/s");
                egui::ComboBox::from_id_salt("net-format").selected_text(self.net_format.label()).width(64.0).show_ui(ui, |ui| {
                    for f in [net::Format::I8, net::Format::U8, net::Format::I16, net::Format::F32] {
                        ui.selectable_value(&mut self.net_format, f, f.label());
                    }
                });
            }
            if self.connecting.is_some() {
                ui.label(RichText::new("connecting…").color(WARN));
            } else if self.net_on {
                // Connected: the same button lets go of the server.
                if ui.button("Disconnect").on_hover_text("Stop and close the connection").clicked() {
                    self.disconnect();
                }
            } else if ui.button("Connect").clicked() {
                self.connect();
            }
            ui.separator();
            // A radio of this machine.
            if !self.radios.is_empty() {
                let picked = self.radios.get(self.radio_pick).map_or(String::new(), |r| r.name.clone());
                let mut pick = self.radio_pick;
                egui::ComboBox::from_id_salt("radio").selected_text(picked).width(150.0).show_ui(ui, |ui| {
                    for (i, r) in self.radios.iter().enumerate() {
                        ui.selectable_value(&mut pick, i, &r.name);
                    }
                });
                if pick != self.radio_pick {
                    self.pick_radio(pick);
                }
                let rates = self.radios.get(self.radio_pick).map(|r| r.rates.clone()).unwrap_or_default();
                egui::ComboBox::from_id_salt("radio-rate")
                    .selected_text(format!("{:.3} MS/s", self.radio_rate / 1e6))
                    .width(86.0)
                    .show_ui(ui, |ui| {
                        for r in rates {
                            ui.selectable_value(&mut self.radio_rate, r, format!("{:.3} MS/s", r / 1e6));
                        }
                    });
                // Only for radios that have one, and never on by itself.
                if let Some(volts) = self.radios.get(self.radio_pick).and_then(|r| r.bias_tee) {
                    ui.checkbox(&mut self.radio_bias, "bias-T").on_hover_text(format!(
                        "{volts} on the antenna port for an LNA. Takes effect when the radio is started."
                    ));
                } else {
                    self.radio_bias = false;
                }
                if self.connecting.is_none()
                    && ui.button("Start radio").on_hover_text("Opens the radio, receive only, tuned to the centre frequency").clicked()
                {
                    self.start_radio();
                }
                ui.separator();
            }
            // The centre frequency in big digits, as DecSAT's: scroll or
            // click a digit to step it, right-click to zero from there down.
            let mut hz = self.center_hz();
            if freq_display::show(ui, &mut hz, 0.0, 99_999_999_999.0, 30.0) {
                self.set_centre(hz);
            }
            ui.label(RichText::new("Hz").color(DIM)).on_hover_text(
                "Centre frequency. Scroll or click a digit to step it, right-click to zero it and those after it. On the band, drag with the middle button to tune.",
            );
            ui.separator();
            if ui.toggle_value(&mut self.follow, "Follow voice").on_hover_text("Start a decoder on every new carrier and every voice channel a P channel assigns. After turning it on, drag across the band where it should look: it starts once you have (drag across all of it for everywhere).").changed() {
                // Turned on: nothing is started yet. The next drag on the
                // band says where to look, and follow begins there. Either
                // way the old range is dropped.
                self.follow_pick = self.follow;
                self.follow_range = None;
                self.band.follow_range = None;
                self.send(Command::Follow(false));
                self.send(Command::FollowRange(None));
            }
            if ui.toggle_value(&mut self.scan, "Scan").on_hover_text("Listen to the newest call").changed() {
                self.send(Command::Scan(self.scan));
            }
            ui.toggle_value(&mut self.feeds_open, "Feeds").on_hover_text("Send ACARS messages (JSON over UDP) and ADS-C positions (SBS) to other programs");
            ui.label(RichText::new("vol").color(DIM));
            if ui.add(egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false)).changed()
                && let Some(a) = &self.audio
            {
                a.set_volume(self.volume);
            }
            ui.separator();
            ui.label(RichText::new(&self.view.source).color(DIM));
        });
        // On its own line: at the end of the bar it was off a narrow window.
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).color(BAD));
        }
    }

    /// Gain sliders of the picked radio; they act at once on a running one.
    fn gain_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("gain").color(DIM));
            let mut changed = Vec::new();
            for g in &mut self.radio_gains {
                if g.max - g.min <= 1.0 && g.step >= 1.0 {
                    // A switch.
                    let mut on = g.value >= 0.5;
                    if ui.checkbox(&mut on, &g.name).changed() {
                        g.value = f64::from(u8::from(on));
                        changed.push((g.name.clone(), g.value));
                    }
                } else {
                    ui.label(RichText::new(&g.name).color(DIM));
                    let slider = egui::Slider::new(&mut g.value, g.min..=g.max).step_by(g.step);
                    if ui.add(slider).changed() {
                        changed.push((g.name.clone(), g.value));
                    }
                }
            }
            if let Some(control) = &self.radio_control {
                for (name, value) in changed {
                    if let Err(e) = control.set_gain(&name, value) {
                        self.error = Some(e.to_string());
                    }
                }
            }
        });
    }

    /// The controls an SDR++ server hands out for its radio (sample rate,
    /// gains and so on): a change is sent to the server, which answers with
    /// the controls as they then stand.
    fn server_bar(&mut self, ui: &mut Ui) {
        let mut changed: Vec<(String, Value)> = Vec::new();
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("server").color(DIM));
            let mut enabled = true;
            for w in &mut self.menu {
                ui.add_enabled_ui(enabled, |ui| match w {
                    Widget::Label(text) => {
                        ui.label(RichText::new(text.as_str()).color(DIM));
                    }
                    Widget::Text(text) => {
                        ui.label(text.as_str());
                    }
                    Widget::Disabled(_) => {}
                    Widget::Combo { id, value, items } => {
                        let now = items.get(*value as usize).cloned().unwrap_or_default();
                        let before = *value;
                        egui::ComboBox::from_id_salt(id.as_str())
                            .selected_text(now)
                            .show_ui(ui, |ui| {
                                for (i, item) in items.iter().enumerate() {
                                    ui.selectable_value(value, i as i32, item);
                                }
                            });
                        if *value != before {
                            changed.push((id.clone(), Value::Int(*value)));
                        }
                    }
                    Widget::Button { id } => {
                        if ui.button(smgui::shown(id)).clicked() {
                            changed.push((id.clone(), Value::Pressed));
                        }
                    }
                    Widget::Radio { id, on } => {
                        if ui.radio(*on, smgui::shown(id)).clicked() {
                            changed.push((id.clone(), Value::Pressed));
                        }
                    }
                    Widget::SliderInt {
                        id,
                        value,
                        min,
                        max,
                    } => {
                        if ui.add(egui::Slider::new(value, *min..=*max)).changed() {
                            changed.push((id.clone(), Value::Int(*value)));
                        }
                    }
                    Widget::SliderFloat {
                        id,
                        value,
                        min,
                        max,
                        step,
                    } => {
                        let slider =
                            egui::Slider::new(value, *min..=*max).step_by(f64::from(*step));
                        if ui.add(slider).changed() {
                            changed.push((id.clone(), Value::Float(*value)));
                        }
                    }
                    Widget::InputInt { id, value } => {
                        if ui.add(egui::DragValue::new(value)).changed() {
                            changed.push((id.clone(), Value::Int(*value)));
                        }
                    }
                    Widget::Checkbox { id, value } => {
                        if ui.checkbox(value, smgui::shown(id)).changed() {
                            changed.push((id.clone(), Value::Bool(*value)));
                        }
                    }
                    Widget::InputText { id, value } => {
                        let edit = ui.add(egui::TextEdit::singleline(value).desired_width(120.0));
                        if edit.lost_focus() {
                            changed.push((id.clone(), Value::Text(value.clone())));
                        }
                    }
                });
                if let Widget::Disabled(on) = w {
                    enabled = !*on;
                }
            }
        });
        for (id, value) in changed {
            self.send(Command::Menu { id, value });
        }
    }

    fn feeds_window(&mut self, ui: &mut Ui) {
        let mut open = self.feeds_open;
        egui::Window::new("Feeds")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ui.ctx(), |ui| {
                egui::Grid::new("feeds").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                    ui.label("ACARS as JSON over UDP");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.feeds_edit.json_udp)
                            .hint_text("host:port, host:port")
                            .desired_width(260.0),
                    )
                    .on_hover_text("One datagram a message, in JAERO's JSONdump layout. Several collectors: separate them with commas.");
                    ui.end_row();
                    ui.label("ADS-C positions as SBS");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.feeds_edit.sbs)
                            .hint_text("listen:30003  or  host:port")
                            .desired_width(260.0),
                    )
                    .on_hover_text("BaseStation MSG,3 lines over TCP. listen:PORT lets a map connect to us (listen:127.0.0.1:PORT for this computer only); host:port connects to the map.");
                    ui.end_row();
                    ui.label("Station name");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.feeds_edit.station)
                            .hint_text("optional, goes in the JSON")
                            .desired_width(260.0),
                    );
                    ui.end_row();
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let changed = self.feeds_edit != self.feeds;
                    if ui.add_enabled(changed, egui::Button::new("Apply")).clicked() {
                        self.feeds = self.feeds_edit.clone();
                        self.send(Command::Feeds(self.feeds.clone()));
                    }
                    let f = &self.view.feeds;
                    let state = if !f.error.is_empty() {
                        RichText::new(f.error.clone()).color(BAD)
                    } else {
                        RichText::new(format!(
                            "JSON: {} sent to {} · SBS: {} sent, {} connected",
                            f.json_sent, f.json_targets, f.sbs_sent, f.sbs_peers
                        ))
                        .color(DIM)
                    };
                    ui.label(state.size(11.0));
                });
                ui.label(
                    RichText::new("Positions come from aircraft (R and T channels, C-band); the L-band P channels carry the ground's side.")
                        .color(DIM)
                        .size(11.0),
                );
            });
        self.feeds_open = open;
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.toggle_value(&mut self.about_open, "About")
                .on_hover_text("The version, GitHub and donations");
            ui.separator();
            for part in self.status_parts() {
                ui.label(RichText::new(part).color(DIM));
                ui.separator();
            }
        });
    }

    /// How things stand, a phrase each.
    fn status_parts(&self) -> Vec<String> {
        {
            let v = &self.view;
            let state = if self.engine.is_none() {
                "no input: open a recording"
            } else if v.paused {
                "paused"
            } else if v.ended {
                "ended"
            } else {
                "playing"
            };
            let live = v.channels.iter().filter(|c| !c.closed).count();
            let locked = v.channels.iter().filter(|c| c.locked).count();
            let calls = v
                .channels
                .iter()
                .filter(|c| c.kind == Kind::C && c.locked)
                .count();
            let cpu: f32 = v.channels.iter().map(|c| c.cpu).sum::<f32>() + v.load;
            vec![
                state.to_string(),
                format!("{:.0} s", v.seconds),
                format!("{live} decoders, {locked} locked"),
                format!("{calls} calls"),
                format!("CPU {:.0}% of a core", cpu * 100.0),
                format!(
                    "{} · {}",
                    decaero_engine::vector_level(),
                    format_args!("{} blocks lost", v.dropped_blocks)
                ),
                match &v.iq_recording {
                    Some((path, seconds)) => {
                        format!("I/Q {} · {}", clock(*seconds), path.display())
                    }
                    None => v.iq_note.clone(),
                },
                match &self.recorder {
                    Some(r) if r.open_calls() > 0 => format!(
                        "recording {} call(s) to {}",
                        r.open_calls(),
                        r.dir().display()
                    ),
                    Some(r) => r.error.clone().unwrap_or_else(|| match &r.last {
                        Some(p) => format!("last call saved: {}", p.display()),
                        None => format!("calls are saved to {}", r.dir().display()),
                    }),
                    None => "not recording".to_string(),
                },
                {
                    let f = &v.feeds;
                    if !f.error.is_empty() {
                        f.error.clone()
                    } else if f.json_targets == 0 && !f.sbs_on {
                        "feeds off".to_string()
                    } else {
                        let mut parts = Vec::new();
                        if f.json_targets > 0 {
                            parts.push(format!("JSON {} sent", f.json_sent));
                        }
                        if f.sbs_on {
                            parts.push(format!(
                                "SBS {} sent, {} connected",
                                f.sbs_sent, f.sbs_peers
                            ));
                        }
                        parts.join(" · ")
                    }
                },
            ]
        }
    }

    /// The table of channels. With fingers it is cut down to what picks
    /// one (tag, frequency, mode): its figures are in the decoder's panel.
    fn channel_list(&mut self, ui: &mut Ui) {
        let touch = self.touch;
        if !touch {
            ui.label(RichText::new("Channels").color(WHITE).size(14.0));
        }
        let mut channels: Vec<&ChannelStatus> = self.view.channels.iter().collect();
        channels.sort_by(|a, b| a.carrier_hz.total_cmp(&b.carrier_hz));
        let mut pick = None;
        let mut listen = None;
        let mut delete = None;
        egui::ScrollArea::vertical()
            .id_salt("channels")
            .max_height(if touch { ui.available_height() } else { 230.0 })
            .auto_shrink([false, !touch])
            .show(ui, |ui| {
                egui::Grid::new("channel-table")
                    .num_columns(6)
                    .spacing([8.0, 3.0])
                    .striped(true)
                    .show(ui, |ui| {
                        if !touch {
                            for h in ["", "kHz", "mode", "Eb/N0", "FEC", ""] {
                                ui.label(RichText::new(h).color(DIM).size(11.0));
                            }
                            ui.end_row();
                        }
                        for c in channels {
                            let (tag, colour) = tag(c);
                            chip(ui, tag, colour);
                            let hz = format!("{:+.2}", c.carrier_hz / 1e3);
                            let on = self.selected == Some(c.id);
                            if ui
                                .selectable_label(on, RichText::new(hz).monospace())
                                .clicked()
                            {
                                pick = Some(c.id);
                            }
                            let listening = self.view.listening == Some(c.id);
                            let mode =
                                format!("{}{}", c.label(), if listening { " 🔊" } else { "" });
                            if ui.selectable_label(listening, mode).clicked() && c.kind == Kind::C {
                                listen = Some(if listening { None } else { Some(c.id) });
                            }
                            if touch {
                                // Only what picks a channel.
                            } else if has_figures(c) {
                                ui.label(format!("{:.1}", c.eb_n0_db));
                                load_bar(ui, c.fec_load, 46.0);
                            } else {
                                ui.label(RichText::new("–").color(DIM));
                                ui.label(
                                    RichText::new(if c.closed { "" } else { "search" })
                                        .color(ORANGE)
                                        .size(11.0),
                                );
                            }
                            // With fingers the decoder's own Delete button
                            // is the one to press: this one is too small.
                            if touch {
                            } else if ui
                                .small_button(RichText::new("×").color(DIM))
                                .on_hover_text("Delete this decoder")
                                .clicked()
                            {
                                delete = Some(c.id);
                            }
                            ui.end_row();
                        }
                    });
            });
        // Del deletes the selected decoder, unless a text box has the keys.
        if delete.is_none()
            && !ui.ctx().egui_wants_keyboard_input()
            && ui.input(|i| i.key_pressed(egui::Key::Delete))
        {
            delete = self.selected;
        }
        if let Some(id) = delete {
            self.send(Command::Remove(id));
        }
        if let Some(id) = pick {
            self.selected = Some(id);
            self.select_hz = None;
        }
        if let Some(l) = listen {
            self.scan = false;
            self.send(Command::Listen(l));
        }
    }

    fn left(&mut self, ui: &mut Ui) {
        self.channel_list(ui);
        ui.separator();
        self.decoder_scroll(ui);
    }

    /// The selected channel's decoder, scrolling in what room is left.
    fn decoder_scroll(&mut self, ui: &mut Ui) {
        let Some(c) = self.selected().cloned() else {
            ui.label(RichText::new("No channel yet.").color(DIM));
            return;
        };
        egui::ScrollArea::vertical()
            .id_salt("decoder")
            .auto_shrink([false, false])
            .show(ui, |ui| self.decoder_panel(ui, &c));
    }

    fn decoder_panel(&mut self, ui: &mut Ui, c: &ChannelStatus) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{:+.2} kHz · {} {}",
                    c.carrier_hz / 1e3,
                    if matches!(c.kind, Kind::Corr(_)) {
                        "L-band"
                    } else if c.kind == Kind::Stdc {
                        "Inmarsat"
                    } else {
                        "Aero"
                    },
                    c.label()
                ))
                .color(WHITE)
                .size(14.0),
            );
            let (tag, colour) = tag(c);
            chip(ui, tag, colour);
            if c.kind == Kind::C {
                let listening = self.view.listening == Some(c.id);
                if ui.selectable_label(listening, "🔊 Listen").clicked() {
                    self.scan = false;
                    self.send(Command::Listen(if listening { None } else { Some(c.id) }));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button(RichText::new("× Delete").color(BAD))
                    .on_hover_text("Delete this decoder (Del). It is not started here again until you add one.")
                    .clicked()
                {
                    self.send(Command::Remove(c.id));
                }
            });
        });
        // The constellation is square, with the margin bar at its side.
        // (The touch layout draws them itself, small, beside the channels.)
        if !self.touch {
            let bar_w = 50.0;
            let side = (ui.available_width() - bar_w - 8.0).clamp(120.0, 300.0);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
                constellation(ui, rect, &self.trail);
                let (bar, _) = ui.allocate_exact_size(vec2(bar_w, side), Sense::hover());
                margin_bar(ui, bar, c);
            });
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("Margin").color(DIM));
            if has_figures(c) {
                let colour = margin_colour(c.margin_db);
                ui.label(
                    RichText::new(format!("{:+.1} dB", c.margin_db))
                        .color(colour)
                        .size(16.0)
                        .monospace(),
                );
                ui.label(RichText::new("above the decode limit").color(DIM));
            } else {
                ui.label(RichText::new("not locked").color(ORANGE));
            }
        });
        ui.label(
            RichText::new("Eb/N0 · last two minutes")
                .color(DIM)
                .size(11.0),
        );
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
        trend(ui, rect, &c.history);

        let code = match c.kind {
            Kind::C if c.wide => "Viterbi K=7 · rate 1/2",
            Kind::C => "Viterbi K=7 · rate 2/3",
            _ => "Viterbi K=7 · rate 1/2",
        };
        section(ui, "Signal");
        rows(
            ui,
            "signal",
            &[
                (
                    "Eb/N0",
                    format!("{:.1} dB  (Es/N0 {:.1} dB)", c.eb_n0_db, c.es_n0_db),
                    None,
                ),
                (
                    "Carrier",
                    format!(
                        "{:+.1} Hz  drift {:+.1} Hz since acquired",
                        c.carrier_hz,
                        c.carrier_hz - c.acquired_hz
                    ),
                    None,
                ),
                ("Clock", format!("{:+.0} ppm", c.clock_ppm), None),
                ("Coherence", format!("{:.2}", c.coherence), None),
            ],
        );
        section(ui, "FEC");
        let bad = c.crc_bad > 0;
        let corr = matches!(c.kind, Kind::Corr(_) | Kind::Stdc);
        let mut fec_rows = vec![
            ("Code", code.to_string(), None),
            (
                "FEC load",
                format!("{:.0}%", c.fec_load * 100.0),
                Some(load_colour(c.fec_load)),
            ),
            (
                "Pre-FEC BER",
                format!("{:.1e}", c.pre_fec_ber),
                Some(load_colour(c.fec_load)),
            ),
            ("Corrected", format!("{} bits", c.corrected_bits), None),
            (
                "Unique word",
                format!("{} of {} bits wrong", c.uw_wrong, c.uw_bits),
                None,
            ),
            if let (Kind::Stdc, Some(i)) = (c.kind, &c.stdc) {
                // Every packet has its own checksum.
                (
                    "Packets",
                    format!(
                        "{} good · {} bad · {} no checksum",
                        i.packets_good, i.packets_bad, i.packets_unsent
                    ),
                    Some(if i.packets_bad > 0 { WARN } else { GOOD }),
                )
            } else if matches!(c.kind, Kind::Corr(_)) {
                // No CRC is known in these frames; the zero tail and
                // the re-encoded bits are the checks.
                ("CRC", "none known".to_string(), Some(DIM))
            } else {
                (
                    "CRC",
                    format!("{} good · {} bad", c.crc_good, c.crc_bad),
                    Some(if bad { WARN } else { GOOD }),
                )
            },
            (
                "Frames",
                format!("{} · {} lock losses", c.frames, c.lock_losses),
                None,
            ),
            ("Bursts", format!("{} decoded", c.bursts), None),
        ];
        // A correction carrier has no bursts, and an unframed one no
        // unique word.
        if corr {
            fec_rows.retain(|(label, _, _)| {
                *label != "Bursts" && (*label != "Unique word" || c.uw_bits > 0)
            });
        }
        rows(ui, "fec", &fec_rows);
        if c.kind == Kind::C {
            section(ui, "Voice");
            rows(
                ui,
                "voice",
                &[
                    (
                        "Codec",
                        if c.wide {
                            "MP-LPC 9.6k".to_string()
                        } else {
                            "AMBE 4.8k".to_string()
                        },
                        None,
                    ),
                    (
                        "Frames",
                        format!("{} voiced · {} repeated", c.voice[0], c.voice[1]),
                        None,
                    ),
                    (
                        "",
                        format!("{} silent · {} tone", c.voice[2], c.voice[3]),
                        None,
                    ),
                    ("Audio", format!("peak {:.0}%", c.audio_level * 100.0), None),
                ],
            );
            if c.data {
                rows(
                    ui,
                    "voice data",
                    &[(
                        "Content",
                        "not speech: fax or data, frames saved".to_string(),
                        Some(WARN),
                    )],
                );
            }
        }
        section(ui, if c.kind == Kind::C { "Call" } else { "Channel" });
        let centre = self.view.center_hz;
        let mut list: Vec<(&str, String, Option<Color32>)> = vec![
            (
                "Aircraft",
                c.aes.map_or("–".into(), |a| self.who(a)),
                Some(GOOD),
            ),
            (
                "Type",
                c.aes
                    .map_or(String::new(), |a| self.aircraft.get(a).description),
                None,
            ),
            (
                "Operator",
                c.aes.map_or(String::new(), |a| self.aircraft.get(a).owner),
                None,
            ),
            (
                "Ground",
                c.ges.map_or("–".into(), |g| format!("GES {g:02X}")),
                None,
            ),
            (
                "Frequency",
                if centre > 0.0 {
                    format!("{:.4} MHz", (centre + c.carrier_hz) / 1e6)
                } else {
                    "set the centre frequency".into()
                },
                None,
            ),
            (
                "Running",
                format!(
                    "{} · since {}",
                    clock(self.view.seconds - c.started_s),
                    clock(c.started_s)
                ),
                None,
            ),
            (
                "Last unit",
                if c.last_unit.is_empty() {
                    "–".into()
                } else {
                    c.last_unit.clone()
                },
                None,
            ),
            ("CPU", format!("{:.1}% of a core", c.cpu * 100.0), None),
        ];
        // A correction carrier: what of its frame is in the clear, in place
        // of the aircraft and ground station.
        if matches!(c.kind, Kind::Corr(_)) {
            list.retain(|(label, _, _)| {
                !matches!(*label, "Aircraft" | "Type" | "Operator" | "Ground")
            });
            for (label, _, _) in &mut list {
                if *label == "Last unit" {
                    *label = "Last frame";
                }
            }
            let framed = c.corr_id.is_some() || c.uw_bits > 0;
            let mut clear = vec![
                (
                    "Service ID",
                    c.corr_id.map_or("–".into(), |v| format!("{v:04X}")),
                    Some(GOOD),
                ),
                (
                    "Field",
                    c.corr_field
                        .map_or("–".into(), |v| format!("{v:02X} (7 bits after the ID)")),
                    None,
                ),
                (
                    "Payload",
                    if framed {
                        "encrypted (a subscription service)".to_string()
                    } else {
                        "no frame known: code lock only".to_string()
                    },
                    Some(DIM),
                ),
            ];
            clear.append(&mut list);
            list = clear;
        }
        // An Inmarsat-C carrier: its station and frame, in place of the
        // aircraft and ground station.
        if let (Kind::Stdc, Some(i)) = (c.kind, &c.stdc) {
            list.retain(|(label, _, _)| {
                !matches!(
                    *label,
                    "Aircraft" | "Type" | "Operator" | "Ground" | "Last unit"
                )
            });
            let mut station = vec![
                (
                    "Station",
                    i.station.clone().unwrap_or_else(|| "not named yet".into()),
                    Some(GOOD),
                ),
                (
                    "Region",
                    i.region.clone().unwrap_or_else(|| "–".into()),
                    None,
                ),
                (
                    "Frame",
                    match (i.frame_number, &i.time_utc) {
                        (Some(n), Some(t)) => format!("{n} · {t} UTC"),
                        _ => "–".into(),
                    },
                    None,
                ),
                ("Missed", format!("{} frames", i.missed), None),
                (
                    "Messages",
                    format!("{} · {} EGC · {} open", i.messages, i.egc_messages, i.open),
                    None,
                ),
            ];
            station.append(&mut list);
            list = station;
        }
        // What the call's progress units have said, the newest of each.
        let call = self
            .view
            .calls
            .iter()
            .rev()
            .find(|call| call.channel == c.id);
        if let Some(call) = call
            && let Some(p) = &call.progress
        {
            list.push((
                "Call",
                format!(
                    "number {} · {}",
                    p.call_ref,
                    if p.from_ground() {
                        "from the ground"
                    } else {
                        "from the aircraft"
                    }
                ),
                None,
            ));
            list.push((
                "Priority",
                match p.priority() {
                    "" => format!("Q {:X}", p.q_no),
                    name => name.to_string(),
                },
                match p.q_no {
                    0xF => Some(BAD),
                    0xE => Some(WARN),
                    _ => None,
                },
            ));
            if let Some(a) = call.service {
                list.push(("Service", a.describe(), a.is_data().then_some(WARN)));
            }
            list.push((
                "Progress",
                match p.report_name() {
                    "" => format!("report {}", p.report),
                    name => name.to_string(),
                },
                None,
            ));
            if let Some(db) = call.eirp_db {
                list.push((
                    "Aircraft power",
                    match db {
                        0 => "no change asked".to_string(),
                        db => format!("{db:+} dB asked"),
                    },
                    None,
                ));
            }
            if let Some(cause) = call.cause {
                list.push((
                    "Cause",
                    format!(
                        "class {} value {} · location {}",
                        cause.class, cause.value, cause.location
                    ),
                    None,
                ));
            }
        }
        rows(ui, "call", &list);
    }

    fn right(&mut self, ui: &mut Ui) {
        let height = (ui.available_height() * 0.62).max(120.0);
        self.log_panel(ui, height);
        ui.separator();
        self.aircraft_panel(ui);
    }

    fn log_panel(&mut self, ui: &mut Ui, height: f32) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Log").color(WHITE).size(14.0));
            ui.selectable_value(&mut self.tab, Tab::Messages, "Messages");
            ui.selectable_value(&mut self.tab, Tab::Signalling, "Signalling");
            if self.tab == Tab::Messages {
                ui.checkbox(&mut self.hide_empty, "hide empty")
                    .on_hover_text(
                        "Leave out messages with no text in them (acknowledgements and the like)",
                    );
                let mut saving = self.acars_log.is_some();
                let dir = self
                    .acars_log
                    .as_ref()
                    .map_or_else(acarslog::AcarsLog::default_dir, |l| l.dir().to_path_buf());
                let hint = format!(
                    "Write every ACARS message with text to a file a day in {}, one message a line with the aircraft's ICAO address (search for ICAO 407FCD, a registration or any word)",
                    dir.display()
                );
                let text = match &self.acars_log {
                    Some(l) if l.written > 0 => format!("save to file ({})", l.written),
                    _ => "save to file".to_string(),
                };
                if ui.checkbox(&mut saving, text).on_hover_text(hint).changed() {
                    self.acars_log = saving.then(|| acarslog::AcarsLog::new(dir));
                }
            }
        });
        let want_messages = self.tab == Tab::Messages;
        // Signalling starts with the satellites the system table names:
        // where each one's P channels are.
        if !want_messages && !self.view.satellites.is_empty() {
            egui::Grid::new("satellites")
                .num_columns(4)
                .spacing([10.0, 1.0])
                .striped(true)
                .show(ui, |ui| {
                    for h in ["sat", "longitude", "P channels (Psmc), MHz", "heard"] {
                        ui.label(RichText::new(h).color(DIM).size(11.0));
                    }
                    ui.end_row();
                    for (s, seconds) in &self.view.satellites {
                        ui.label(RichText::new(s.id.to_string()).monospace().size(11.0));
                        ui.label(RichText::new(s.longitude_text()).color(GOOD).size(11.0));
                        let mut psmc = format!("{:.4}", s.psmc_mhz[0]);
                        if s.psmc_mhz[1] > 0.0 {
                            psmc.push_str(&format!("  {:.4}", s.psmc_mhz[1]));
                        }
                        if s.spot_beam.iter().any(|&b| b) {
                            psmc.push_str("  spot");
                        }
                        ui.label(RichText::new(psmc).monospace().size(11.0));
                        ui.label(
                            RichText::new(clock(*seconds))
                                .color(DIM)
                                .monospace()
                                .size(11.0),
                        );
                        ui.end_row();
                    }
                });
            ui.separator();
        }
        egui::ScrollArea::vertical()
            .id_salt("log")
            .max_height(height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut shown = 0;
                let hide_empty = want_messages && self.hide_empty;
                for l in self
                    .log
                    .iter()
                    .rev()
                    .filter(|l| l.message == want_messages)
                    // Empty: not a letter or a digit in it (some carry a lone "=").
                    .filter(|l| !(hide_empty && !l.text.chars().any(char::is_alphanumeric)))
                {
                    shown += 1;
                    if shown > 300 {
                        break;
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(clock(l.seconds))
                                .color(DIM)
                                .monospace()
                                .size(11.0),
                        );
                        if let Some(a) = l.aes {
                            ui.label(
                                RichText::new(format!("{a:06X}"))
                                    .color(GOOD)
                                    .monospace()
                                    .size(11.0),
                            );
                            let info = self.aircraft.get(a);
                            if !info.short().is_empty() {
                                ui.label(RichText::new(info.short()).color(TEXT).size(11.0));
                            }
                            if info.military {
                                chip(ui, "MIL", AMBER);
                            }
                        }
                        ui.label(
                            RichText::new(&l.title)
                                .color(if l.message { VFO } else { TEXT })
                                .size(12.0),
                        );
                    });
                    if !l.text.trim().is_empty() {
                        ui.label(
                            RichText::new(l.text.trim_end())
                                .monospace()
                                .size(11.0)
                                .color(if l.message { WHITE } else { DIM }),
                        );
                    }
                    ui.add_space(3.0);
                }
                if shown == 0 {
                    ui.label(RichText::new("Nothing yet.").color(DIM));
                }
            });
    }

    fn aircraft_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Aircraft seen").color(WHITE).size(14.0));
            ui.selectable_value(&mut self.filter, Filter::All, "All");
            ui.selectable_value(&mut self.filter, Filter::Us, "US");
            ui.selectable_value(&mut self.filter, Filter::Military, "Military");
        });
        // The database is fetched only when asked for.
        match self.aircraft.state() {
            aircraft::State::Missing => {
                ui.horizontal(|ui| {
                    if ui
                        .button("Get the aircraft database")
                        .on_hover_text(aircraft::DATABASE_URL)
                        .clicked()
                    {
                        self.aircraft.download();
                    }
                    ui.label(
                        RichText::new("9 MB, for registrations and types")
                            .color(DIM)
                            .size(11.0),
                    );
                });
            }
            aircraft::State::Downloading => {
                ui.label(
                    RichText::new("fetching the aircraft database…")
                        .color(WARN)
                        .size(11.0),
                );
            }
            aircraft::State::Loading => {
                ui.label(
                    RichText::new("reading the aircraft database…")
                        .color(DIM)
                        .size(11.0),
                );
            }
            aircraft::State::Failed(e) => {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("aircraft database: {e}"))
                            .color(BAD)
                            .size(11.0),
                    );
                    if ui.small_button("retry").clicked() {
                        self.aircraft.download();
                    }
                });
            }
            aircraft::State::Ready { .. } => {}
        }
        ui.horizontal(|ui| {
            let mut live = self.aircraft.live();
            if ui
                .checkbox(&mut live, "live lookup")
                .on_hover_text(format!(
                    "Ask adsbdb.com about each aircraft seen ({}HEX): registration, type and owner, which come before the database's, and \"military\" from the owner. Only the 24-bit address is sent; answers are kept, so each is asked once.",
                    aircraft::LIVE_URL
                ))
                .changed()
            {
                self.aircraft.set_live(live);
            }
            if live {
                ui.label(RichText::new(self.aircraft.live_status()).color(DIM).size(11.0));
            }
        });
        // Newest first, one line per aircraft.
        let mut seen: Vec<(u32, f64, &str, usize)> = Vec::new();
        for l in self.log.iter().rev() {
            let Some(aes) = l.aes else { continue };
            match seen.iter_mut().find(|s| s.0 == aes) {
                Some(s) => s.3 += 1,
                None => seen.push((aes, l.seconds, l.title.as_str(), 1)),
            }
        }
        let filter = self.filter;
        egui::ScrollArea::vertical()
            .id_salt("aircraft")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("aircraft-table")
                    .num_columns(6)
                    .spacing([8.0, 2.0])
                    .striped(true)
                    .show(ui, |ui| {
                        for h in ["AES", "reg", "type", "", "last", "what"] {
                            ui.label(RichText::new(h).color(DIM).size(11.0));
                        }
                        ui.end_row();
                        let mut shown = 0;
                        for (aes, seconds, what, _n) in &seen {
                            let info = self.aircraft.get(*aes);
                            let keep = match filter {
                                Filter::All => true,
                                Filter::Us => info.country == "US",
                                Filter::Military => info.military,
                            };
                            if !keep {
                                continue;
                            }
                            shown += 1;
                            if shown > 200 {
                                break;
                            }
                            ui.label(RichText::new(format!("{aes:06X}")).color(GOOD).monospace());
                            ui.label(&info.registration);
                            ui.label(RichText::new(&info.type_code).size(11.0))
                                .on_hover_text(format!("{}\n{}", info.description, info.owner));
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(info.country).color(DIM).size(11.0));
                                if info.military {
                                    chip(ui, "MIL", AMBER);
                                }
                            });
                            ui.label(RichText::new(clock(*seconds)).monospace().size(11.0));
                            ui.label(RichText::new(*what).size(11.0));
                            ui.end_row();
                        }
                    });
            });
    }

    /// An aircraft in one line: address, registration, type, state.
    fn who(&self, aes: u32) -> String {
        let info = self.aircraft.get(aes);
        let mut text = format!("{aes:06X}");
        for part in [info.short(), info.country.to_string()] {
            if !part.is_empty() {
                text.push_str("  ");
                text.push_str(&part);
            }
        }
        if info.military {
            text.push_str("  MIL");
        }
        text
    }

    fn centre(&mut self, ui: &mut Ui) {
        let total = ui.available_height();
        self.band_area(ui, (total * 0.62).max(220.0));
        ui.add_space(4.0);
        self.lower_panel(ui);
    }

    /// The band, `band_h` high, and what a click or a drag on it does.
    fn band_area(&mut self, ui: &mut Ui, band_h: f32) {
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), band_h), Sense::click_and_drag());
        self.band.tuned = if self.view.live {
            self.center_hz()
        } else {
            0.0
        };
        self.band.touch = self.touch;
        // Follow voice waits for its range: the next drag draws it.
        if self.follow_pick {
            self.band.drag = band::Drag::Add;
        }
        let action = self
            .band
            .show(ui, rect, &response, &self.view, self.selected);
        // The box is drawn: a finger goes back to moving the band.
        if matches!(action, band::Action::Add { .. }) {
            self.band.drag = band::Drag::Pan;
        }
        // A middle-button drag on the band tunes the radio.
        let by = std::mem::take(&mut self.band.tune_by);
        if by != 0.0 {
            self.set_centre((self.center_hz() + by).round());
        }
        match action {
            band::Action::Select(id) => {
                self.selected = Some(id);
                self.select_hz = None;
            }
            band::Action::Add {
                offset_hz,
                width_hz,
            } if self.follow_pick => {
                // The drag after Follow voice was pressed: where to look.
                self.follow_pick = false;
                let range = (offset_hz - width_hz / 2.0, offset_hz + width_hz / 2.0);
                self.follow_range = Some(range);
                self.band.follow_range = Some(range);
                self.send(Command::FollowRange(Some(range)));
                self.send(Command::Follow(true));
            }
            band::Action::Add {
                offset_hz,
                width_hz,
            } => self.send(Command::Add {
                offset_hz,
                width_hz,
            }),
            band::Action::None => {}
        }
    }

    /// The calls and the channel activity.
    fn lower_panel(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.lower, Lower::Calls, "Calls");
            ui.selectable_value(&mut self.lower, Lower::Activity, "Activity")
                .on_hover_text("Which frequencies were in use, and when");
            ui.selectable_value(&mut self.lower, Lower::Stdc, "Inmarsat-C")
                .on_hover_text("Messages to ships and EGC broadcasts from Inmarsat-C carriers");
            if self.lower == Lower::Stdc {
                ui.separator();
                self.stdc_panel.bar(ui);
            } else if self.lower == Lower::Activity {
                ui.separator();
                for span in activity::Span::ALL {
                    ui.selectable_value(&mut self.activity_panel.span, span, span.label());
                }
                let kept = (self.live || self.activity_always) && self.activity_path.is_some();
                ui.label(
                    RichText::new(if kept {
                        "kept between runs"
                    } else if self.live {
                        "this run only"
                    } else {
                        "this recording only, timed as if it began when opened"
                    })
                    .color(DIM)
                    .size(11.0),
                );
            } else {
                ui.label(
                    RichText::new(if self.follow_pick {
                        "Follow voice: drag across the band where it should look for new carriers. Nothing is started until you do."
                    } else {
                        "click a carrier to select it · drag across one to add a decoder (it finds the mode itself)"
                    })
                        .color(DIM)
                        .size(11.0),
                );
            }
        });
        if self.lower == Lower::Stdc {
            self.stdc_panel.show(ui);
            return;
        }
        if self.lower == Lower::Activity {
            let now = self.activity_now();
            self.activity_panel.show(ui, &self.activity, now);
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("calls")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("calls-table")
                    .num_columns(7)
                    .spacing([14.0, 3.0])
                    .striped(true)
                    .show(ui, |ui| {
                        for h in [
                            "start", "kHz", "aircraft", "ground", "length", "progress", "",
                        ] {
                            ui.label(RichText::new(h).color(DIM).size(11.0));
                        }
                        ui.end_row();
                        for call in self.view.calls.iter().rev().take(100) {
                            let live = call.end_s.is_none();
                            ui.label(RichText::new(clock(call.start_s)).monospace());
                            ui.label(
                                RichText::new(format!("{:+.2}", call.carrier_hz / 1e3)).monospace(),
                            );
                            ui.label(
                                RichText::new(call.aes.map_or("–".into(), |a| self.who(a)))
                                    .color(GOOD)
                                    .monospace(),
                            );
                            ui.label(call.ges.map_or("–".into(), |g| format!("{g:02X}")));
                            ui.label(clock(
                                call.end_s.unwrap_or(self.view.seconds) - call.start_s,
                            ));
                            // The call's last progress report: who rang whom,
                            // how urgent, and how far it has got.
                            match &call.progress {
                                Some(p) => {
                                    let colour = match p.q_no {
                                        0xF => BAD,
                                        0xE => WARN,
                                        _ => TEXT,
                                    };
                                    let text = format!(
                                        "{} · {} · {}",
                                        if p.from_ground() {
                                            "from ground"
                                        } else {
                                            "from aircraft"
                                        },
                                        match p.priority() {
                                            "" => "Q ?",
                                            name => name,
                                        },
                                        match p.report_name() {
                                            "" => "?",
                                            name => name,
                                        },
                                    );
                                    ui.label(RichText::new(text).color(colour))
                                        .on_hover_text(p.describe());
                                }
                                None => {
                                    ui.label(RichText::new("–").color(DIM));
                                }
                            }
                            if live {
                                let on = self.view.listening == Some(call.channel);
                                if ui
                                    .selectable_label(
                                        on,
                                        if on { "🔊 listening" } else { "Listen" },
                                    )
                                    .clicked()
                                {
                                    self.scan = false;
                                    self.send(Command::Listen(if on {
                                        None
                                    } else {
                                        Some(call.channel)
                                    }));
                                }
                            } else {
                                ui.label(RichText::new("ended").color(DIM));
                            }
                            ui.end_row();
                        }
                    });
                if self.view.calls.is_empty() {
                    ui.label(RichText::new("No voice call yet.").color(DIM));
                }
            });
    }
}

/// Seconds as m:ss.
fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// A channel whose quality figures mean something: a locked one, or a burst
/// channel that has decoded a burst.
fn has_figures(c: &ChannelStatus) -> bool {
    c.locked || (matches!(c.kind, Kind::Rt(_)) && c.bursts > 0)
}

fn tag(c: &ChannelStatus) -> (&'static str, Color32) {
    match (c.kind, c.locked) {
        (Kind::NotAero, _) => ("no", DIM),
        _ if c.closed => ("end", DIM),
        (Kind::Ended, _) => ("end", DIM),
        (Kind::Rt(_), _) => ("R/T", PINK),
        (Kind::Searching, _) => ("?", ORANGE),
        (_, false) => ("srch", ORANGE),
        (Kind::C, true) => ("C", GOOD),
        (Kind::P(_), true) => ("P", VFO),
        (Kind::Corr(_), true) => ("corr", TRACE),
        (Kind::Stdc, true) => ("STD-C", GOOD),
    }
}

fn chip(ui: &mut Ui, text: &str, colour: Color32) {
    Frame::new()
        .fill(colour.gamma_multiply(0.18))
        .corner_radius(2)
        .inner_margin(Margin::symmetric(5, 0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(colour).size(11.0));
        });
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(4.0);
    ui.separator();
    ui.label(RichText::new(title).color(WHITE));
}

fn rows(ui: &mut Ui, id: &str, rows: &[(&str, String, Option<Color32>)]) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([10.0, 2.0])
        .min_col_width(78.0)
        .show(ui, |ui| {
            for (label, value, colour) in rows {
                ui.label(RichText::new(*label).color(DIM));
                ui.label(RichText::new(value).color(colour.unwrap_or(TEXT)));
                ui.end_row();
            }
        });
}

fn load_colour(load: f32) -> Color32 {
    if load > 0.85 {
        BAD
    } else if load > 0.6 {
        WARN
    } else {
        GOOD
    }
}

fn margin_colour(db: f32) -> Color32 {
    if db < 0.0 {
        BAD
    } else if db < 2.0 {
        WARN
    } else {
        GOOD
    }
}

fn load_bar(ui: &mut Ui, load: f32, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 8.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 2, WELL_BAR);
    let mut fill = rect;
    fill.set_width(width * load.clamp(0.02, 1.0));
    p.rect_filled(fill, 2, load_colour(load));
}

/// The constellation: square, small dots, redrawn every frame.
fn constellation(ui: &Ui, rect: egui::Rect, trail: &VecDeque<Complex32>) {
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 0, WELL);
    let c = rect.center();
    let grid = Stroke::new(1.0, GRID);
    p.line_segment([pos2(rect.left(), c.y), pos2(rect.right(), c.y)], grid);
    p.line_segment([pos2(c.x, rect.top()), pos2(c.x, rect.bottom())], grid);
    // The decoder scales the samples to unit power: +-1.8 fits the noise.
    let scale = rect.width() / 2.0 / 1.8;
    let n = trail.len().max(1) as f32;
    for (i, v) in trail.iter().enumerate() {
        // Older points fade.
        let age = 1.0 - i as f32 / n;
        let colour = DOT.gamma_multiply(1.0 - 0.75 * age);
        let at = pos2(c.x + v.re * scale, c.y - v.im * scale);
        p.rect_filled(egui::Rect::from_center_size(at, vec2(1.5, 1.5)), 0, colour);
    }
}

/// Margin over the decode limit as a vertical bar: red below the limit,
/// amber for the first 2 dB, green above; a white line where the signal is.
fn margin_bar(ui: &Ui, rect: egui::Rect, c: &ChannelStatus) {
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 0, WELL);
    // -4 dB at the bottom to +12 dB at the top.
    let (lo, hi) = (-4.0f32, 12.0f32);
    let y = |db: f32| rect.bottom() - (db.clamp(lo, hi) - lo) / (hi - lo) * rect.height();
    let strip = |from: f32, to: f32, colour: Color32| {
        p.rect_filled(
            egui::Rect::from_min_max(pos2(rect.left(), y(to)), pos2(rect.left() + 8.0, y(from))),
            0,
            colour,
        );
    };
    strip(lo, 0.0, BAD);
    strip(0.0, 2.0, WARN);
    strip(2.0, hi, GREEN_STRIP);
    let font = FontId::proportional(10.0);
    p.line_segment(
        [pos2(rect.left(), y(0.0)), pos2(rect.right(), y(0.0))],
        Stroke::new(1.0, BAD),
    );
    p.text(
        pos2(rect.right() - 2.0, y(0.0) + 1.0),
        Align2::RIGHT_TOP,
        "limit",
        font.clone(),
        DIM,
    );
    for db in [4.0, 8.0, 12.0] {
        p.text(
            pos2(rect.right() - 2.0, y(db)),
            Align2::RIGHT_CENTER,
            format!("+{db:.0}"),
            font.clone(),
            FAINT,
        );
    }
    if has_figures(c) {
        let at = y(c.margin_db);
        p.line_segment(
            [pos2(rect.left(), at), pos2(rect.right(), at)],
            Stroke::new(2.0, WHITE),
        );
        p.text(
            pos2(rect.left() + 11.0, at - 2.0),
            Align2::LEFT_BOTTOM,
            format!("{:+.1}", c.margin_db),
            font,
            WHITE,
        );
    }
}

fn trend(ui: &Ui, rect: egui::Rect, history: &VecDeque<f32>) {
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 0, WELL);
    if history.len() < 2 {
        return;
    }
    let (lo, hi) = (0.0f32, 16.0f32);
    let points: Vec<egui::Pos2> = history
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let x = rect.left() + rect.width() * i as f32 / 119.0;
            pos2(
                x,
                rect.bottom() - (v.clamp(lo, hi) - lo) / (hi - lo) * rect.height(),
            )
        })
        .collect();
    p.add(egui::Shape::line(points, Stroke::new(1.2, GOOD)));
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.pull();
        self.keep_prefs();
        self.screenshot(ctx);
        // Every frame: the waterfall and the constellation move at the
        // display's rate (60 frames a second on most screens).
        ctx.request_repaint();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let dropped: Vec<PathBuf> = ui.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if let Some(path) = dropped.first() {
            self.open(path);
        }
        about::window(ui.ctx(), &mut self.about_open);
        if self.touch {
            self.ui_touch(ui);
            return;
        }
        let plain = |fill: Color32| {
            Frame::new()
                .fill(fill)
                .inner_margin(Margin::symmetric(8, 6))
        };
        egui::Panel::top("top").frame(plain(PANEL)).show(ui, |ui| {
            self.top_bar(ui);
            // The server's own copy of its controls replaces ours, but not
            // under a slider that is being dragged.
            if self.view.menu_seq != self.menu_seq && !ui.input(|i| i.pointer.any_down()) {
                self.menu.clone_from(&self.view.menu);
                self.menu_seq = self.view.menu_seq;
            }
            if !self.menu.is_empty() {
                self.server_bar(ui);
            }
            if self.radio_control.is_some() || self.radio_arg {
                self.gain_bar(ui);
            }
        });
        self.feeds_window(ui);
        egui::Panel::bottom("status")
            .frame(plain(PANEL))
            .show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("left")
            .frame(plain(PANEL))
            .resizable(true)
            .default_size(360.0)
            .min_size(300.0)
            .show(ui, |ui| self.left(ui));
        egui::Panel::right("right")
            .frame(plain(PANEL))
            .resizable(true)
            .default_size(350.0)
            .min_size(260.0)
            .show(ui, |ui| self.right(ui));
        egui::CentralPanel::default()
            .frame(plain(BG))
            .show(ui, |ui| self.centre(ui));
    }
}

/// Start the program: `args` as on the command line (see the top of this file).
pub fn run(args: Vec<String>, mut platform: Platform) -> eframe::Result {
    if args.first().map(String::as_str) == Some("--version") {
        println!("decaero-gui {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let Some(dir) = platform.data_dir.take() {
        let _ = DATA_DIR.set(dir);
    }
    let mut args = args.into_iter();
    let mut touch = platform.touch;
    let mut size = None;
    let mut noisy_oscillator = false;
    let mut no_follow = false;
    let mut panel = None;
    let mut keys = false;
    let mut about_open = false;
    let mut file = None;
    let mut center_text = String::new();
    let mut fast = false;
    let mut shot_path = None;
    let mut after = 8.0;
    let mut step = None;
    let mut record_iq = None;
    let mut follow_range = None;
    let mut select_hz = None;
    let mut view_arg: Option<(f64, f64)> = None;
    let mut out_dir = None;
    let mut aircraft_db = None;
    let mut net_url = None;
    let mut password_arg: Option<String> = None;
    let mut radio_key: Option<String> = None;
    let mut rate_given = false;
    let mut bias_arg = false;
    let mut feeds = FeedOptions::default();
    let mut prefs_arg: Option<PathBuf> = None;
    let mut no_prefs = false;
    let mut activity_arg: Option<PathBuf> = None;
    let mut adds: Vec<(f64, f64)> = Vec::new();
    let mut net_rate = 625_000.0f64;
    let mut net_format = net::Format::I16;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--center" => center_text = args.next().unwrap_or_default(),
            "--fast" => fast = true,
            "--touch" => touch = true,
            "--noisy-osc" => noisy_oscillator = true,
            // Start no decoder until one is placed by hand.
            "--no-follow" => no_follow = true,
            // For an unattended look at the touch layout: a side panel
            // open, or the keys up.
            "--panel" => panel = args.next().as_deref().and_then(touch::Panel::parse),
            "--keys" => keys = true,
            "--about" => about_open = true,
            // The window's size in points, for trying a phone's layout.
            "--size" => {
                size = args.next().and_then(|v| {
                    let (w, h) = v.split_once('x')?;
                    Some([w.parse::<f32>().ok()?, h.parse::<f32>().ok()?])
                })
            }
            "--screenshot" => shot_path = args.next().map(PathBuf::from),
            "--after" => after = args.next().and_then(|v| v.parse().ok()).unwrap_or(8.0),
            "--step" => {
                step = args.next().and_then(|v| {
                    let (at, by) = v.split_once(':')?;
                    Some((at.parse().ok()?, by.parse().ok()?))
                })
            }
            "--follow-range" => {
                follow_range = args.next().and_then(|v| {
                    let (lo, hi) = v.split_once(':')?;
                    Some((lo.parse().ok()?, hi.parse().ok()?))
                })
            }
            "--record-iq" => record_iq = args.next().map(PathBuf::from),
            "--select" => select_hz = args.next().and_then(|v| v.parse().ok()),
            "--view" => {
                view_arg = args.next().and_then(|v| {
                    let (lo, hi) = v.split_once(':')?;
                    Some((lo.parse().ok()?, hi.parse().ok()?))
                })
            }
            "--out-dir" => out_dir = args.next().map(PathBuf::from),
            "--aircraft-db" => aircraft_db = args.next().map(PathBuf::from),
            "--json-udp" => feeds.json_udp = args.next().unwrap_or_default(),
            "--sbs" => feeds.sbs = args.next().unwrap_or_default(),
            "--station" => feeds.station = args.next().unwrap_or_default(),
            "--prefs" => prefs_arg = args.next().map(PathBuf::from),
            "--no-prefs" => no_prefs = true,
            "--activity" => activity_arg = args.next().map(PathBuf::from),
            "--net" => net_url = args.next(),
            "--password" => password_arg = args.next(),
            "--rate" => {
                net_rate = args.next().and_then(|v| v.parse().ok()).unwrap_or(net_rate);
                rate_given = true;
            }
            "--radio" => radio_key = args.next(),
            "--bias-tee" => bias_arg = true,
            // A decoder placed by hand, as a drag on the band: HZ:WIDTH.
            "--add" => {
                if let Some((hz, width)) = args.next().as_deref().and_then(|a| a.split_once(':'))
                    && let (Ok(offset_hz), Ok(width_hz)) = (hz.parse::<f64>(), width.parse::<f64>())
                {
                    adds.push((offset_hz, width_hz));
                }
            }
            "--iq" => {
                net_format = args
                    .next()
                    .and_then(|v| net::Format::parse(&v))
                    .unwrap_or(net_format)
            }
            _ => file = Some(PathBuf::from(a)),
        }
    }
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(size.unwrap_or([1500.0, 900.0]))
        .with_title("DecAero")
        .with_drag_and_drop(true);
    let options = eframe::NativeOptions {
        viewport: if size.is_some() {
            viewport
        } else {
            viewport.with_min_inner_size([1000.0, 600.0])
        },
        #[cfg(target_os = "android")]
        android_app: platform.android_app.take(),
        ..Default::default()
    };
    let picker = platform.picker.take();
    eframe::run_native(
        "DecAero",
        options,
        Box::new(move |cc| {
            theme::apply(&cc.egui_ctx);
            if touch {
                touch::style(&cc.egui_ctx);
            }
            // No sound on an unattended screenshot run.
            let audio = if shot_path.is_some() {
                None
            } else {
                audio::Output::start().ok()
            };
            let mut app = App {
                engine: None,
                view: View::default(),
                band: band::Band::new(),
                shown_sent: None,
                rows_seen: 0,
                log: VecDeque::new(),
                log_seen: 0,
                selected: None,
                feeds_edit: feeds.clone(),
                feeds,
                feeds_open: false,
                about_open,
                select_hz,
                tab: Tab::Messages,
                center_text,
                follow: !no_follow,
                scan: true,
                fast,
                paused: false,
                volume: 0.7,
                audio,
                // An unattended run records only where it was told to.
                recorder: match (&out_dir, shot_path.is_some()) {
                    (Some(dir), _) => Some(recorder::Recorder::new(dir.clone())),
                    (None, false) => {
                        Some(recorder::Recorder::new(recorder::Recorder::default_dir()))
                    }
                    (None, true) => None,
                },
                trail: VecDeque::new(),
                trail_of: None,
                last_scatter: Vec::new(),
                shot: shot_path.map(|path| Shot {
                    path,
                    after,
                    requested: None,
                    step,
                    record_iq,
                    frames: (0, 0.0, 0.0, 0),
                }),
                started: Instant::now(),
                error: None,
                aircraft: aircraft::Lookup::new(
                    aircraft_db.unwrap_or_else(aircraft::Lookup::default_path),
                ),
                filter: Filter::All,
                hide_empty: false,
                acars_log: None,
                net_url: net_url
                    .clone()
                    .unwrap_or_else(|| "sdrpp://127.0.0.1:5259".to_string()),
                net_rate_text: format!("{}", net_rate / 1e3),
                net_format,
                net_eight_bit: false,
                net_password: password_arg
                    .clone()
                    .or_else(|| std::env::var("DECSAT_PASSWORD").ok())
                    .unwrap_or_default(),
                decsat_radio: String::new(),
                decsat_radios: Vec::new(),
                decsat_bias: false,
                decsat_listing: None,
                connecting: None,
                radios: decaero_radio::list(),
                radio_pick: 0,
                radio_rate: 2e6,
                radio_gains: Vec::new(),
                radio_bias: bias_arg,
                radio_control: None,
                menu: Vec::new(),
                net_on: false,
                follow_pick: false,
                follow_range: None,
                follow_range_arg: follow_range,
                menu_seq: 0,
                radio_arg: radio_key.is_some(),
                live: false,
                prefs: prefs::Prefs::default(),
                prefs_path: None,
                prefs_checked: Instant::now(),
                lower: Lower::Calls,
                activity: activity::Activity::new(),
                activity_panel: activity::Panel::new(),
                stdc_panel: stdc::StdcPanel::default(),
                activity_path: None,
                activity_always: activity_arg.is_some(),
                file_began: 0.0,
                touch,
                panel,
                keypad: None,
                picker,
                noisy_oscillator,
                frames: touch::Frames::default(),
            };
            // Settings of the last run. An unattended screenshot run keeps
            // to its command line: it neither reads nor writes them, unless
            // it is given a file of its own with `--prefs`.
            let given = Given {
                center: !app.center_text.is_empty(),
                net: net_url.is_some() || rate_given,
                feeds: app.feeds != FeedOptions::default(),
                radio: radio_key.is_some() || bias_arg,
            };
            if !no_prefs && (app.shot.is_none() || prefs_arg.is_some()) {
                let path = prefs_arg.clone().unwrap_or_else(prefs::Prefs::default_path);
                app.prefs = prefs::Prefs::load(&path);
                app.prefs_path = Some(path);
            }
            // The activity history lives beside the settings. Given a file
            // of its own it is kept for recordings too.
            app.activity_path = activity_arg.clone().or_else(|| {
                app.prefs_path
                    .as_ref()
                    .map(|p| p.with_file_name("activity.txt"))
            });
            // The HydraSDR (the Airspy driver) is the usual radio here.
            let usual = app
                .radios
                .iter()
                .position(|r| r.key == "airspy")
                .unwrap_or(0);
            app.band.want_view = view_arg;
            if keys {
                app.ask(touch::Target::Centre);
            }
            app.pick_radio(usual);
            app.recall(&given);
            // The command line outranks what was kept.
            if no_follow {
                app.follow = false;
            }
            if let Some(f) = &file {
                app.open(f);
            } else if net_url.is_some() {
                app.connect();
            } else if let Some(key) = &radio_key {
                match app.radios.iter().position(|r| r.key == *key) {
                    Some(i) => {
                        app.pick_radio(i);
                        if rate_given {
                            app.radio_rate = net_rate;
                        }
                        app.start_radio();
                    }
                    None => app.error = Some(format!("no radio called {key}")),
                }
            }
            for (offset_hz, width_hz) in &adds {
                app.send(Command::Add {
                    offset_hz: *offset_hz,
                    width_hz: *width_hz,
                });
            }
            Ok(Box::new(app))
        }),
    )
}
