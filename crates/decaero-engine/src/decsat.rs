// made by CasualArclamp
//! A DecSAT server (`decsat-server`, `decsat-server-app`) as live input:
//! `decsat://HOST[:5262][?radio=KEY&bits=N&bias=on]`.
//!
//! DecAero asks for the server's "dumb" mode: the server only reads its
//! radio and sends the I/Q, and DecAero's own engine does all the work.
//! The protocol is DecSAT's own (`docs/REMOTE.md` and
//! `crates/decsat-remote` in CasualArclamp/DecSAT):
//!
//! * frames of `u32 length, u8 kind, u8 flags, payload`, little-endian;
//! * the client sends `DSR1`, then `Hello`; the server answers
//!   `ServerHello`, an optional password challenge, then `Ready` with its
//!   radios; the client sends `Start` and the server answers `Started`;
//! * control messages are postcard-encoded enums. Only the variants DecAero
//!   uses are written out here; the others are kept as placeholders so
//!   that each variant keeps its number.
//!
//! The server's receiver is receive only. The bias tee stays off unless
//! the caller asks for it.

use crate::Source;
use crate::smgui::{Value, Widget};
use num_complex::Complex32;
use serde::{Deserialize, Serialize};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The port a DecSAT server listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 5262;
/// Sent first: the protocol's name and generation.
const MAGIC: [u8; 4] = *b"DSR1";
/// DecSAT's `wire::PROTO`, the newest this client knows. The server refuses
/// any number but its own.
pub const PROTO: u16 = 5;
/// The numbers this client can speak, newest first. 5 (DecSAT after
/// v1.21.0) changed only the VFO status messages, which a client that asks
/// for I/Q never gets: the messages used here are the same in 4 and 5. A
/// server that answers with the other number is called again with it.
const PROTOS: [u16; 2] = [PROTO, 4];
const MAX_FRAME: usize = 8 << 20;
const FLAG_ZSTD: u8 = 1;
const KIND_CONTROL: u8 = 0;
const KIND_IQ: u8 = 1;
/// Samples that share one gain code in an I/Q frame.
const IQ_BLOCK: usize = 1024;
const IQ_HEADER: usize = 13;
/// The sample widths a server can send.
pub const BITS: [u8; 6] = [4, 6, 8, 10, 12, 16];
/// A server ends a link that is quiet for 15 s; ping well inside that.
const PING: Duration = Duration::from_secs(2);
const LABEL: &[u8] = b"decsat-remote-auth-v1";

// ------------------------------------------------------------- messages

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Hello {
    proto: u16,
    version: String,
    name: String,
    takeover: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ServerMode {
    Exclusive,
    Shared,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct IqParams {
    bits: u8,
    zstd: i32,
    slice: Option<(f64, f64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Mode {
    Dumb(IqParams),
    /// Not used by DecAero.
    Smart,
}

/// One gain control of the server's radio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gain {
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub value: f64,
}

/// A radio the server offers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RadioInfo {
    pub key: String,
    pub name: String,
    pub min_hz: f64,
    pub max_hz: f64,
    pub rates: Vec<f64>,
    pub gains: Vec<Gain>,
    /// The bias tee's voltage, or `None` when there is none.
    pub bias_tee: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RadioRequest {
    key: String,
    center_hz: f64,
    sample_rate: f64,
    gains: Vec<(String, f64)>,
    bias_tee: bool,
}

/// Client to server, in DecSAT's variant order.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum C2S {
    Hello(Hello),
    Auth {
        client_nonce: [u8; 32],
        proof: Vec<u8>,
    },
    Start {
        radio: Option<RadioRequest>,
        mode: Mode,
    },
    Stop,
    Tune {
        hz: f64,
    },
    Gain {
        name: String,
        value: f64,
    },
    SetPaused,
    SetDcRemoval,
    SetFftSize,
    AddVfo,
    UpdateVfo,
    RemoveVfo,
    Camp,
    TsPids,
    Ping(u64),
}

/// Server to client, in DecSAT's variant order. The placeholders are never
/// sent in dumb mode; if one comes, its body is ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum S2C {
    ServerHello {
        proto: u16,
        version: String,
        name: String,
        mode: ServerMode,
        nonce: Option<[u8; 32]>,
    },
    Ready {
        radios: Vec<RadioInfo>,
    },
    Refused(String),
    Started {
        sample_rate: f64,
        center_hz: f64,
        description: String,
        gains: Vec<Gain>,
    },
    Stopped(String),
    Note(String),
    VfoGone,
    Camped,
    Shared,
    Tuned {
        center_hz: f64,
    },
    Stats(LinkStats),
    Pong(u64),
}

/// What the server says about the link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkStats {
    pub bytes_per_sec: f64,
    pub iq_dropped: u64,
    pub ts_dropped: u64,
    pub rows_thinned: u64,
    pub row_divider: u32,
}

