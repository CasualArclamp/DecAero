// made by CasualArclamp
//! The Inmarsat-C tab under the band: the messages that closed (Message
//! Data to ships and EGC broadcasts) in a table, and the selected one's
//! text beside it, wide enough for a 69-column telex line.
//!
//! "save to file" keeps them in a plain text file a day (UTC) beside the
//! ACARS log, Documents\DecAero\stdc. It is off unless ticked.

use crate::recorder;
use crate::theme::*;
use decaero_engine::stdc::StdcMessage;
use eframe::egui::{self, RichText, Ui};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Messages kept for the table.
const KEPT: usize = 500;
/// Width of the table, the rest is the text.
const TABLE_WIDTH: f32 = 300.0;

pub struct StdcLog {
    dir: PathBuf,
    /// The day's file, and which day it is.
    file: Option<((i64, u32, u32), BufWriter<File>)>,
    /// Messages written this run.
    pub written: u64,
}

impl StdcLog {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            file: None,
            written: 0,
        }
    }

    /// Beside the call recordings: Documents\DecAero\stdc.
    pub fn default_dir() -> PathBuf {
        recorder::Recorder::default_dir().with_file_name("stdc")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Add `m`, heard at `unix` seconds (UTC) on `mhz` (0 if unknown): a
    /// header line, the text (or the bytes in hex) and an empty line.
    pub fn write(&mut self, unix: f64, m: &StdcMessage, mhz: f64) -> Result<(), String> {
        let (y, mo, d, h, mi, s) = recorder::civil(unix as i64);
        let day = (y, mo, d);
        if self.file.as_ref().is_none_or(|(open, _)| *open != day) {
            std::fs::create_dir_all(&self.dir)
                .map_err(|e| format!("{}: {e}", self.dir.display()))?;
            let path = self.dir.join(format!("stdc-{y:04}-{mo:02}-{d:02}.txt"));
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            self.file = Some((day, BufWriter::new(file)));
        }
        let text = format_message((y, mo, d, h, mi, s), m, mhz);
        let (_, w) = self.file.as_mut().expect("opened above");
        // Flushed at once, so the file can be searched while it grows.
        writeln!(w, "{text}")
            .and_then(|()| w.flush())
            .map_err(|e| format!("Inmarsat-C log: {e}"))?;
        self.written += 1;
        Ok(())
    }
}

/// One message as a header line and its body.
fn format_message(
    (y, mo, d, h, mi, s): (i64, u32, u32, u32, u32, u32),
    m: &StdcMessage,
    mhz: f64,
) -> String {
    let mut out = format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}Z");
    if let Some(st) = &m.station {
        out.push_str(&format!("  {st}"));
    }
    if mhz > 0.0 {
        out.push_str(&format!("  {mhz:.4} MHz"));
    }
    out.push_str(&format!("  |  {}\n", m.line));
    for row in m.body().lines() {
        out.push_str(row.trim_end());
        out.push('\n');
    }
    out
}

/// What kind of message, in a word, for the table.
fn kind(m: &StdcMessage) -> &'static str {
    if m.egc { "EGC" } else { "message" }
}

#[derive(Default)]
pub struct StdcPanel {
    pub messages: VecDeque<StdcMessage>,
    /// The newest message taken from the engine (its `seq`).
    pub seen: u64,
    /// The message whose text is shown (its `seq`): the newest when none.
    selected: Option<u64>,
    pub log: Option<StdcLog>,
}

impl StdcPanel {
    /// A message from the engine.
    pub fn push(&mut self, m: StdcMessage) {
        self.seen = self.seen.max(m.seq);
        self.messages.push_back(m);
        while self.messages.len() > KEPT {
            self.messages.pop_front();
        }
    }

    /// A new input: the old messages go.
    pub fn clear(&mut self) {
        self.messages.clear();
        self.seen = 0;
        self.selected = None;
    }

