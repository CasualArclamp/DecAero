// made by CasualArclamp
//! Inmarsat-C (STD-C) on a channel worker: the NCS common channel or an LES
//! TDM, 1200 Bd BPSK in 8.64 s frames.
//!
//! The frames, packets, messages and content come from DecSAT's
//! `decsat-stdc` crate (GPL-3, same author and devttys0; its unique word
//! and scrambling table are SatDump's). That crate has no DSP: the soft
//! symbols come from the worker's own BPSK demodulator (`corr.rs`), which
//! already runs on every plain 1200 Bd carrier.
//!
//! A carrier is taken for Inmarsat-C when the unique word shows row by row
//! in its first seconds (`decsat_stdc::find_rows`, as DecSAT's Identify
//! does). Then the deframer runs, the packets go to the Signalling log and
//! the messages to the Inmarsat-C tab.
//!
//! The decoder is behind the `stdc` cargo feature (on by default). Without
//! it the types here stay, and no carrier is ever named Inmarsat-C: DecSAT
//! builds DecAero that way, so it does not get a second copy of its own
//! crate.

use crate::channel::ChannelId;

/// A message that closed: Message Data to a ship, or an EGC broadcast.
#[derive(Debug, Clone)]
pub struct StdcMessage {
    /// Set by the engine: later messages have larger numbers.
    pub seq: u64,
    /// Seconds of input when it closed.
    pub seconds: f64,
    pub channel: ChannelId,
    /// The carrier's station ("LES TDM 112 …"), when a Bulletin Board has
    /// named it.
    pub station: Option<String>,
    /// The satellite's time of day at the message's last frame.
    pub time_utc: Option<String>,
    /// One line in words.
    pub line: String,
    /// What the bytes are ("IA5 text", "likely encrypted", …).
    pub content: String,
    /// The text, when the bytes are text.
    pub text: Option<String>,
    pub bytes: Vec<u8>,
    /// Every packet came.
    pub whole: bool,
    /// An EGC broadcast (SafetyNET, FleetNET), not a message to one ship.
    pub egc: bool,
}