fn encode<T: Serialize>(m: &T) -> Vec<u8> {
    // Rust note: encoding to a growing Vec cannot run out of room.
    postcard::to_stdvec(m).expect("encoding to a Vec")
}

fn bad(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, msg.into())
}

// ---------------------------------------------------------------- frames

fn write_frame(w: &mut impl Write, kind: u8, payload: &[u8]) -> Result<()> {
    let mut f = Vec::with_capacity(6 + payload.len());
    f.extend_from_slice(&((payload.len() + 2) as u32).to_le_bytes());
    f.extend_from_slice(&[kind, 0]);
    f.extend_from_slice(payload);
    w.write_all(&f)
}

/// One frame: (kind, payload decompressed, bytes on the wire).
fn read_frame(r: &mut impl Read) -> Result<(u8, Vec<u8>, usize)> {
    let mut head = [0u8; 6];
    r.read_exact(&mut head)?;
    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
    if !(2..=MAX_FRAME).contains(&len) {
        return Err(bad(format!("frame of {len} bytes")));
    }
    let mut body = vec![0u8; len - 2];
    r.read_exact(&mut body)?;
    if head[5] & FLAG_ZSTD != 0 {
        let mut out = Vec::new();
        ruzstd::decoding::StreamingDecoder::new(&body[..])
            .map_err(|e| bad(e.to_string()))?
            // A hostile peer cannot make a frame grow past the limit.
            .take(MAX_FRAME as u64 + 1)
            .read_to_end(&mut out)?;
        if out.len() > MAX_FRAME {
            return Err(bad("frame expands too far"));
        }
        body = out;
    }
    Ok((head[4], body, len + 4))
}

fn send(s: &mut TcpStream, m: &C2S) -> Result<()> {
    write_frame(s, KIND_CONTROL, &encode(m))
}

/// The next control message, skipping any other frame.
fn read_control(s: &mut TcpStream) -> Result<S2C> {
    loop {
        let (kind, body, _) = read_frame(s)?;
        if kind == KIND_CONTROL {
            return postcard::from_bytes(&body).map_err(|e| bad(format!("bad message ({e})")));
        }
    }
}

// ------------------------------------------------------------------ auth

/// The answer to a password challenge:
/// `HMAC-SHA-256(password, label ‖ server nonce ‖ client nonce)`.
fn proof(password: &str, server: &[u8; 32], client: &[u8; 32]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    // Rust note: `new_from_slice` fails only for fixed-size keys; HMAC
    // takes a key of any length.
    let mut m = Hmac::<sha2::Sha256>::new_from_slice(password.as_bytes()).expect("any key");
    m.update(LABEL);
    m.update(server);
    m.update(client);
    m.finalize().into_bytes().to_vec()
}

// -------------------------------------------------------------------- IQ