    /// The controls on the tab's own line.
    pub fn bar(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new(match self.messages.len() {
                1 => "1 message".to_string(),
                n => format!("{n} messages"),
            })
            .color(DIM)
            .size(11.0),
        );
        let mut saving = self.log.is_some();
        let dir = self
            .log
            .as_ref()
            .map_or_else(StdcLog::default_dir, |l| l.dir().to_path_buf());
        let hint = format!(
            "Write every Inmarsat-C message to a file a day in {}",
            dir.display()
        );
        let text = match &self.log {
            Some(l) if l.written > 0 => format!("save to file ({})", l.written),
            _ => "save to file".to_string(),
        };
        if ui.checkbox(&mut saving, text).on_hover_text(hint).changed() {
            self.log = saving.then(|| StdcLog::new(dir));
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        if self.messages.is_empty() {
            ui.label(
                RichText::new(
                    "No Inmarsat-C message yet. A 1200 Bd carrier with the STD-C unique word is decoded by itself (channel mode STD-C); its packets are in the Signalling log.",
                )
                .color(DIM),
            );
            return;
        }
        let shown = self
            .selected
            .filter(|s| self.messages.iter().any(|m| m.seq == *s))
            .or_else(|| self.messages.back().map(|m| m.seq));
        let mut pick = None;
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(TABLE_WIDTH);
                egui::ScrollArea::vertical()
                    .id_salt("stdc-table")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new("stdc-messages")
                            .num_columns(4)
                            .spacing([12.0, 3.0])
                            .striped(true)
                            .show(ui, |ui| {
                                for h in ["UTC", "kind", "bytes", "content"] {
                                    ui.label(RichText::new(h).color(DIM).size(11.0));
                                }
                                ui.end_row();
                                for m in self.messages.iter().rev() {
                                    let on = shown == Some(m.seq);
                                    let time = m.time_utc.as_deref().unwrap_or("--:--:--");
                                    if ui
                                        .selectable_label(on, RichText::new(time).monospace())
                                        .clicked()
                                    {
                                        pick = Some(m.seq);
                                    }
                                    ui.label(RichText::new(kind(m)).color(if m.egc {
                                        AMBER
                                    } else {
                                        VFO
                                    }));
                                    ui.label(
                                        RichText::new(format!(
                                            "{}{}",
                                            m.bytes.len(),
                                            if m.whole { "" } else { " part" }
                                        ))
                                        .color(if m.whole { TEXT } else { WARN })
                                        .monospace(),
                                    );
                                    ui.label(&m.content);
                                    ui.end_row();
                                }
                            });
                    });
            });
            ui.separator();
            ui.vertical(|ui| {
                let Some(m) = shown.and_then(|s| self.messages.iter().find(|m| m.seq == s)) else {
                    return;
                };
                egui::ScrollArea::both()
                    .id_salt("stdc-text")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // The carrier it came on, then the message in words.
                        if let Some(st) = &m.station {
                            ui.add(
                                egui::Label::new(RichText::new(st).color(GOOD).size(11.0))
                                    .wrap_mode(egui::TextWrapMode::Extend),
                            );
                        }
                        ui.add(
                            egui::Label::new(RichText::new(&m.line).color(DIM).size(11.0))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(m.body())
                                    .monospace()
                                    .color(if m.text.is_some() { TEXT } else { DIM }),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(true),
                        );
                    });
            });
        });
        if pick.is_some() {
            self.selected = pick;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_a_header_line_and_its_text() {
        let m = StdcMessage {
            seq: 1,
            seconds: 10.0,
            channel: 3,
            station: Some("LES TDM 112".into()),
            time_utc: Some("16:09:33".into()),
            line: "EGC message 1 · complete".into(),
            content: "IA5 text".into(),
            text: Some("LINE ONE  \r\nLINE TWO\r\n".into()),
            bytes: b"LINE ONE  \r\nLINE TWO\r\n".to_vec(),
            whole: true,
            egc: true,
        };
        let out = format_message((2026, 12, 21, 16, 9, 40), &m, 1537.7);
        assert_eq!(
            out,
            "2026-12-21 16:09:40Z  LES TDM 112  1537.7000 MHz  |  EGC message 1 · complete\nLINE ONE\nLINE TWO\n"
        );
        // Bytes that are not text are given in hex, 24 a row.
        let m = StdcMessage {
            text: None,
            bytes: vec![0xAB; 25],
            ..m
        };
        let body = m.body();
        assert_eq!(body.lines().count(), 2);
        assert!(body.starts_with("AB AB"));
    }
}