impl StdcMessage {
    /// What the tab shows for the message: its text, or its bytes in hex.
    pub fn body(&self) -> String {
        match &self.text {
            Some(t) => t.clone(),
            None => self
                .bytes
                .chunks(24)
                .map(|row| {
                    row.iter()
                        .map(|b| format!("{b:02X}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// What a channel's card shows about an Inmarsat-C carrier.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StdcInfo {
    /// "LES TDM 112 Stratos Global (Burum), Netherlands" or "NCS 144".
    pub station: Option<String>,
    /// The ocean region.
    pub region: Option<String>,
    /// The last frame's number (frames since 00:00 UTC) and time of day.
    pub frame_number: Option<u16>,
    pub time_utc: Option<String>,
    /// Frames missed while following.
    pub missed: u64,
    /// Packets with a good checksum, with none sent, and with a bad one.
    pub packets_good: u64,
    pub packets_unsent: u64,
    pub packets_bad: u64,
    /// Messages closed, the EGC broadcasts among them, and those open.
    pub messages: u64,
    pub egc_messages: u64,
    pub open: usize,
}

/// What a push of symbols gave, for the worker's figures.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Pushed {
    /// Whole or part frames decoded.
    pub frames: u64,
    /// Coded symbols the code found wrong, and the symbols received.
    pub errors: u32,
    pub symbols: u32,
}

#[cfg(feature = "stdc")]
pub(crate) use on::Tracker;

#[cfg(not(feature = "stdc"))]
pub(crate) use off::Tracker;

/// Symbols gathered before the first look for the unique word, and the
/// most gathered: 4 s and 6 s (DecSAT's Identify looks at 6 s).
#[cfg(feature = "stdc")]
const FIRST_LOOK: usize = 4800;
#[cfg(feature = "stdc")]
const LAST_LOOK: usize = 7200;

#[cfg(feature = "stdc")]
mod on {
    use super::{FIRST_LOOK, LAST_LOOK, Pushed, StdcInfo, StdcMessage};
    use crate::channel::{ChannelId, Event, Kind};
    use decsat_stdc::frame::{FRAME_SYMBOLS, FRAMES_PER_DAY, Frame, TRACK_SLACK};
    use decsat_stdc::message::{Announced, Announcements, Assembler, Message, Origin};
    use decsat_stdc::packet::{self, Check, Fields, Packets};
    use decsat_stdc::{Deframer, find_rows};
    use std::sync::mpsc::Sender;
    use std::sync::{LazyLock, Mutex, MutexGuard};

    /// The Announcements heard on every channel: the NCS announces a
    /// message, an LES's TDM (another channel) carries it.
    ///
    /// Rust note: a `static` with `LazyLock` is made the first time it is
    /// used; the `Mutex` lets every worker thread share it.
    static ANNOUNCEMENTS: LazyLock<Mutex<Announcements>> =
        LazyLock::new(|| Mutex::new(Announcements::new()));

    fn announcements() -> MutexGuard<'static, Announcements> {
        ANNOUNCEMENTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn utc(number: u16) -> String {
        let t = Frame::time_of_day(number);
        format!(
            "{:02}:{:02}:{:02}",
            (t / 3600.0) as u32,
            ((t % 3600.0) / 60.0) as u32,
            (t % 60.0) as u32
        )
    }

    /// Looks for the unique word on a 1200 Bd carrier, then decodes it.
    pub(crate) struct Tracker {
        /// Soft symbols kept until the unique word is found or given up.
        gather: Vec<f32>,
        looked: bool,
        gave_up: bool,
        deframer: Option<Deframer>,
        packets: Packets,
        assembler: Assembler,
        /// Symbols pushed since the unique word was found.
        symbols: u64,
        /// The last frame's number and where it started.
        last_number: Option<(u16, u64)>,
        /// The last Bulletin Board and Signalling Channels, to log changes
        /// only (every frame repeats them).
        last_bb: Option<Vec<u8>>,
        last_sc: Vec<Vec<u8>>,
        frames: Vec<Frame>,
        info: StdcInfo,
    }

    impl Tracker {
        pub(crate) fn new() -> Self {
            Tracker {
                gather: Vec::new(),
                looked: false,
                gave_up: false,
                deframer: None,
                packets: Packets::new(),
                assembler: Assembler::new(),
                symbols: 0,
                last_number: None,
                last_bb: None,
                last_sc: Vec::new(),
                frames: Vec::new(),
                info: StdcInfo::default(),
            }
        }

        /// The unique word was found: the carrier is Inmarsat-C.
        pub(crate) fn found(&self) -> bool {
            self.deframer.is_some()
        }

        /// Still gathering symbols for the look.
        pub(crate) fn looking(&self) -> bool {
            !self.found() && !self.gave_up
        }

        pub(crate) fn locked(&self) -> bool {
            self.deframer.as_ref().is_some_and(Deframer::locked)
        }

        pub(crate) fn info(&self) -> &StdcInfo {
            &self.info
        }

        /// Time since the unique word was found, in frames (8.64 s).
        fn frames_now(&self) -> f64 {
            self.symbols as f64 / FRAME_SYMBOLS as f64
        }

        /// Take the demodulator's soft symbols (either polarity).
        pub(crate) fn push(
            &mut self,
            soft: &[f32],
            seconds: f64,
            id: ChannelId,
            events: &Sender<Event>,
        ) -> Pushed {
            if self.gave_up {
                return Pushed::default();
            }
            if self.deframer.is_none() {
                self.gather.extend_from_slice(soft);
                let n = self.gather.len();
                let due = if self.looked { LAST_LOOK } else { FIRST_LOOK };
                if n < due {
                    return Pushed::default();
                }
                self.looked = true;
                if find_rows(&self.gather).is_none() {
                    if n >= LAST_LOOK {
                        self.gave_up = true;
                        self.gather = Vec::new();
                    }
                    return Pushed::default();
                }
                // Found: what was gathered may hold most of a frame.
                self.deframer = Some(Deframer::new());
                let gathered = std::mem::take(&mut self.gather);
                return self.decode(&gathered, seconds, id, events);
            }
            self.decode(soft, seconds, id, events)
        }

        fn decode(
            &mut self,
            soft: &[f32],
            seconds: f64,
            id: ChannelId,
            events: &Sender<Event>,
        ) -> Pushed {
            let Some(d) = self.deframer.as_mut() else {
                return Pushed::default();
            };
            self.symbols += soft.len() as u64;
            self.frames.clear();
            d.push(soft, &mut self.frames);
            self.info.missed = d.missed;
            let frames = std::mem::take(&mut self.frames);
            let mut out = Pushed::default();
            for f in &frames {
                out.frames += 1;
                out.errors += f.coded_errors;
                out.symbols += f.known_symbols;
                self.on_frame(f, seconds, id, events);
            }
            self.frames = frames;
            // Messages time out even when no frame comes.
            let mut done = Vec::new();
            let now = self.frames_now();
            self.assembler.tick(now, &announcements(), &mut done);
            self.on_messages(done, seconds, id, events);
            out
        }

        fn on_frame(&mut self, f: &Frame, seconds: f64, id: ChannelId, events: &Sender<Event>) {
            // The number from the frame's Bulletin Board, or one on from
            // the last frame's when this one follows it and has none.
            let follows = |(n, at): (u16, u64)| {
                (f.start.abs_diff(at + FRAME_SYMBOLS as u64) <= 2 * TRACK_SLACK as u64)
                    .then(|| ((u32::from(n) + 1) % FRAMES_PER_DAY) as u16)
            };
            let number = f.number().or_else(|| self.last_number.and_then(follows));
            self.last_number = number.map(|n| (n, f.start));
            self.info.frame_number = number;
            self.info.time_utc = number.map(utc);

            let mut sc = Vec::new();
            for p in &self.packets.frame(&f.bytes) {
                let fields = p.fields();
                let mut quiet = false;
                // Its checksum good, not just not bad: a damaged Bulletin
                // Board whose checksum bytes are 0 would name the station
                // wrongly (seen by DecSAT in a fade).
                if let Fields::BulletinBoard {
                    channel_type,
                    station,
                    ..
                } = &fields
                    && p.check == Check::Good
                {
                    // "NCS 144", not "NCS 144 NCS".
                    let label = if station.name() == Some("NCS") {
                        station.number().to_string()
                    } else {
                        station.label()
                    };
                    self.info.station = Some(format!(
                        "{} {label}",
                        packet::channel_type_name(*channel_type)
                    ));
                    self.info.region = Some(packet::region_name(station.sat).to_string());
                    // The frame number, and byte 5, change every frame.
                    let mut key = p.bytes.clone();
                    let n = key.len();
                    key[2..6].fill(0);
                    key[n - 2..].fill(0);
                    quiet = self.last_bb.as_ref() == Some(&key);
                    self.last_bb = Some(key);
                }
                // A Signalling Channel's slots change every frame: it is
                // logged when its services or uplink change.
                if p.kind == 0x06 && p.check != Check::Bad && p.bytes.len() >= 4 {
                    let key = p.bytes[..4].to_vec();
                    quiet = self.last_sc.contains(&key);
                    sc.push(key);
                }
                if !quiet {
                    let _ = events.send(Event::Log {
                        channel: id,
                        kind: Kind::Stdc,
                        seconds,
                        aes: None,
                        ges: None,
                        title: format!(
                            "STD-C {}",
                            number.map_or("frame ?".into(), |n| format!("frame {n}"))
                        ),
                        text: p.describe(),
                    });
                }
                if let Some(a) = Announced::from_fields(&fields, number)
                    && p.check != Check::Bad
                {
                    announcements().add(a);
                }
                let mut done = Vec::new();
                let now = self.frames_now();
                self.assembler
                    .packet(p, number, now, &announcements(), &mut done);
                self.on_messages(done, seconds, id, events);
            }
            self.last_sc = sc;
            self.info.packets_good = self.packets.good;
            self.info.packets_unsent = self.packets.unsent;
            self.info.packets_bad = self.packets.bad;
        }

        fn on_messages(
            &mut self,
            done: Vec<Message>,
            seconds: f64,
            id: ChannelId,
            events: &Sender<Event>,
        ) {
            for m in done {
                let egc = matches!(m.origin, Origin::Egc { .. });
                self.info.messages += 1;
                self.info.egc_messages += u64::from(egc);
                let _ = events.send(Event::Stdc(StdcMessage {
                    seq: 0,
                    seconds,
                    channel: id,
                    station: self.info.station.clone(),
                    time_utc: m.last_frame.map(utc),
                    line: m.describe(),
                    content: m.content.as_ref().map_or_else(String::new, |c| c.label()),
                    text: m.text(),
                    whole: m.complete(),
                    egc,
                    bytes: m.bytes,
                }));
            }
            let (direct, egc) = self.assembler.open();
            self.info.open = direct + egc;
        }

        /// The carrier has gone: decode the frame the stream ended inside,
        /// and close the messages still open.
        pub(crate) fn finish(&mut self, seconds: f64, id: ChannelId, events: &Sender<Event>) {
            let Some(d) = self.deframer.as_mut() else {
                return;
            };
            let mut frames = Vec::new();
            d.finish(&mut frames);
            for f in &frames {
                self.on_frame(f, seconds, id, events);
            }
            let mut done = Vec::new();
            self.assembler.finish(&announcements(), &mut done);
            self.on_messages(done, seconds, id, events);
        }
    }
}

#[cfg(all(test, feature = "stdc"))]
mod tests {
    use super::Tracker;
    use crate::channel::{Event, Kind};
    use decsat_stdc::frame::{FRAME_BYTES, encode};

    /// Frames of LES 112's Bulletin Board (from DecSAT's tests, its
    /// checksum good), the frame number counted on, as soft symbols.
    fn frames(n: u16) -> Vec<f32> {
        let mut soft = Vec::new();
        for k in 0..n {
            let mut bb = [
                0x7Du8, 0x00, 0x1A, 0x49, 0x18, 0xE0, 0x40, 0x4C, 0xF0, 0xFF, 0x79, 0x08, 0, 0,
            ];
            bb[2..4].copy_from_slice(&(6729 + k).to_be_bytes());
            let c = decsat_stdc::packet::checksum(&bb).to_be_bytes();
            bb[12..].copy_from_slice(&c);
            let mut bytes = [0u8; FRAME_BYTES];
            bytes[..14].copy_from_slice(&bb);
            soft.extend(encode(&bytes));
        }
        soft
    }

    #[test]
    fn a_tdm_is_found_and_its_station_named() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut t = Tracker::new();
        let mut got = 0;
        // Inverted, as a demodulator may give it, and a block at a time.
        let soft: Vec<f32> = frames(4).iter().map(|v| -v).collect();
        for (i, block) in soft.chunks(120).enumerate() {
            got += t.push(block, i as f64 * 0.1, 7, &tx).frames;
        }
        assert!(t.found() && !t.looking());
        assert!(got >= 3, "{got} frames");
        let info = t.info();
        assert!(
            info.station.as_deref().is_some_and(|s| s.contains("112")),
            "{info:?}"
        );
        assert_eq!(info.packets_bad, 0);
        // The Bulletin Board is logged once, not every frame.
        let logged = rx
            .try_iter()
            .filter(|e| {
                matches!(
                    e,
                    Event::Log {
                        kind: Kind::Stdc,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(logged, 1);
    }

    #[test]
    fn noise_is_given_up_after_the_look() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut t = Tracker::new();
        // A fixed pattern that is not the unique word.
        let mut x = 1u32;
        let soft: Vec<f32> = (0..9000)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if x >> 31 == 0 { 1.0 } else { -1.0 }
            })
            .collect();
        for block in soft.chunks(120) {
            t.push(block, 0.0, 1, &tx);
        }
        assert!(!t.found() && !t.looking());
    }
}

#[cfg(not(feature = "stdc"))]
mod off {
    use super::{Pushed, StdcInfo};
    use crate::channel::{ChannelId, Event};
    use std::sync::mpsc::Sender;

    /// The decoder left out of the build: no carrier is Inmarsat-C.
    pub(crate) struct Tracker {
        info: StdcInfo,
    }

    impl Tracker {
        pub(crate) fn new() -> Self {
            Tracker {
                info: StdcInfo::default(),
            }
        }
        pub(crate) fn found(&self) -> bool {
            false
        }
        pub(crate) fn looking(&self) -> bool {
            false
        }
        pub(crate) fn locked(&self) -> bool {
            false
        }
        pub(crate) fn info(&self) -> &StdcInfo {
            &self.info
        }
        pub(crate) fn push(
            &mut self,
            _soft: &[f32],
            _seconds: f64,
            _id: ChannelId,
            _events: &Sender<Event>,
        ) -> Pushed {
            Pushed::default()
        }
        pub(crate) fn finish(&mut self, _seconds: f64, _id: ChannelId, _events: &Sender<Event>) {}
    }
}