/// Append the samples of a packed I/Q frame to `out`: `u64 first sample`,
/// `u32 count`, `u8 bits`, one gain code a block of 1024, then I and Q as
/// two's complement, packed MSB first. The value is `word / 2^(bits-1) /
/// 2^(code/4)`. Returns (first sample, count).
fn unpack(payload: &[u8], out: &mut Vec<Complex32>) -> Option<(u64, usize)> {
    if payload.len() < IQ_HEADER {
        return None;
    }
    let first = u64::from_le_bytes(payload[..8].try_into().ok()?);
    let n = u32::from_le_bytes(payload[8..12].try_into().ok()?) as usize;
    let bits = payload[12];
    if !BITS.contains(&bits) {
        return None;
    }
    let blocks = n.div_ceil(IQ_BLOCK);
    let codes = payload.get(IQ_HEADER..IQ_HEADER + blocks)?;
    let data = &payload[IQ_HEADER + blocks..];
    if data.len() < (n * 2 * bits as usize).div_ceil(8) {
        return None;
    }
    let full = (1u32 << (bits - 1)) as f32;
    let mut at = 0usize;
    let mut acc = 0u64;
    let mut have = 0u32;
    let mut next = || -> i32 {
        match bits {
            8 => {
                at += 1;
                i32::from(data[at - 1] as i8)
            }
            16 => {
                at += 2;
                i32::from(i16::from_be_bytes([data[at - 2], data[at - 1]]))
            }
            _ => {
                while have < u32::from(bits) {
                    acc = (acc << 8) | u64::from(data[at]);
                    at += 1;
                    have += 8;
                }
                have -= u32::from(bits);
                let v = ((acc >> have) & ((1u64 << bits) - 1)) as u32;
                // Sign-extend the `bits`-wide word.
                ((v << (32 - u32::from(bits))) as i32) >> (32 - u32::from(bits))
            }
        }
    };
    out.reserve(n);
    for i in 0..n {
        let code = codes[i / IQ_BLOCK] as i8;
        let scale = 1.0 / (full * (f32::from(code) / 4.0).exp2());
        let re = next() as f32 * scale;
        let im = next() as f32 * scale;
        out.push(Complex32::new(re, im));
    }
    Some((first, n))
}

// ---------------------------------------------------------------- source

/// How to open a DecSAT server.
#[derive(Debug, Clone, Default)]
pub struct DecsatOptions {
    /// The radio's key (`hackrf`, `airspy`, `pluto`, `file`, `net`, …);
    /// `None` takes the first radio that covers `center_hz`.
    pub radio: Option<String>,
    /// Centre frequency, Hz; 0 for the middle of the radio's range.
    pub center_hz: f64,
    /// The rate wanted, Hz: the radio's lowest rate at or above it is used
    /// (its highest when none is). 0 for the radio's lowest rate.
    pub rate: f64,
    /// Bits a component on the link: 4, 6, 8, 10, 12 or 16 (8 if not one).
    pub bits: u8,
    pub password: Option<String>,
    /// Power the antenna port through the radio's bias tee. Off unless the
    /// user asks.
    pub bias_tee: bool,
    /// Replace a client that already holds the server, if it allows that.
    pub takeover: bool,
}

/// What a server said about itself.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub radios: Vec<RadioInfo>,
}

/// `decsat://HOST[:PORT][?radio=KEY&bits=N&bias=on]` into the address and the
/// options the URL gives; `options` holds the rest.
pub fn parse_url(url: &str, options: &mut DecsatOptions) -> Result<String> {
    let rest = url
        .strip_prefix("decsat://")
        .ok_or_else(|| bad("expected decsat://HOST[:PORT]"))?;
    let (host, query) = rest.split_once('?').unwrap_or((rest, ""));
    let host = host.trim_end_matches('/');
    if host.is_empty() {
        return Err(bad("decsat:// needs a host"));
    }
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "radio" => options.radio = Some(v.to_string()).filter(|v| !v.is_empty()),
            "bits" => {
                options.bits = v
                    .parse()
                    .map_err(|_| bad(format!("bits={v}: give 4, 6, 8, 10, 12 or 16")))?
            }
            // Only an explicit "on" powers the antenna port.
            "bias" => options.bias_tee = v == "on",
            other => return Err(bad(format!("unknown option {other}= in the URL"))),
        }
    }
    Ok(if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:{DEFAULT_PORT}")
    })
}

fn resolve(addr: &str) -> Result<SocketAddr> {
    addr.to_socket_addrs()?
        .next()
        .ok_or_else(|| bad(format!("cannot find {addr}")))
}

/// Connect, say hello and answer a password challenge, up to `Ready`.
fn handshake(addr: &str, o: &DecsatOptions) -> Result<(TcpStream, ServerInfo)> {
    let mut proto = PROTO;
    for _ in 0..PROTOS.len() {
        // Rust note: the inner `Result` is "the server speaks another
        // number" (its `Err` holds that number), the outer one a real error.
        match handshake_as(addr, o, proto)? {
            Ok(link) => return Ok(link),
            Err(theirs) if theirs != proto && PROTOS.contains(&theirs) => proto = theirs,
            Err(theirs) => {
                return Err(bad(format!(
                    "the server speaks protocol {theirs}, DecAero {} to {}: update one of them",
                    PROTOS[PROTOS.len() - 1],
                    PROTO
                )));
            }
        }
    }
    Err(bad("the server changed its protocol number between calls"))
}

