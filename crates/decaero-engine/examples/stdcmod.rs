// made by CasualArclamp
//! Test modulator for Inmarsat-C: a made LES TDM as I/Q in a WAV file, for
//! the `headless` example and the GUI. Not a recording: the packets are
//! built here, and the message text is invented.
//!
//! ```text
//! cargo run --release -p decaero-engine --example stdcmod -- out/stdc.wav [FRAMES] [ES_N0_DB] [OFFSET_HZ]
//! ```
//!
//! Each frame (8.64 s) starts with a Bulletin Board and a Signalling
//! Channel descriptor (those of LES 112, from DecSAT's tests, the frame
//! number counted on). Frames 2 to 4 carry one EGC broadcast in three
//! packets. The symbols are unshaped BPSK at 1200 Bd, as on the air.

use decsat_stdc::frame::{FRAME_BYTES, encode};
use decsat_stdc::packet::checksum;
use std::f64::consts::TAU;
use std::io::Write;

/// Samples a second: a whole number of samples (100) a symbol.
const RATE: u32 = 120_000;

fn from_hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|h| u8::from_str_radix(h, 16).unwrap())
        .collect()
}

/// A packet with its checksum filled in.
fn sealed(mut p: Vec<u8>) -> Vec<u8> {
    let n = p.len();
    p[n - 2] = 0;
    p[n - 1] = 0;
    let c = checksum(&p).to_be_bytes();
    p[n - 2] = c[0];
    p[n - 1] = c[1];
    p
}

/// A single-header EGC packet of an invented message (the header bytes are
/// those of the packet in DecSAT's `message.rs` tests).
fn egc(seq: u8, last: bool, text: &str) -> Vec<u8> {
    let mut p = vec![
        0x80 | 0x30,
        0,
        0x31,
        if last { 0x21 } else { 0xA1 },
        0x67,
        0xF9,
        seq,
        0x00,
        0x68,
        0x03,
        0xA2,
        0xF3,
    ];
    p.extend(text.bytes());
    p.extend([0, 0]);
    p[1] = (p.len() - 2) as u8;
    sealed(p)
}

/// xorshift64*: enough for test noise, and no crate needed.
struct Rng(u64);

impl Rng {
    fn uniform(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
    /// A pair of unit Gaussians (Box-Muller).
    fn gauss(&mut self) -> (f64, f64) {
        let r = (-2.0 * self.uniform().max(1e-300).ln()).sqrt();
        let a = TAU * self.uniform();
        (r * a.cos(), r * a.sin())
    }
}

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("the WAV file to write");
    let frames: u16 = args.next().map_or(8, |a| a.parse().expect("frames"));
    let es_n0_db: f64 = args
        .next()
        .map_or(12.0, |a| a.parse().expect("Es/N0 in dB"));
    let offset_hz: f64 = args
        .next()
        .map_or(15_000.0, |a| a.parse().expect("offset in Hz"));

    let text = [
        "TEST MESSAGE MADE BY DECAERO STDCMOD\r\nNOT A REAL BROADCAST\r\n",
        "THE QUICK BROWN FOX JUMPS OVER THE LAZY DOG 0123456789\r\n",
        "END OF TEST MESSAGE\r\nNNNN\r\n",
    ];
    let mut symbols: Vec<f32> = Vec::new();
    for k in 0..frames {
        let mut bytes = [0u8; FRAME_BYTES];
        let mut bb = from_hex("7d 00 1a 49 18 e0 40 4c f0 ff 79 08 28 04");
        let number = 6729 + k;
        bb[2..4].copy_from_slice(&number.to_be_bytes());
        let mut at = 0;
        let mut put = |p: Vec<u8>| {
            bytes[at..at + p.len()].copy_from_slice(&p);
            at += p.len();
        };
        put(sealed(bb));
        put(sealed(from_hex("6c 12 2e 1c 00 00 00 00 00 00 00 62 d6")));
        if (2..5).contains(&k) {
            let i = usize::from(k - 2);
            put(egc(i as u8 + 1, i == 2, text[i]));
        }
        symbols.extend(encode(&bytes));
    }

    // Unshaped BPSK: each symbol held for a whole number of samples.
    let per = (f64::from(RATE) / decsat_stdc::SYMBOL_RATE).round() as usize;
    // Es/N0 with Es = per samples of unit power: noise power a sample.
    let sigma = (per as f64 / (2.0 * 10f64.powf(es_n0_db / 10.0))).sqrt();
    let scale = 8000.0 / (1.0 + 3.0 * sigma);
    let n = symbols.len() * per + 2 * RATE as usize;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut out = std::io::BufWriter::new(std::fs::File::create(&path)?);
    let data = (n * 4) as u32;
    out.write_all(b"RIFF")?;
    out.write_all(&(36 + data).to_le_bytes())?;
    out.write_all(b"WAVEfmt ")?;
    out.write_all(&16u32.to_le_bytes())?;
    out.write_all(&1u16.to_le_bytes())?;
    out.write_all(&2u16.to_le_bytes())?;
    out.write_all(&RATE.to_le_bytes())?;
    out.write_all(&(RATE * 4).to_le_bytes())?;
    out.write_all(&4u16.to_le_bytes())?;
    out.write_all(&16u16.to_le_bytes())?;
    out.write_all(b"data")?;
    out.write_all(&data.to_le_bytes())?;
    let step = TAU * offset_hz / f64::from(RATE);
    for i in 0..n {
        // A second of noise alone, then the carrier, then noise again.
        let s = i
            .checked_sub(RATE as usize)
            .and_then(|j| symbols.get(j / per))
            .map_or(0.0, |&v| f64::from(v.signum()));
        let (gi, gq) = rng.gauss();
        let ph = step * i as f64;
        let re = s * ph.cos() + sigma * gi;
        let im = s * ph.sin() + sigma * gq;
        out.write_all(&((re * scale) as i16).to_le_bytes())?;
        out.write_all(&((im * scale) as i16).to_le_bytes())?;
    }
    out.flush()?;
    println!(
        "{path}: {frames} frames, Es/N0 {es_n0_db} dB, carrier at {offset_hz:+.0} Hz, {RATE} S/s"
    );
    Ok(())
}