/// [`handshake`] saying protocol `ours`. `Ok(Err(n))`: the server speaks `n`.
fn handshake_as(
    addr: &str,
    o: &DecsatOptions,
    ours: u16,
) -> Result<std::result::Result<(TcpStream, ServerInfo), u16>> {
    let mut s = TcpStream::connect_timeout(&resolve(addr)?, Duration::from_secs(5))?;
    let _ = s.set_nodelay(true);
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.write_all(&MAGIC)?;
    send(
        &mut s,
        &C2S::Hello(Hello {
            proto: ours,
            version: format!("DecAero {}", env!("CARGO_PKG_VERSION")),
            name: "DecAero".into(),
            takeover: o.takeover,
        }),
    )?;
    let (name, version) = match read_control(&mut s)? {
        S2C::ServerHello {
            proto,
            version,
            name,
            mode,
            nonce,
        } => {
            if proto != ours {
                return Ok(Err(proto));
            }
            if mode == ServerMode::Shared {
                return Err(bad(
                    "a shared DecSAT server sends no I/Q; use one that is not shared",
                ));
            }
            if let Some(n) = nonce {
                let pw = o
                    .password
                    .as_deref()
                    .ok_or_else(|| bad("this server needs a password"))?;
                let mut client_nonce = [0u8; 32];
                getrandom::fill(&mut client_nonce).map_err(|e| bad(e.to_string()))?;
                let proof = proof(pw, &n, &client_nonce);
                send(
                    &mut s,
                    &C2S::Auth {
                        client_nonce,
                        proof,
                    },
                )?;
            }
            (name, version)
        }
        S2C::Refused(why) => return Err(bad(why)),
        _ => return Err(bad("unexpected answer from the server")),
    };
    match read_control(&mut s)? {
        S2C::Ready { radios } => Ok(Ok((
            s,
            ServerInfo {
                name,
                version,
                radios,
            },
        ))),
        S2C::Refused(why) => Err(bad(why)),
        _ => Err(bad("unexpected answer from the server")),
    }
}

/// Ask a server which radios it has, then hang up.
pub fn probe(url: &str, options: &DecsatOptions) -> Result<ServerInfo> {
    let mut o = options.clone();
    let addr = parse_url(url, &mut o)?;
    let (s, info) = handshake(&addr, &o)?;
    let _ = s.shutdown(Shutdown::Both);
    Ok(info)
}

/// The radio and the request DecAero makes of it.
fn request(radios: &[RadioInfo], o: &DecsatOptions) -> Result<(RadioInfo, RadioRequest)> {
    let names = || {
        radios
            .iter()
            .map(|r| r.key.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let covers = |r: &RadioInfo| o.center_hz <= 0.0 || (r.min_hz..=r.max_hz).contains(&o.center_hz);
    let radio = match &o.radio {
        Some(key) => radios.iter().find(|r| r.key == *key).ok_or_else(|| {
            bad(format!(
                "the server has no radio {key} (it has: {})",
                names()
            ))
        })?,
        None => radios
            .iter()
            .find(|r| covers(r))
            .or(radios.first())
            .ok_or_else(|| bad("the server offers no radio"))?,
    }
    .clone();
    if o.bias_tee && radio.bias_tee.is_none() {
        return Err(bad(format!("{} has no bias tee here", radio.name)));
    }
    let mut rates = radio.rates.clone();
    rates.sort_by(f64::total_cmp);
    let sample_rate = rates
        .iter()
        .copied()
        .find(|&r| r >= o.rate)
        .or(rates.last().copied())
        .ok_or_else(|| bad(format!("{} offers no sample rate", radio.name)))?;
    let center_hz = if o.center_hz > 0.0 {
        o.center_hz.clamp(radio.min_hz, radio.max_hz)
    } else {
        (radio.min_hz + radio.max_hz) / 2.0
    };
    let req = RadioRequest {
        key: radio.key.clone(),
        center_hz,
        sample_rate,
        gains: Vec::new(),
        bias_tee: o.bias_tee,
    };
    Ok((radio, req))
}

/// What the reader thread and the source share.
struct Link {
    tx: Mutex<TcpStream>,
    stop: AtomicBool,
    dropped: AtomicU64,
    bytes: AtomicU64,
    /// Why the link ended.
    failure: Mutex<Option<String>>,
    center_hz: Mutex<f64>,
    gains: Mutex<Vec<Gain>>,
    /// Increments when the menu must be drawn again.
    menu_seq: AtomicU64,
    note: Mutex<Option<String>>,
    stats: Mutex<LinkStats>,
}

impl Link {
    fn send(&self, m: &C2S) {
        let mut s = self.tx.lock().unwrap();
        if let Err(e) = send(&mut s, m) {
            self.fail(format!("send failed ({e})"));
            let _ = s.shutdown(Shutdown::Both);
        }
    }
    fn fail(&self, why: String) {
        self.failure.lock().unwrap().get_or_insert(why);
    }
}

/// The engine's side of a DecSAT server.
pub struct DecsatSource {
    name: String,
    rate: f64,
    blocks: Receiver<Vec<Complex32>>,
    held: Vec<Complex32>,
    link: Arc<Link>,
    radios: Vec<RadioInfo>,
}

impl DecsatSource {
    /// Samples lost: by this end when the engine fell behind, and by the
    /// server when the link did.
    pub fn dropped(&self) -> u64 {
        self.link.dropped.load(Ordering::Relaxed)
    }
    /// The radios the server listed when the link opened.
    pub fn radios(&self) -> &[RadioInfo] {
        &self.radios
    }
    /// The radio's centre frequency, Hz, as the server last said.
    pub fn center_hz(&self) -> f64 {
        *self.link.center_hz.lock().unwrap()
    }
    /// What the server says about the link.
    pub fn stats(&self) -> LinkStats {
        *self.link.stats.lock().unwrap()
    }
}

/// Connect to a DecSAT server and start its radio.
pub fn open(url: &str, options: &DecsatOptions) -> Result<DecsatSource> {
    let mut o = options.clone();
    let addr = parse_url(url, &mut o)?;
    if !BITS.contains(&o.bits) {
        o.bits = 8;
    }
    let (mut s, info) = handshake(&addr, &o)?;
    let (_radio, req) = request(&info.radios, &o)?;
    send(
        &mut s,
        &C2S::Start {
            radio: Some(req),
            mode: Mode::Dumb(IqParams {
                bits: o.bits,
                zstd: 0,
                slice: None,
            }),
        },
    )?;
    let (rate, center_hz, description, gains) = loop {
        match read_control(&mut s)? {
            S2C::Started {
                sample_rate,
                center_hz,
                description,
                gains,
            } => break (sample_rate, center_hz, description, gains),
            S2C::Stopped(why) | S2C::Refused(why) => return Err(bad(why)),
            _ => {}
        }
    };
    // A NaN rate fails this test too.
    if rate.is_nan() || rate <= 0.0 {
        return Err(bad("the server gave no sample rate"));
    }
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    let link = Arc::new(Link {
        tx: Mutex::new(s.try_clone()?),
        stop: AtomicBool::new(false),
        dropped: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        failure: Mutex::new(None),
        center_hz: Mutex::new(center_hz),
        gains: Mutex::new(gains),
        menu_seq: AtomicU64::new(1),
        note: Mutex::new(None),
        stats: Mutex::new(LinkStats::default()),
    });
    // About 1.5 s of samples in the queue: blocks are 1/50 s each.
    let (tx, rx) = std::sync::mpsc::sync_channel(64);
    {
        let link = link.clone();
        std::thread::Builder::new()
            .name("decsat-rx".into())
            .spawn(move || reader(&mut s, &link, &tx))?;
    }
    {
        let link = link.clone();
        std::thread::Builder::new()
            .name("decsat-ping".into())
            .spawn(move || {
                let mut t = 0;
                while !link.stop.load(Ordering::Relaxed) && link.failure.lock().unwrap().is_none() {
                    std::thread::sleep(PING);
                    t += 1;
                    link.send(&C2S::Ping(t));
                }
            })?;
    }
    Ok(DecsatSource {
        name: format!("DecSAT server {addr} ({}) · {description}", info.name),
        rate,
        blocks: rx,
        held: Vec::new(),
        link,
        radios: info.radios,
    })
}

fn reader(s: &mut TcpStream, link: &Link, tx: &SyncSender<Vec<Complex32>>) {
    let mut next = 0u64;
    while !link.stop.load(Ordering::Relaxed) {
        let (kind, body, n) = match read_frame(s) {
            Ok(f) => f,
            Err(e) => {
                link.fail(format!("connection lost ({e})"));
                return;
            }
        };
        link.bytes.fetch_add(n as u64, Ordering::Relaxed);
        match kind {
            KIND_IQ => {
                let mut block = Vec::new();
                let Some((first, count)) = unpack(&body, &mut block) else {
                    continue;
                };
                if first > next {
                    // The server dropped frames when the link fell behind.
                    link.dropped.fetch_add(first - next, Ordering::Relaxed);
                }
                next = first + count as u64;
                match tx.try_send(block) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        link.dropped.fetch_add(count as u64, Ordering::Relaxed);
                    }
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
            KIND_CONTROL => match postcard::from_bytes::<S2C>(&body) {
                Ok(S2C::Tuned { center_hz }) => *link.center_hz.lock().unwrap() = center_hz,
                Ok(S2C::Stats(st)) => *link.stats.lock().unwrap() = st,
                Ok(S2C::Note(n)) => *link.note.lock().unwrap() = Some(n),
                Ok(S2C::Stopped(why) | S2C::Refused(why)) => {
                    link.fail(format!("the server stopped: {why}"));
                    return;
                }
                _ => {}
            },
            _ => {}
        }
    }
}

impl Drop for DecsatSource {
    fn drop(&mut self) {
        self.link.stop.store(true, Ordering::Relaxed);
        let mut s = self.link.tx.lock().unwrap();
        let _ = send(&mut s, &C2S::Stop);
        let _ = s.shutdown(Shutdown::Both);
    }
}

impl Source for DecsatSource {
    fn rate(&self) -> f64 {
        self.rate
    }
    fn read(&mut self, n: usize) -> Option<Vec<Complex32>> {
        while self.held.len() < n {
            match self.blocks.recv_timeout(Duration::from_millis(500)) {
                Ok(b) => self.held.extend(b),
                Err(RecvTimeoutError::Timeout) => {
                    if self.link.stop.load(Ordering::Relaxed)
                        || self.link.failure.lock().unwrap().is_some()
                    {
                        return None;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
        let rest = self.held.split_off(n);
        Some(std::mem::replace(&mut self.held, rest))
    }
    fn describe(&self) -> String {
        if let Some(why) = &*self.link.failure.lock().unwrap() {
            return format!("{} · {why}", self.name);
        }
        let mut d = format!("{} · {:.0} kS/s", self.name, self.rate / 1e3);
        if let Some(n) = &*self.link.note.lock().unwrap() {
            d.push_str(&format!(" · {n}"));
        }
        d
    }
    fn live(&self) -> bool {
        true
    }
    fn tune(&mut self, center_hz: f64) {
        self.link.send(&C2S::Tune { hz: center_hz });
    }
    /// The radio's gains as sliders.
    fn menu(&self, seen: u64) -> Option<(u64, Vec<Widget>)> {
        let seq = self.link.menu_seq.load(Ordering::Relaxed);
        if seq == seen {
            return None;
        }
        let mut w = Vec::new();
        for g in self.link.gains.lock().unwrap().iter() {
            w.push(Widget::Label(g.name.clone()));
            if g.max - g.min == 1.0 && g.step == 1.0 {
                w.push(Widget::Checkbox {
                    id: format!("##{}", g.name),
                    value: g.value > g.min,
                });
            } else {
                w.push(Widget::SliderFloat {
                    id: format!("##{}", g.name),
                    value: g.value as f32,
                    min: g.min as f32,
                    max: g.max as f32,
                    step: g.step as f32,
                });
            }
        }
        Some((seq, w))
    }
    fn menu_action(&mut self, id: &str, value: &Value) {
        let name = id.trim_start_matches("##");
        let mut gains = self.link.gains.lock().unwrap();
        let Some(g) = gains.iter_mut().find(|g| g.name == name) else {
            return;
        };
        g.value = match value {
            Value::Float(v) => f64::from(*v),
            Value::Int(v) => f64::from(*v),
            Value::Bool(on) => {
                if *on {
                    g.max
                } else {
                    g.min
                }
            }
            _ => return,
        }
        .clamp(g.min, g.max);
        let (name, value) = (g.name.clone(), g.value);
        drop(gains);
        self.link.menu_seq.fetch_add(1, Ordering::Relaxed);
        self.link.send(&C2S::Gain { name, value });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pack as DecSAT's `iq::pack` does at 4 bits: one gain code, the words
    /// MSB first.
    #[test]
    fn four_and_eight_bit_frames_unpack() {
        // 4 bits, gain code 0: the word is x * 8. Words 7, -8, 1, -1.
        let mut f = 5u64.to_le_bytes().to_vec();
        f.extend_from_slice(&2u32.to_le_bytes());
        f.push(4);
        f.push(0);
        f.extend_from_slice(&[0x78, 0x1F]);
        let mut out = Vec::new();
        assert_eq!(unpack(&f, &mut out), Some((5, 2)));
        assert_eq!(
            out,
            [Complex32::new(0.875, -1.0), Complex32::new(0.125, -0.125)]
        );
        // 8 bits, gain code 4 (x2): the word is x * 2 * 128.
        let mut f = 0u64.to_le_bytes().to_vec();
        f.extend_from_slice(&1u32.to_le_bytes());
        f.extend_from_slice(&[8, 4, 64, 0xC0]);
        out.clear();
        unpack(&f, &mut out).unwrap();
        assert_eq!(out, [Complex32::new(0.25, -0.25)]);
        // Short data is refused.
        assert!(unpack(&f[..f.len() - 1], &mut out).is_none());
    }

    #[test]
    fn urls() {
        let mut o = DecsatOptions::default();
        assert_eq!(parse_url("decsat://pi", &mut o).unwrap(), "pi:5262");
        assert_eq!(
            parse_url("decsat://10.0.0.2:6000/?radio=airspy&bits=4", &mut o).unwrap(),
            "10.0.0.2:6000"
        );
        assert_eq!(o.radio.as_deref(), Some("airspy"));
        assert_eq!(o.bits, 4);
        assert!(!o.bias_tee);
        parse_url("decsat://pi?bias=on", &mut o).unwrap();
        assert!(o.bias_tee);
        assert!(parse_url("decsat://pi?colour=red", &mut o).is_err());
        assert!(parse_url("sdrpp://pi", &mut o).is_err());
    }

    /// The control messages keep DecSAT's variant numbers.
    #[test]
    fn variant_numbers() {
        assert_eq!(encode(&C2S::Ping(3)), [14, 3]);
        assert_eq!(encode(&C2S::Stop), [3]);
        let b = [9u8, 0, 0, 0, 0, 0, 0, 0xF0, 0x3F];
        assert!(matches!(
            postcard::from_bytes::<S2C>(&b).unwrap(),
            S2C::Tuned { center_hz } if center_hz == 1.0
        ));
    }

    /// The answer is 32 bytes and depends on the password and both nonces.
    #[test]
    fn password_proof() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let p = proof("pw", &a, &b);
        assert_eq!(p.len(), 32);
        assert_ne!(p, proof("pw", &b, &a));
        assert_ne!(p, proof("pX", &a, &b));
    }

    /// Choosing the radio and its rate.
    #[test]
    fn radio_choice() {
        let radio = |key: &str, lo: f64, hi: f64, rates: Vec<f64>| RadioInfo {
            key: key.into(),
            name: key.into(),
            min_hz: lo,
            max_hz: hi,
            rates,
            gains: vec![],
            bias_tee: None,
        };
        let radios = [
            radio("hf", 0.0, 30e6, vec![2e6]),
            radio("airspy", 24e6, 1.8e9, vec![10e6, 3e6, 6e6]),
        ];
        let o = DecsatOptions {
            center_hz: 1545e6,
            rate: 1e6,
            ..Default::default()
        };
        let (r, req) = request(&radios, &o).unwrap();
        assert_eq!((r.key.as_str(), req.sample_rate), ("airspy", 3e6));
        let o = DecsatOptions { rate: 20e6, ..o };
        assert_eq!(request(&radios, &o).unwrap().1.sample_rate, 10e6);
        let o = DecsatOptions {
            bias_tee: true,
            ..o
        };
        assert!(request(&radios, &o).is_err(), "no bias tee");
    }
}
