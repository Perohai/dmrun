//! Pure-Rust Standard MIDI Format (`.mid`/`.midi`) parser and polyphonic General MIDI synthesizer.
//!
//! Zero external dependencies and `wasm32-unknown-unknown` compatible. Decodes SMF Format 0, 1,
//! and 2 files (as well as RIFF-wrapped `RMID` containers) into interleaved stereo `f32` PCM
//! buffers suitable for direct playback through `rodio` / Web Audio with full spatial DSP,
//! pitch scaling, repeat, offset, and `SOUND_UPDATE` support.

use crate::audio_math::DEFAULT_SAMPLE_RATE;
use std::f32::consts::{FRAC_PI_2, TAU};

/// Default synthesis sample rate in Hz (`44_100`).
pub const MIDI_DEFAULT_SAMPLE_RATE: u32 = DEFAULT_SAMPLE_RATE;
/// Minimum allowed synthesis sample rate in Hz.
const MIN_SAMPLE_RATE: u32 = 8_000;
/// Maximum allowed synthesis sample rate in Hz.
const MAX_SAMPLE_RATE: u32 = 96_000;
/// Hard safety cap on synthesized duration (seconds) so huge/malformed files cannot OOM.
pub const MAX_MIDI_DURATION_SECS: f64 = 120.0;
/// Maximum simultaneous polyphonic voices.
pub const MAX_MIDI_VOICES: usize = 64;
/// Maximum parsed MIDI events across all tracks.
pub const MAX_MIDI_EVENTS: usize = 200_000;
/// Maximum tracks parsed from a single SMF file.
pub const MAX_MIDI_TRACKS: usize = 256;
/// Control-rate update interval in samples (~0.36 ms @ 44.1 kHz).
const CONTROL_BLOCK_SAMPLES: usize = 16;
/// Amplitude threshold below which a decaying/releasing voice is retired (`-80 dB`).
const SILENCE_THRESHOLD: f32 = 1e-4;
/// Maximum short trailing bar rest preserved before End-of-Track (seconds).
/// Longer dead EOT padding (common in single-note DAW exports with 10-bar markers) is trimmed
/// cleanly once all active voices finish their natural release tails.
const MAX_PRESERVED_EOT_TAIL_SECS: f64 = 1.5;

/// Decoded interleaved stereo `f32` PCM output produced by [`decode_midi_pcm`].
#[derive(Debug, Clone)]
pub struct DecodedMidiPcm {
    /// Interleaved stereo samples `[L0, R0, L1, R1, ...]` clamped to `[-1.0, 1.0]`.
    pub samples: Vec<f32>,
    /// Channel count (`2` stereo).
    pub channels: u16,
    /// Output sample rate in Hz.
    pub sample_rate: u32,
    /// Rendered audio duration in seconds.
    pub duration_secs: f64,
}

/// Extract inner SMF (`MThd...`) slice from either a raw SMF file or a RIFF `RMID` wrapper.
fn unwrap_midi_slice(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() >= 14 && &bytes[0..4] == b"MThd" {
        let header_len = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        if header_len >= 6 && 8usize.saturating_add(header_len) <= bytes.len() {
            return Some(bytes);
        }
        return None;
    }
    // Legacy Windows RIFF-wrapped MIDI (`RIFF....RMID` containing a `data` chunk with `MThd`).
    if bytes.len() >= 28 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"RMID" {
        let mut pos = 12usize;
        while pos + 8 <= bytes.len() {
            let chunk_id = &bytes[pos..pos + 4];
            let chunk_len =
                u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]])
                    as usize;
            let data_start = pos + 8;
            let data_end = data_start.saturating_add(chunk_len).min(bytes.len());
            if chunk_id == b"data" {
                let inner = &bytes[data_start..data_end];
                if inner.len() >= 14 && &inner[0..4] == b"MThd" {
                    let header_len =
                        u32::from_be_bytes([inner[4], inner[5], inner[6], inner[7]]) as usize;
                    if header_len >= 6 && 8usize.saturating_add(header_len) <= inner.len() {
                        return Some(inner);
                    }
                }
                return None;
            }
            let padded = chunk_len.saturating_add(chunk_len & 1);
            pos = data_start.saturating_add(padded);
        }
    }
    None
}

/// Fast magic-byte detector for Standard MIDI Format (`MThd`) and RIFF `RMID` files.
pub fn is_midi_bytes(bytes: &[u8]) -> bool {
    unwrap_midi_slice(bytes).is_some()
}

/// Case-insensitive file path check for `.mid` / `.midi` (ignoring `?query` and `#fragment`).
pub fn is_midi_path(path: &str) -> bool {
    let base = path.split(['?', '#']).next().unwrap_or(path);
    let last_sep = base.rfind(['/', '\\']);
    let Some(dot) = base.rfind('.') else {
        return false;
    };
    if last_sep.is_some_and(|sep| dot <= sep) {
        return false;
    }
    let ext = &base[dot + 1..];
    ext.eq_ignore_ascii_case("mid") || ext.eq_ignore_ascii_case("midi")
}

// ── SMF Parser ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
enum TimeDivision {
    TicksPerQuarter(f64),
    SmpteTicksPerSec(f64),
}

#[derive(Debug, Clone, Copy)]
enum MidiEventKind {
    Tempo(u32),
    ProgramChange { ch: u8, program: u8 },
    ControlChange { ch: u8, controller: u8, value: u8 },
    PitchBend { ch: u8, value: i16 }, // -8192..=+8191
    NoteOff { ch: u8, note: u8 },
    NoteOn { ch: u8, note: u8, velocity: u8 },
}

impl MidiEventKind {
    #[inline]
    fn sort_priority(self) -> u8 {
        match self {
            Self::Tempo(_) => 0,
            Self::ProgramChange { .. } | Self::ControlChange { .. } | Self::PitchBend { .. } => 1,
            Self::NoteOff { .. } => 2,
            Self::NoteOn { .. } => 3,
        }
    }

    #[inline]
    fn is_musical_boundary(self) -> bool {
        matches!(
            self,
            Self::NoteOn { .. }
                | Self::NoteOff { .. }
                | Self::ControlChange {
                    controller: 64 | 120 | 123,
                    ..
                }
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct RawMidiEvent {
    tick: u64,
    priority: u8,
    order: u32,
    kind: MidiEventKind,
}

#[derive(Debug, Clone, Copy)]
struct TimedMidiEvent {
    sample: usize,
    kind: MidiEventKind,
}

struct ParsedMidi {
    division: TimeDivision,
    events: Vec<RawMidiEvent>,
    eot_tick: u64,
}

fn read_vlq(data: &[u8], pos: &mut usize, limit: usize) -> Result<u32, String> {
    let mut val: u32 = 0;
    for i in 0..4 {
        if *pos >= limit {
            return Err("unexpected EOF in MIDI variable-length quantity".to_string());
        }
        let b = data[*pos];
        *pos += 1;
        val = (val << 7) | u32::from(b & 0x7F);
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        if i == 3 {
            return Err("MIDI variable-length quantity exceeds 4 bytes".to_string());
        }
    }
    Err("MIDI variable-length quantity exceeds 4 bytes".to_string())
}

fn parse_smf(bytes: &[u8]) -> Result<ParsedMidi, String> {
    let data = unwrap_midi_slice(bytes)
        .ok_or_else(|| "invalid or truncated MIDI header (missing MThd)".to_string())?;

    let header_len = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let format = u16::from_be_bytes([data[8], data[9]]);
    if format > 2 {
        return Err(format!("unsupported MIDI format {format}"));
    }
    let declared_tracks = u16::from_be_bytes([data[10], data[11]]) as usize;
    if declared_tracks == 0 {
        return Err("MIDI header declares zero tracks".to_string());
    }
    let raw_div = u16::from_be_bytes([data[12], data[13]]);
    let division = if (raw_div & 0x8000) == 0 {
        if raw_div == 0 {
            return Err("MIDI header has zero ticks-per-quarter-note division".to_string());
        }
        TimeDivision::TicksPerQuarter(f64::from(raw_div))
    } else {
        let neg_fps = (raw_div >> 8) as i8;
        let fps = match -i32::from(neg_fps) {
            29 => 29.97,
            n if n > 0 => f64::from(n),
            _ => 25.0,
        };
        let tpf = f64::from((raw_div & 0x00FF).max(1));
        TimeDivision::SmpteTicksPerSec(fps * tpf)
    };

    let mut cursor = 8usize + header_len;
    let mut events = Vec::new();
    let mut parsed_tracks = 0usize;
    let mut order: u32 = 0;
    let mut eot_tick: u64 = 0;
    let mut seq_base_tick: u64 = 0;

    while cursor + 8 <= data.len() && parsed_tracks < MAX_MIDI_TRACKS {
        let chunk_id = &data[cursor..cursor + 4];
        let chunk_len = u32::from_be_bytes([
            data[cursor + 4],
            data[cursor + 5],
            data[cursor + 6],
            data[cursor + 7],
        ]) as usize;
        let chunk_start = cursor + 8;
        let chunk_end = chunk_start
            .checked_add(chunk_len)
            .ok_or_else(|| "MIDI chunk length overflow".to_string())?;
        if chunk_end > data.len() {
            return Err(format!(
                "truncated MIDI chunk (expected {chunk_len} bytes, only {} available)",
                data.len().saturating_sub(chunk_start)
            ));
        }
        cursor = chunk_end;

        if chunk_id != b"MTrk" {
            continue;
        }
        parsed_tracks += 1;

        let mut pos = chunk_start;
        let mut tick = if format == 2 { seq_base_tick } else { 0 };
        let mut running_status: u8 = 0;

        while pos < chunk_end {
            let delta = read_vlq(data, &mut pos, chunk_end)?;
            tick = tick.saturating_add(u64::from(delta));

            if pos >= chunk_end {
                return Err("unexpected EOF reading MIDI event status".to_string());
            }
            let first = data[pos];
            let status = if first >= 0x80 {
                pos += 1;
                if first < 0xF0 {
                    running_status = first;
                } else if first < 0xF8 {
                    // System common / SysEx / Meta clears running status per SMF spec.
                    running_status = 0;
                }
                first
            } else {
                if running_status == 0 {
                    return Err("MIDI data byte encountered without active running status".to_string());
                }
                running_status
            };

            if status == 0xFF {
                if pos >= chunk_end {
                    return Err("unexpected EOF in MIDI meta event type".to_string());
                }
                let meta_type = data[pos];
                pos += 1;
                let meta_len = read_vlq(data, &mut pos, chunk_end)? as usize;
                let meta_end = pos
                    .checked_add(meta_len)
                    .filter(|&e| e <= chunk_end)
                    .ok_or_else(|| "truncated MIDI meta event payload".to_string())?;
                if meta_type == 0x51 && meta_len == 3 {
                    let us = (u32::from(data[pos]) << 16)
                        | (u32::from(data[pos + 1]) << 8)
                        | u32::from(data[pos + 2]);
                    if us > 0 && events.len() < MAX_MIDI_EVENTS {
                        let kind = MidiEventKind::Tempo(us.clamp(10_000, 10_000_000));
                        events.push(RawMidiEvent {
                            tick,
                            priority: kind.sort_priority(),
                            order,
                            kind,
                        });
                        order = order.wrapping_add(1);
                    }
                } else if meta_type == 0x2F {
                    eot_tick = eot_tick.max(tick);
                    break;
                }
                pos = meta_end;
                continue;
            }

            if status == 0xF0 || status == 0xF7 {
                let sysex_len = read_vlq(data, &mut pos, chunk_end)? as usize;
                let sysex_end = pos
                    .checked_add(sysex_len)
                    .filter(|&e| e <= chunk_end)
                    .ok_or_else(|| "truncated MIDI SysEx payload".to_string())?;
                pos = sysex_end;
                continue;
            }

            if status >= 0xF0 {
                let skip = match status {
                    0xF1 | 0xF3 => 1usize,
                    0xF2 => 2usize,
                    _ => 0usize,
                };
                if pos + skip > chunk_end {
                    return Err("truncated MIDI system message".to_string());
                }
                pos += skip;
                continue;
            }

            let hi = status & 0xF0;
            let ch = status & 0x0F;
            let data_bytes = if matches!(hi, 0xC0 | 0xD0) { 1usize } else { 2usize };
            if pos + data_bytes > chunk_end {
                return Err("truncated MIDI channel event data".to_string());
            }
            let d1 = data[pos] & 0x7F;
            let d2 = if data_bytes == 2 {
                data[pos + 1] & 0x7F
            } else {
                0
            };
            pos += data_bytes;

            let maybe_kind = match hi {
                0x80 => Some(MidiEventKind::NoteOff { ch, note: d1 }),
                0x90 => {
                    if d2 == 0 {
                        Some(MidiEventKind::NoteOff { ch, note: d1 })
                    } else {
                        Some(MidiEventKind::NoteOn {
                            ch,
                            note: d1,
                            velocity: d2,
                        })
                    }
                }
                0xB0 => Some(MidiEventKind::ControlChange {
                    ch,
                    controller: d1,
                    value: d2,
                }),
                0xC0 => Some(MidiEventKind::ProgramChange { ch, program: d1 }),
                0xE0 => {
                    let raw14 = (i16::from(d2) << 7) | i16::from(d1);
                    Some(MidiEventKind::PitchBend {
                        ch,
                        value: raw14 - 8192,
                    })
                }
                _ => None, // 0xA0 poly aftertouch, 0xD0 channel pressure
            };

            if let Some(kind) = maybe_kind {
                if events.len() < MAX_MIDI_EVENTS {
                    events.push(RawMidiEvent {
                        tick,
                        priority: kind.sort_priority(),
                        order,
                        kind,
                    });
                    order = order.wrapping_add(1);
                }
            }
        }

        eot_tick = eot_tick.max(tick);
        if format == 2 {
            seq_base_tick = tick;
        }
    }

    if parsed_tracks == 0 {
        return Err("MIDI file contains no MTrk chunks".to_string());
    }

    events.sort_unstable_by_key(|e| (e.tick, e.priority, e.order));
    Ok(ParsedMidi {
        division,
        events,
        eot_tick,
    })
}

/// Fast header + event scan that estimates the musical duration (in seconds) of a Standard
/// MIDI File without synthesizing any audio samples (< 1 ms, negligible allocation).
///
/// Applies the same `MAX_PRESERVED_EOT_TAIL_SECS` trimming and `MAX_MIDI_DURATION_SECS` cap
/// as [`decode_midi_pcm`], returning `None` for invalid, truncated, or noteless files.
pub fn estimate_midi_duration_secs(bytes: &[u8]) -> Option<f32> {
    let data = unwrap_midi_slice(bytes)?;
    let header_len = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let format = u16::from_be_bytes([data[8], data[9]]);
    if format > 2 {
        return None;
    }
    let declared_tracks = u16::from_be_bytes([data[10], data[11]]) as usize;
    if declared_tracks == 0 {
        return None;
    }
    let raw_div = u16::from_be_bytes([data[12], data[13]]);
    let division = if (raw_div & 0x8000) == 0 {
        if raw_div == 0 {
            return None;
        }
        TimeDivision::TicksPerQuarter(f64::from(raw_div))
    } else {
        let neg_fps = (raw_div >> 8) as i8;
        let fps = match -i32::from(neg_fps) {
            29 => 29.97,
            n if n > 0 => f64::from(n),
            _ => 25.0,
        };
        let tpf = f64::from((raw_div & 0x00FF).max(1));
        TimeDivision::SmpteTicksPerSec(fps * tpf)
    };

    let mut cursor = 8usize + header_len;
    let mut parsed_tracks = 0usize;
    let mut event_count = 0usize;
    let mut tempos: Vec<(u64, u32, u32)> = Vec::new();
    let mut has_any_note = false;
    let mut last_musical_tick: u64 = 0;
    let mut eot_tick: u64 = 0;
    let mut seq_base_tick: u64 = 0;

    while cursor + 8 <= data.len() && parsed_tracks < MAX_MIDI_TRACKS {
        let chunk_id = &data[cursor..cursor + 4];
        let chunk_len = u32::from_be_bytes([
            data[cursor + 4],
            data[cursor + 5],
            data[cursor + 6],
            data[cursor + 7],
        ]) as usize;
        let chunk_start = cursor + 8;
        let chunk_end = chunk_start.checked_add(chunk_len)?;
        if chunk_end > data.len() {
            return None;
        }
        cursor = chunk_end;

        if chunk_id != b"MTrk" {
            continue;
        }
        parsed_tracks += 1;

        let mut pos = chunk_start;
        let mut tick = if format == 2 { seq_base_tick } else { 0 };
        let mut running_status: u8 = 0;

        while pos < chunk_end {
            let delta = read_vlq(data, &mut pos, chunk_end).ok()?;
            tick = tick.saturating_add(u64::from(delta));
            if pos >= chunk_end {
                return None;
            }
            let first = data[pos];
            let status = if first >= 0x80 {
                pos += 1;
                if first < 0xF0 {
                    running_status = first;
                } else if first < 0xF8 {
                    running_status = 0;
                }
                first
            } else {
                if running_status == 0 {
                    return None;
                }
                running_status
            };

            if status == 0xFF {
                if pos >= chunk_end {
                    return None;
                }
                let meta_type = data[pos];
                pos += 1;
                let meta_len = read_vlq(data, &mut pos, chunk_end).ok()? as usize;
                let meta_end = pos.checked_add(meta_len).filter(|&e| e <= chunk_end)?;
                if meta_type == 0x51 && meta_len == 3 {
                    let us = (u32::from(data[pos]) << 16)
                        | (u32::from(data[pos + 1]) << 8)
                        | u32::from(data[pos + 2]);
                    if us > 0 && event_count < MAX_MIDI_EVENTS {
                        tempos.push((tick, event_count as u32, us.clamp(10_000, 10_000_000)));
                        event_count += 1;
                    }
                } else if meta_type == 0x2F {
                    eot_tick = eot_tick.max(tick);
                    break;
                }
                pos = meta_end;
                continue;
            }

            if status == 0xF0 || status == 0xF7 {
                let sysex_len = read_vlq(data, &mut pos, chunk_end).ok()? as usize;
                pos = pos.checked_add(sysex_len).filter(|&e| e <= chunk_end)?;
                continue;
            }

            if status >= 0xF0 {
                let skip = match status {
                    0xF1 | 0xF3 => 1usize,
                    0xF2 => 2usize,
                    _ => 0usize,
                };
                if pos + skip > chunk_end {
                    return None;
                }
                pos += skip;
                continue;
            }

            let hi = status & 0xF0;
            let data_bytes = if matches!(hi, 0xC0 | 0xD0) { 1usize } else { 2usize };
            if pos + data_bytes > chunk_end {
                return None;
            }
            let d1 = data[pos] & 0x7F;
            let d2 = if data_bytes == 2 {
                data[pos + 1] & 0x7F
            } else {
                0
            };
            pos += data_bytes;

            if event_count < MAX_MIDI_EVENTS {
                match hi {
                    0x80 => {
                        last_musical_tick = last_musical_tick.max(tick);
                        event_count += 1;
                    }
                    0x90 => {
                        if d2 > 0 {
                            has_any_note = true;
                        }
                        last_musical_tick = last_musical_tick.max(tick);
                        event_count += 1;
                    }
                    0xB0 => {
                        if matches!(d1, 64 | 120 | 123) {
                            last_musical_tick = last_musical_tick.max(tick);
                        }
                        event_count += 1;
                    }
                    0xC0 | 0xE0 => {
                        event_count += 1;
                    }
                    _ => {}
                }
            }
        }

        eot_tick = eot_tick.max(tick);
        if format == 2 {
            seq_base_tick = tick;
        }
    }

    if parsed_tracks == 0 || !has_any_note {
        return None;
    }

    tempos.sort_unstable_by_key(|&(t, ord, _)| (t, ord));
    let ticks_to_secs = |dt: u64, tempo_us: f64| -> f64 {
        match division {
            TimeDivision::TicksPerQuarter(tpqn) => (dt as f64) * tempo_us / (1_000_000.0 * tpqn),
            TimeDivision::SmpteTicksPerSec(tps) => (dt as f64) / tps,
        }
    };

    let tick_to_secs = |target_tick: u64| -> f64 {
        let mut cur_tick = 0u64;
        let mut cur_tempo_us = 500_000.0_f64;
        let mut secs = 0.0_f64;
        for &(t, _, us) in &tempos {
            if t >= target_tick {
                break;
            }
            secs += ticks_to_secs(t.saturating_sub(cur_tick), cur_tempo_us);
            cur_tick = t;
            cur_tempo_us = f64::from(us);
            if secs >= MAX_MIDI_DURATION_SECS {
                return MAX_MIDI_DURATION_SECS;
            }
        }
        secs += ticks_to_secs(target_tick.saturating_sub(cur_tick), cur_tempo_us);
        secs.min(MAX_MIDI_DURATION_SECS)
    };

    let last_musical_secs = tick_to_secs(last_musical_tick);
    let eot_secs = tick_to_secs(eot_tick);
    let end_secs = if eot_secs > last_musical_secs
        && eot_secs - last_musical_secs <= MAX_PRESERVED_EOT_TAIL_SECS
    {
        eot_secs
    } else {
        last_musical_secs
    };
    Some(end_secs.clamp(0.0, MAX_MIDI_DURATION_SECS) as f32)
}

// ── General MIDI Timbre Bank ─────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct GmPatch {
    /// Relative amplitudes of integer harmonics 1..=8 (unused when `inharmonic_count > 0`).
    harmonics: [f32; 8],
    /// Optional inharmonic `(frequency_ratio, amplitude)` partials for bells/bars.
    inharmonic: [(f32, f32); 4],
    inharmonic_count: usize,
    /// Attack ramp time (seconds).
    attack: f32,
    /// Decay time from peak 1.0 down to `sustain` (seconds).
    decay: f32,
    /// Sustain amplitude level (0..1).
    sustain: f32,
    /// Release tail duration to `-80 dB` after NoteOff (seconds).
    release: f32,
    /// Natural exponential decay rate while key is held (`1/s`; 0 for sustained wind/bowed/organ).
    hold_decay: f32,
    /// Extra decay rate applied per upper harmonic (`1/s`), creating natural brightness decay.
    bright_decay: f32,
    /// Optional brass-like brightness bloom time on attack (seconds).
    bright_attack: f32,
    /// Vibrato frequency (Hz), depth (cents), and onset delay (seconds).
    vib_rate: f32,
    vib_cents: f32,
    vib_delay: f32,
    /// Subtle filtered breath/bow/mallet noise level & decay (`0.0` decay = sustained breath/bow).
    noise_level: f32,
    noise_decay: f32,
    /// Optional detuned second voice (cents) + mix ratio for musette accordion / lush strings / pads.
    detune_cents: f32,
    detune_mix: f32,
    /// Extra warmth saturation drive (0 = clean, >0 = gentle overdrive).
    drive: f32,
}

impl GmPatch {
    fn harmonic_rms_norm(&self) -> f32 {
        let sum_sq: f32 = if self.inharmonic_count > 0 {
            self.inharmonic[..self.inharmonic_count]
                .iter()
                .map(|(_, a)| a * a)
                .sum()
        } else {
            self.harmonics.iter().map(|a| a * a).sum()
        };
        if sum_sq > 1e-6 {
            1.0 / sum_sq.sqrt()
        } else {
            1.0
        }
    }
}

fn patch_for_program(program: u8) -> GmPatch {
    match program {
        // 0..7: Piano family
        4 | 5 => GmPatch {
            // Electric Piano: warm Rhodes/FM bell-like softness
            harmonics: [1.0, 0.36, 0.14, 0.08, 0.03, 0.015, 0.0, 0.0],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.004,
            decay: 0.38,
            sustain: 0.35,
            release: 0.30,
            hold_decay: 0.85,
            bright_decay: 3.0,
            bright_attack: 0.0,
            vib_rate: 4.5,
            vib_cents: 2.5,
            vib_delay: 0.12,
            noise_level: 0.015,
            noise_decay: 0.012,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        6 => GmPatch {
            // Harpsichord: crisp bright plucked strings
            harmonics: [1.0, 0.72, 0.56, 0.42, 0.30, 0.22, 0.14, 0.09],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.002,
            decay: 0.22,
            sustain: 0.30,
            release: 0.14,
            hold_decay: 1.6,
            bright_decay: 1.8,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.04,
            noise_decay: 0.010,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        0..=7 => GmPatch {
            // Acoustic / Bright / Grand Piano
            harmonics: [1.0, 0.54, 0.29, 0.17, 0.10, 0.055, 0.028, 0.014],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.004,
            decay: 0.35,
            sustain: 0.45,
            release: 0.28,
            hold_decay: 0.80,
            bright_decay: 2.3,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.025,
            noise_decay: 0.014,
            detune_cents: 1.5,
            detune_mix: 0.18,
            drive: 0.0,
        },

        // 8..15: Chromatic Percussion (Glockenspiel GM 9, Xylophone GM 13, Vibraphone GM 11, etc.)
        9 | 10 | 14 => GmPatch {
            // Glockenspiel (GM 9) / Music Box / Tubular Bells: true steel-bar inharmonic modes
            harmonics: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            inharmonic: [(1.0, 1.0), (2.756, 0.44), (5.404, 0.18), (8.93, 0.06)],
            inharmonic_count: 4,
            attack: 0.002,
            decay: 0.28,
            sustain: 0.22,
            release: 0.42,
            hold_decay: 2.8,
            bright_decay: 4.5,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.045,
            noise_decay: 0.006,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        13 => GmPatch {
            // Xylophone (GM 13): rosewood bar tuned to 12th (3.0x overtone) + woody mallet click
            harmonics: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            inharmonic: [(1.0, 1.0), (3.0, 0.50), (6.0, 0.16), (2.0, 0.08)],
            inharmonic_count: 4,
            attack: 0.002,
            decay: 0.16,
            sustain: 0.15,
            release: 0.22,
            hold_decay: 4.8,
            bright_decay: 6.5,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.075,
            noise_decay: 0.008,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        8..=15 => GmPatch {
            // Celesta / Vibraphone / Marimba / Dulcimer
            harmonics: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            inharmonic: [(1.0, 1.0), (3.98, 0.28), (9.0, 0.08), (2.0, 0.10)],
            inharmonic_count: 4,
            attack: 0.003,
            decay: 0.25,
            sustain: 0.25,
            release: 0.34,
            hold_decay: 2.4,
            bright_decay: 4.2,
            bright_attack: 0.0,
            vib_rate: if program == 11 { 5.2 } else { 0.0 },
            vib_cents: if program == 11 { 6.0 } else { 0.0 },
            vib_delay: 0.06,
            noise_level: 0.04,
            noise_decay: 0.010,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },

        // 16..23: Organ / Accordion / Harmonica
        21 | 23 => GmPatch {
            // Accordion (GM 21) & Tango Accordion (GM 23): warm twin-reed musette
            harmonics: [1.0, 0.72, 0.56, 0.38, 0.26, 0.18, 0.12, 0.07],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.024,
            decay: 0.10,
            sustain: 0.86,
            release: 0.16,
            hold_decay: 0.0,
            bright_decay: 0.25,
            bright_attack: 0.0,
            vib_rate: 4.8,
            vib_cents: 4.0,
            vib_delay: 0.12,
            noise_level: 0.022,
            noise_decay: 0.035,
            detune_cents: 5.5,
            detune_mix: 0.38,
            drive: 0.0,
        },
        22 => GmPatch {
            // Harmonica (GM 22): rich free-reed odd+even harmonics, gentle breath chiff, vibrato
            harmonics: [1.0, 0.68, 0.74, 0.32, 0.42, 0.18, 0.14, 0.07],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.022,
            decay: 0.08,
            sustain: 0.88,
            release: 0.15,
            hold_decay: 0.0,
            bright_decay: 0.35,
            bright_attack: 0.018,
            vib_rate: 5.4,
            vib_cents: 10.0,
            vib_delay: 0.09,
            noise_level: 0.032,
            noise_decay: 0.045,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        16..=20 => GmPatch {
            // Drawbar / Percussive / Rock / Church / Reed Organs
            harmonics: [1.0, 0.65, 0.45, 0.32, 0.18, 0.12, 0.08, 0.05],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.012,
            decay: 0.06,
            sustain: 0.92,
            release: 0.12,
            hold_decay: 0.0,
            bright_decay: 0.15,
            bright_attack: 0.0,
            vib_rate: 5.6,
            vib_cents: 4.0,
            vib_delay: 0.15,
            noise_level: 0.012,
            noise_decay: 0.015,
            detune_cents: 2.0,
            detune_mix: 0.22,
            drive: 0.0,
        },

        // 24..31: Guitar
        29 | 30 => GmPatch {
            // Overdriven / Distortion Guitar
            harmonics: [1.0, 0.65, 0.75, 0.45, 0.50, 0.30, 0.25, 0.16],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.005,
            decay: 0.22,
            sustain: 0.60,
            release: 0.18,
            hold_decay: 0.75,
            bright_decay: 1.5,
            bright_attack: 0.0,
            vib_rate: 5.2,
            vib_cents: 7.0,
            vib_delay: 0.15,
            noise_level: 0.03,
            noise_decay: 0.012,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 1.4,
        },
        24..=31 => GmPatch {
            // Nylon / Steel / Jazz / Clean Acoustic Guitar
            harmonics: [1.0, 0.66, 0.44, 0.27, 0.17, 0.10, 0.06, 0.03],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.004,
            decay: 0.30,
            sustain: 0.38,
            release: 0.22,
            hold_decay: 1.65,
            bright_decay: 3.4,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.035,
            noise_decay: 0.010,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },

        // 32..39: Bass
        32..=39 => GmPatch {
            harmonics: [1.0, 0.58, 0.30, 0.15, 0.07, 0.03, 0.015, 0.0],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.007,
            decay: 0.26,
            sustain: 0.52,
            release: 0.18,
            hold_decay: 1.15,
            bright_decay: 2.8,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.02,
            noise_decay: 0.010,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },

        // 40..55: Strings & Ensemble (Violin GM 40, Pizzicato GM 45, Harp GM 46, etc.)
        45 | 46 => GmPatch {
            // Pizzicato Strings / Orchestral Harp
            harmonics: [1.0, 0.58, 0.34, 0.18, 0.10, 0.05, 0.025, 0.01],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.004,
            decay: 0.25,
            sustain: 0.28,
            release: 0.26,
            hold_decay: 2.2,
            bright_decay: 3.8,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.03,
            noise_decay: 0.010,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        40..=44 => GmPatch {
            // Solo Bowed Strings: Violin (GM 40), Viola, Cello, Contrabass, Tremolo
            harmonics: [1.0, 0.70, 0.50, 0.36, 0.25, 0.17, 0.11, 0.07],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.052,
            decay: 0.12,
            sustain: 0.88,
            release: 0.22,
            hold_decay: 0.0,
            bright_decay: 0.20,
            bright_attack: 0.035,
            vib_rate: 5.6,
            vib_cents: 13.0,
            vib_delay: 0.10,
            noise_level: 0.024,
            noise_decay: 0.0,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        47 => GmPatch {
            // Timpani
            harmonics: [1.0, 0.45, 0.20, 0.08, 0.0, 0.0, 0.0, 0.0],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.005,
            decay: 0.35,
            sustain: 0.18,
            release: 0.30,
            hold_decay: 2.8,
            bright_decay: 4.5,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.05,
            noise_decay: 0.025,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        48..=55 => GmPatch {
            // String Ensemble / Choir / Synth Strings
            harmonics: [1.0, 0.64, 0.42, 0.28, 0.18, 0.11, 0.07, 0.04],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.11,
            decay: 0.18,
            sustain: 0.85,
            release: 0.34,
            hold_decay: 0.0,
            bright_decay: 0.15,
            bright_attack: 0.05,
            vib_rate: 5.0,
            vib_cents: 9.0,
            vib_delay: 0.14,
            noise_level: 0.015,
            noise_decay: 0.0,
            detune_cents: 6.5,
            detune_mix: 0.42,
            drive: 0.0,
        },

        // 56..63: Brass (Trumpet 56, Trombone 57, Tuba 58, French Horn 60, Brass Section 61)
        56..=63 => GmPatch {
            harmonics: [1.0, 0.86, 0.68, 0.48, 0.32, 0.20, 0.12, 0.06],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.036,
            decay: 0.12,
            sustain: 0.85,
            release: 0.17,
            hold_decay: 0.0,
            bright_decay: 0.35,
            bright_attack: 0.048,
            vib_rate: 4.6,
            vib_cents: 8.0,
            vib_delay: 0.14,
            noise_level: 0.022,
            noise_decay: 0.035,
            detune_cents: if program >= 61 { 4.5 } else { 0.0 },
            detune_mix: if program >= 61 { 0.30 } else { 0.0 },
            drive: 0.0,
        },

        // 64..71: Reed (Saxophone 64-67, Oboe 68, Bassoon 70, Clarinet 71)
        71 => GmPatch {
            // Clarinet: cylindrical bore, predominantly odd harmonics
            harmonics: [1.0, 0.10, 0.68, 0.08, 0.36, 0.05, 0.16, 0.03],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.026,
            decay: 0.10,
            sustain: 0.86,
            release: 0.14,
            hold_decay: 0.0,
            bright_decay: 0.25,
            bright_attack: 0.02,
            vib_rate: 5.0,
            vib_cents: 7.0,
            vib_delay: 0.12,
            noise_level: 0.028,
            noise_decay: 0.0,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
        64..=70 => GmPatch {
            // Soprano/Alto/Tenor/Baritone Saxophone (GM 64..67), Oboe, English Horn, Bassoon
            harmonics: [1.0, 0.82, 0.56, 0.34, 0.22, 0.13, 0.075, 0.04],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.028,
            decay: 0.10,
            sustain: 0.85,
            release: 0.15,
            hold_decay: 0.0,
            bright_decay: 0.30,
            bright_attack: 0.026,
            vib_rate: 5.2,
            vib_cents: 12.0,
            vib_delay: 0.10,
            noise_level: 0.030,
            noise_decay: 0.040,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },

        // 72..79: Pipe (Piccolo 72, Flute 73, Recorder 74, Pan Flute 75, Ocarina 79)
        72..=79 => GmPatch {
            harmonics: [1.0, 0.24, 0.14, 0.045, 0.02, 0.008, 0.0, 0.0],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.024,
            decay: 0.08,
            sustain: 0.88,
            release: 0.13,
            hold_decay: 0.0,
            bright_decay: 0.20,
            bright_attack: 0.015,
            vib_rate: 5.0,
            vib_cents: 5.5,
            vib_delay: 0.14,
            noise_level: 0.042,
            noise_decay: 0.0,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },

        // 80..87: Synth Lead
        80..=87 => GmPatch {
            harmonics: [1.0, 0.60, 0.48, 0.32, 0.22, 0.14, 0.09, 0.05],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.010,
            decay: 0.14,
            sustain: 0.82,
            release: 0.16,
            hold_decay: 0.0,
            bright_decay: 0.4,
            bright_attack: 0.0,
            vib_rate: 5.5,
            vib_cents: 6.0,
            vib_delay: 0.16,
            noise_level: 0.0,
            noise_decay: 0.0,
            detune_cents: 4.0,
            detune_mix: 0.28,
            drive: 0.0,
        },

        // 88..95: Synth Pad
        88..=95 => GmPatch {
            harmonics: [1.0, 0.45, 0.26, 0.14, 0.07, 0.03, 0.015, 0.0],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.14,
            decay: 0.22,
            sustain: 0.80,
            release: 0.42,
            hold_decay: 0.0,
            bright_decay: 0.25,
            bright_attack: 0.06,
            vib_rate: 4.2,
            vib_cents: 7.0,
            vib_delay: 0.18,
            noise_level: 0.012,
            noise_decay: 0.0,
            detune_cents: 8.0,
            detune_mix: 0.45,
            drive: 0.0,
        },

        // 96..103: Synth Effects
        96..=103 => GmPatch {
            harmonics: [1.0, 0.38, 0.24, 0.18, 0.10, 0.05, 0.02, 0.0],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.028,
            decay: 0.30,
            sustain: 0.55,
            release: 0.35,
            hold_decay: 0.7,
            bright_decay: 1.4,
            bright_attack: 0.0,
            vib_rate: 4.8,
            vib_cents: 10.0,
            vib_delay: 0.10,
            noise_level: 0.02,
            noise_decay: 0.06,
            detune_cents: 6.0,
            detune_mix: 0.35,
            drive: 0.0,
        },

        // 104..111: Ethnic Plucked (Sitar, Banjo, Shamisen, Koto, Kalimba, Bagpipe, Fiddle)
        104..=111 => GmPatch {
            harmonics: [1.0, 0.74, 0.58, 0.42, 0.28, 0.18, 0.10, 0.05],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.004,
            decay: 0.24,
            sustain: 0.32,
            release: 0.22,
            hold_decay: 2.1,
            bright_decay: 2.8,
            bright_attack: 0.0,
            vib_rate: 5.0,
            vib_cents: 5.0,
            vib_delay: 0.10,
            noise_level: 0.04,
            noise_decay: 0.012,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },

        // 112..127: Percussive & Sound Effects
        _ => GmPatch {
            harmonics: [1.0, 0.42, 0.24, 0.12, 0.05, 0.0, 0.0, 0.0],
            inharmonic: [(0.0, 0.0); 4],
            inharmonic_count: 0,
            attack: 0.003,
            decay: 0.20,
            sustain: 0.18,
            release: 0.20,
            hold_decay: 3.8,
            bright_decay: 5.0,
            bright_attack: 0.0,
            vib_rate: 0.0,
            vib_cents: 0.0,
            vib_delay: 0.0,
            noise_level: 0.05,
            noise_decay: 0.02,
            detune_cents: 0.0,
            detune_mix: 0.0,
            drive: 0.0,
        },
    }
}

// ── Polyphonic Synthesizer Engine ────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct ChannelState {
    program: u8,
    volume: u8,
    expression: u8,
    pan: u8,
    modulation: u8,
    sustain: bool,
    pitch_bend: f32, // -1.0..=+1.0
    bend_range: f32, // semitones
    rpn_msb: u8,
    rpn_lsb: u8,
    /// Precomputed `gain() * cos(pan_angle)` and `gain() * sin(pan_angle)`.
    gain_l: f32,
    gain_r: f32,
}

impl Default for ChannelState {
    fn default() -> Self {
        let mut s = Self {
            program: 0,
            volume: 100,
            expression: 127,
            pan: 64,
            modulation: 0,
            sustain: false,
            pitch_bend: 0.0,
            bend_range: 2.0,
            rpn_msb: 127,
            rpn_lsb: 127,
            gain_l: 0.0,
            gain_r: 0.0,
        };
        s.recompute_gains();
        s
    }
}

impl ChannelState {
    #[inline]
    fn recompute_gains(&mut self) {
        let gain = (f32::from(self.volume) / 127.0) * (f32::from(self.expression) / 127.0);
        let norm = if self.pan <= 64 {
            f32::from(self.pan) / 128.0
        } else {
            0.5 + f32::from(self.pan - 64) / 126.0
        }
        .clamp(0.0, 1.0);
        let (pr, pl) = (norm * FRAC_PI_2).sin_cos();
        self.gain_l = gain * pl;
        self.gain_r = gain * pr;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvStage {
    Attack,
    Decay,
    Sustain,
    Release,
}

#[derive(Debug, Clone, Copy)]
enum DrumKind {
    Kick,
    Snare,
    ClosedHat,
    OpenHat,
    Cymbal,
    Tom(f32),
    Ping(f32),
}

fn drum_for_note(note: u8) -> DrumKind {
    match note {
        35 | 36 => DrumKind::Kick,
        37 | 38 | 39 | 40 => DrumKind::Snare,
        42 | 44 => DrumKind::ClosedHat,
        46 => DrumKind::OpenHat,
        49 | 51 | 52 | 55 | 57 | 59 => DrumKind::Cymbal,
        41 => DrumKind::Tom(85.0),
        43 => DrumKind::Tom(100.0),
        45 => DrumKind::Tom(120.0),
        47 => DrumKind::Tom(145.0),
        48 => DrumKind::Tom(175.0),
        50 => DrumKind::Tom(210.0),
        60..=66 => DrumKind::Tom(160.0 + f32::from(note - 60) * 28.0),
        _ => {
            let hz = 440.0 * 2.0_f32.powf((f32::from(note) - 69.0) / 12.0);
            DrumKind::Ping(hz.clamp(220.0, 4_000.0))
        }
    }
}

#[derive(Debug, Clone)]
struct Voice {
    ch: u8,
    note: u8,
    vel_gain: f32,
    patch: GmPatch,
    norm: f32,
    drum: Option<DrumKind>,

    stage: EnvStage,
    sustained: bool,
    env: f32,
    attack_step: f32,
    decay_step: f32,
    release_mul: f32,
    hold_decay_mul: f32,
    bright_decay_val: f32,
    bright_decay_mul: f32,
    noise_env: f32,
    noise_decay_mul: f32,
    drum_pitch_env: f32,
    drum_pitch_mul: f32,
    drum_body_env: f32,
    drum_body_mul: f32,
    age_secs: f32,

    phase: f32,
    phase2: f32,
    inharmonic_phases: [f32; 4],
    base_freq_hz: f32,
    base_phase_inc: f32,
    base_phase2_inc: f32,
    detune_ratio: f32,
    pitch_modulated: bool,
    freq_hz: f32,
    phase_inc: f32,
    phase2_inc: f32,
    noise_lp: f32,
    noise_hp_prev: f32,

    alive: bool,
}

impl Voice {
    fn new_melodic(ch: u8, note: u8, velocity: u8, patch: GmPatch, sr: f32) -> Self {
        let base_freq_hz = (440.0 * 2.0_f32.powf((f32::from(note) - 69.0) / 12.0))
            .clamp(16.0, sr * 0.46);
        let vel_gain = (f32::from(velocity) / 127.0).powf(1.25);
        let dt = 1.0 / sr;
        let attack_step = dt / patch.attack.max(0.002);
        let decay_step = (1.0 - patch.sustain) * (dt / patch.decay.max(0.005));
        let release_samples = (patch.release * sr).max(1.0);
        let release_mul = SILENCE_THRESHOLD.powf(1.0 / release_samples);
        let hold_decay_mul = if patch.hold_decay > 0.0 {
            (-patch.hold_decay / sr).exp()
        } else {
            1.0
        };
        let bright_decay_mul = if patch.bright_decay > 0.0 {
            (-patch.bright_decay / sr).exp()
        } else {
            1.0
        };
        let noise_decay_mul = if patch.noise_decay > 0.0 {
            (-1.0 / (patch.noise_decay * sr)).exp()
        } else {
            1.0
        };
        let norm = patch.harmonic_rms_norm();
        let detune_ratio = if patch.detune_mix > 0.0 {
            2.0_f32.powf(patch.detune_cents / 1200.0)
        } else {
            1.0
        };
        let base_phase_inc = TAU * base_freq_hz / sr;
        let base_phase2_inc = TAU * (base_freq_hz * detune_ratio).min(sr * 0.46) / sr;
        Self {
            ch,
            note,
            vel_gain,
            patch,
            norm,
            drum: None,
            stage: EnvStage::Attack,
            sustained: false,
            env: 0.0,
            attack_step,
            decay_step,
            release_mul,
            hold_decay_mul,
            bright_decay_val: 1.0,
            bright_decay_mul,
            noise_env: 1.0,
            noise_decay_mul,
            drum_pitch_env: 1.0,
            drum_pitch_mul: 1.0,
            drum_body_env: 1.0,
            drum_body_mul: 1.0,
            age_secs: 0.0,
            phase: 0.0,
            phase2: 0.0,
            inharmonic_phases: [0.0; 4],
            base_freq_hz,
            base_phase_inc,
            base_phase2_inc,
            detune_ratio,
            pitch_modulated: false,
            freq_hz: base_freq_hz,
            phase_inc: base_phase_inc,
            phase2_inc: base_phase2_inc,
            noise_lp: 0.0,
            noise_hp_prev: 0.0,
            alive: true,
        }
    }

    fn new_drum(ch: u8, note: u8, velocity: u8, sr: f32) -> Self {
        let kind = drum_for_note(note);
        let dur = match kind {
            DrumKind::Kick => 0.24,
            DrumKind::Snare => 0.19,
            DrumKind::ClosedHat => 0.065,
            DrumKind::OpenHat => 0.34,
            DrumKind::Cymbal => 0.65,
            DrumKind::Tom(_) => 0.22,
            DrumKind::Ping(_) => 0.16,
        };
        let (drum_pitch_mul, drum_body_mul) = match kind {
            DrumKind::Kick => ((-28.0 / sr).exp(), 1.0),
            DrumKind::Snare => ((-40.0 / sr).exp(), (-22.0 / sr).exp()),
            DrumKind::Tom(_) => ((-18.0 / sr).exp(), 1.0),
            _ => (1.0, 1.0),
        };
        let vel_gain = (f32::from(velocity) / 127.0).powf(1.2);
        let release_mul = SILENCE_THRESHOLD.powf(1.0 / (dur * sr).max(1.0));
        Self {
            ch,
            note,
            vel_gain,
            patch: patch_for_program(0),
            norm: 1.0,
            drum: Some(kind),
            stage: EnvStage::Release,
            sustained: false,
            env: 1.0,
            attack_step: 0.0,
            decay_step: 0.0,
            release_mul,
            hold_decay_mul: 1.0,
            bright_decay_val: 1.0,
            bright_decay_mul: 1.0,
            noise_env: 1.0,
            noise_decay_mul: 1.0,
            drum_pitch_env: 1.0,
            drum_pitch_mul,
            drum_body_env: 1.0,
            drum_body_mul,
            age_secs: 0.0,
            phase: 0.0,
            phase2: 0.0,
            inharmonic_phases: [0.0; 4],
            base_freq_hz: 150.0,
            base_phase_inc: 0.0,
            base_phase2_inc: 0.0,
            detune_ratio: 1.0,
            pitch_modulated: false,
            freq_hz: 150.0,
            phase_inc: 0.0,
            phase2_inc: 0.0,
            noise_lp: 0.0,
            noise_hp_prev: 0.0,
            alive: true,
        }
    }

    fn start_release(&mut self, fast_secs: Option<f32>, sr: f32) {
        if self.drum.is_some() {
            return;
        }
        self.sustained = false;
        self.stage = EnvStage::Release;
        if let Some(secs) = fast_secs {
            let samples = (secs * sr).max(1.0);
            self.release_mul = SILENCE_THRESHOLD.powf(1.0 / samples);
        }
    }

    fn update_pitch(&mut self, channel: &ChannelState, sr: f32) {
        if self.drum.is_some() {
            return;
        }
        let bend_st = channel.pitch_bend * channel.bend_range;
        let vib_depth = self.patch.vib_cents + (f32::from(channel.modulation) / 127.0) * 35.0;
        let vib_cents = if vib_depth > 0.0 && self.age_secs > self.patch.vib_delay {
            let ramp = ((self.age_secs - self.patch.vib_delay) / 0.14).clamp(0.0, 1.0);
            let rate = if self.patch.vib_rate > 0.0 {
                self.patch.vib_rate
            } else {
                5.2
            };
            (TAU * rate * self.age_secs).sin() * vib_depth * ramp
        } else {
            0.0
        };
        if bend_st == 0.0 && vib_cents == 0.0 {
            if self.pitch_modulated {
                self.freq_hz = self.base_freq_hz;
                self.phase_inc = self.base_phase_inc;
                self.phase2_inc = self.base_phase2_inc;
                self.pitch_modulated = false;
            }
            return;
        }
        let semitones = (f32::from(self.note) - 69.0) + bend_st + vib_cents / 100.0;
        self.freq_hz = (440.0 * 2.0_f32.powf(semitones / 12.0)).clamp(16.0, sr * 0.46);
        self.phase_inc = TAU * self.freq_hz / sr;
        if self.patch.detune_mix > 0.0 {
            self.phase2_inc = TAU * (self.freq_hz * self.detune_ratio).min(sr * 0.46) / sr;
        }
        self.pitch_modulated = true;
    }

    #[inline]
    fn wrap_phase(p: f32) -> f32 {
        if p >= TAU { p - TAU } else { p }
    }

    #[inline]
    fn sample_drum(&mut self, dt: f32, sr: f32, noise: f32) -> f32 {
        let Some(kind) = self.drum else {
            return 0.0;
        };
        let t = self.age_secs;
        self.age_secs += dt;
        self.env *= self.release_mul;
        if self.env < SILENCE_THRESHOLD {
            self.alive = false;
            return 0.0;
        }

        // High-pass noise for metallic hats/snare sizzle
        let hp_noise = noise - self.noise_hp_prev;
        self.noise_hp_prev = noise * 0.85;
        let tau_over_sr = TAU / sr;

        let raw = match kind {
            DrumKind::Kick => {
                let f = 48.0 + 120.0 * self.drum_pitch_env;
                self.drum_pitch_env *= self.drum_pitch_mul;
                self.phase = Self::wrap_phase(self.phase + f * tau_over_sr);
                let click = if t < 0.006 { noise * 0.25 } else { 0.0 };
                (self.phase.sin() * 1.15 + click) * self.env
            }
            DrumKind::Snare => {
                let f = 185.0 + 45.0 * self.drum_pitch_env;
                self.drum_pitch_env *= self.drum_pitch_mul;
                self.phase = Self::wrap_phase(self.phase + f * tau_over_sr);
                let body = self.phase.sin() * self.drum_body_env * 0.65;
                self.drum_body_env *= self.drum_body_mul;
                let wires = hp_noise * 0.55 * self.env;
                body + wires
            }
            DrumKind::ClosedHat => hp_noise * 0.45 * self.env,
            DrumKind::OpenHat => {
                self.phase = Self::wrap_phase(self.phase + 6_100.0 * tau_over_sr);
                (hp_noise * 0.38 + self.phase.sin() * 0.10) * self.env
            }
            DrumKind::Cymbal => {
                self.phase = Self::wrap_phase(self.phase + 5_200.0 * tau_over_sr);
                self.phase2 = Self::wrap_phase(self.phase2 + 7_830.0 * tau_over_sr);
                (hp_noise * 0.34 + (self.phase.sin() + self.phase2.sin()) * 0.08) * self.env
            }
            DrumKind::Tom(base_hz) => {
                let f = base_hz * (0.78 + 0.52 * self.drum_pitch_env);
                self.drum_pitch_env *= self.drum_pitch_mul;
                self.phase = Self::wrap_phase(self.phase + f * tau_over_sr);
                self.phase.sin() * self.env
            }
            DrumKind::Ping(hz) => {
                self.phase = Self::wrap_phase(self.phase + hz * tau_over_sr);
                self.phase2 = Self::wrap_phase(self.phase2 + (hz * 1.503).min(sr * 0.45) * tau_over_sr);
                (self.phase.sin() * 0.7 + self.phase2.sin() * 0.3) * self.env
            }
        };
        raw * self.vel_gain
    }

    #[inline]
    fn sample_melodic(&mut self, dt: f32, sr: f32, nyquist_limit: f32, noise: f32) -> f32 {
        // Advance ADSR envelope
        match self.stage {
            EnvStage::Attack => {
                self.env += self.attack_step;
                if self.env >= 1.0 {
                    self.env = 1.0;
                    self.stage = EnvStage::Decay;
                }
            }
            EnvStage::Decay => {
                self.env -= self.decay_step;
                if self.env <= self.patch.sustain {
                    self.env = self.patch.sustain;
                    self.stage = EnvStage::Sustain;
                }
                self.env *= self.hold_decay_mul;
            }
            EnvStage::Sustain => {
                self.env *= self.hold_decay_mul;
                if self.env < SILENCE_THRESHOLD {
                    self.alive = false;
                    return 0.0;
                }
            }
            EnvStage::Release => {
                self.env *= self.release_mul;
                if self.env < SILENCE_THRESHOLD {
                    self.alive = false;
                    return 0.0;
                }
            }
        }

        let t = self.age_secs;
        self.age_secs += dt;

        // Brightness envelope (smooth rolloff of upper harmonics over time + brass bloom)
        let bright_env = if self.patch.bright_attack > 0.0 && t < self.patch.bright_attack {
            0.35 + 0.65 * (t / self.patch.bright_attack)
        } else {
            1.0
        };
        let bright_decay_step = self.bright_decay_val;
        self.bright_decay_val *= self.bright_decay_mul;

        // Synthesize band-limited additive waveform
        let mut sig = 0.0f32;
        if self.patch.inharmonic_count > 0 {
            let tau_over_sr = TAU / sr;
            let mut b_pow = 1.0f32;
            for i in 0..self.patch.inharmonic_count {
                let (ratio, amp) = self.patch.inharmonic[i];
                let pf = self.freq_hz * ratio;
                if pf < nyquist_limit {
                    let p = Self::wrap_phase(self.inharmonic_phases[i] + pf * tau_over_sr);
                    self.inharmonic_phases[i] = p;
                    let aa = ((nyquist_limit - pf) / (nyquist_limit * 0.12)).clamp(0.0, 1.0);
                    sig += p.sin() * amp * b_pow * aa;
                }
                b_pow *= bright_decay_step;
            }
        } else {
            self.phase = Self::wrap_phase(self.phase + self.phase_inc);
            // Exact Chebyshev recurrence: s_k = 2 * cos(p) * s_{k-1} - s_{k-2}
            let (s1, c1) = self.phase.sin_cos();
            let two_c1 = 2.0 * c1;
            let mut s_prev2 = 0.0f32;
            let mut s_prev1 = s1;
            let mut b_pow = 1.0f32;

            for (idx, &amp) in self.patch.harmonics.iter().enumerate() {
                let k = (idx + 1) as f32;
                let s_k = if idx == 0 {
                    s1
                } else {
                    let next = two_c1 * s_prev1 - s_prev2;
                    s_prev2 = s_prev1;
                    s_prev1 = next;
                    next
                };
                if amp <= 0.0 {
                    b_pow *= bright_decay_step;
                    continue;
                }
                let hf = self.freq_hz * k;
                if hf >= nyquist_limit {
                    break;
                }
                let aa = ((nyquist_limit - hf) / (nyquist_limit * 0.12)).clamp(0.0, 1.0);
                let h_gain = if idx == 0 {
                    amp
                } else {
                    amp * b_pow * bright_env
                };
                sig += s_k * h_gain * aa;
                b_pow *= bright_decay_step;
            }

            // Optional detuned second voice (musette accordion, string ensemble, synth pad)
            if self.patch.detune_mix > 0.0 {
                self.phase2 = Self::wrap_phase(self.phase2 + self.phase2_inc);
                let (d1, dc1) = self.phase2.sin_cos();
                let d2 = 2.0 * dc1 * d1;
                let d3 = 2.0 * dc1 * d2 - d1;
                let mut detuned = d1 * self.patch.harmonics[0];
                if self.freq_hz * 2.0 < nyquist_limit {
                    detuned += d2 * self.patch.harmonics[1] * bright_decay_step;
                }
                if self.freq_hz * 3.0 < nyquist_limit {
                    detuned += d3 * self.patch.harmonics[2] * bright_decay_step * bright_decay_step;
                }
                sig = (sig + detuned * self.patch.detune_mix) / (1.0 + self.patch.detune_mix * 0.5);
            }
        }

        sig *= self.norm;

        // Subtle acoustic noise transient (breath chiff / bow rosin / wooden mallet strike)
        if self.patch.noise_level > 0.0 {
            let n_env = self.noise_env;
            self.noise_env *= self.noise_decay_mul;
            if n_env > 0.01 {
                // Soft 1-pole low-pass so breath/bow stays airy rather than harsh hiss
                self.noise_lp += 0.22 * (noise - self.noise_lp);
                sig += self.noise_lp * self.patch.noise_level * n_env;
            }
        }

        if self.patch.drive > 0.0 {
            sig = (sig * (1.0 + self.patch.drive)).tanh() / (1.0 + self.patch.drive * 0.5);
        }

        sig * self.env * self.vel_gain
    }
}

#[inline]
fn next_noise(rng: &mut u32) -> f32 {
    let mut x = *rng;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *rng = x;
    ((x as i32) as f32) * (1.0 / 2_147_483_648.0)
}

/// Linear up to `0.85`, smooth asymptotic `tanh` knee above `0.85` to prevent digital clipping.
#[inline]
fn soft_limit(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.85 {
        x
    } else {
        x.signum() * (0.85 + 0.14 * ((a - 0.85) / 0.14).tanh())
    }
}

/// Parse a Standard MIDI File (`.mid`/`.midi`) and synthesize interleaved stereo `f32` PCM.
///
/// Passing `sample_rate == 0` uses [`MIDI_DEFAULT_SAMPLE_RATE`] (`44_100` Hz).
pub fn decode_midi_pcm(bytes: &[u8], sample_rate: u32) -> Result<DecodedMidiPcm, String> {
    let parsed = parse_smf(bytes)?;
    let sr = if sample_rate == 0 {
        MIDI_DEFAULT_SAMPLE_RATE
    } else {
        sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE)
    };
    let sr_f64 = f64::from(sr);
    let sr_f32 = sr as f32;
    let max_frames = (MAX_MIDI_DURATION_SECS * sr_f64).round() as usize;

    // Convert merged tick-ordered events into exact sample-indexed events using the tempo map.
    let mut timed = Vec::with_capacity(parsed.events.len());
    let mut current_tempo_us = 500_000.0_f64; // SMF default: 120 BPM
    let mut last_tick: u64 = 0;
    let mut current_secs: f64 = 0.0;
    let mut has_any_note = false;
    let mut last_musical_sample: usize = 0;

    let ticks_to_secs = |dt: u64, tempo_us: f64| -> f64 {
        match parsed.division {
            TimeDivision::TicksPerQuarter(tpqn) => (dt as f64) * tempo_us / (1_000_000.0 * tpqn),
            TimeDivision::SmpteTicksPerSec(tps) => (dt as f64) / tps,
        }
    };

    for ev in parsed.events {
        let dt = ev.tick.saturating_sub(last_tick);
        current_secs += ticks_to_secs(dt, current_tempo_us);
        last_tick = ev.tick;

        if let MidiEventKind::Tempo(us) = ev.kind {
            current_tempo_us = f64::from(us);
            continue;
        }
        if current_secs > MAX_MIDI_DURATION_SECS {
            break;
        }
        let sample = (current_secs * sr_f64).round() as usize;
        if sample >= max_frames {
            break;
        }
        if matches!(ev.kind, MidiEventKind::NoteOn { .. }) {
            has_any_note = true;
        }
        if ev.kind.is_musical_boundary() {
            last_musical_sample = last_musical_sample.max(sample);
        }
        timed.push(TimedMidiEvent {
            sample,
            kind: ev.kind,
        });
    }

    if !has_any_note {
        return Err("MIDI file contains no playable notes".to_string());
    }

    let eot_dt = parsed.eot_tick.saturating_sub(last_tick);
    let eot_secs = (current_secs + ticks_to_secs(eot_dt, current_tempo_us)).min(MAX_MIDI_DURATION_SECS);
    let eot_sample = (eot_secs * sr_f64).round() as usize;

    // Preserve short intentional bar-ending rests (e.g. looping MIDI BGM), while trimming
    // excessive empty DAW EOT padding (such as 20s fixed-length single-note exports).
    let max_preserved_tail = (MAX_PRESERVED_EOT_TAIL_SECS * sr_f64).round() as usize;
    let min_end_sample = if eot_sample > last_musical_sample
        && eot_sample - last_musical_sample <= max_preserved_tail
    {
        eot_sample.min(max_frames)
    } else {
        last_musical_sample.min(max_frames)
    };

    // Safety release point for MIDI files with dangling NoteOn events lacking a NoteOff.
    let max_dangling_hold = (4.0 * sr_f64).round() as usize;
    let auto_release_sample = if eot_sample > last_musical_sample
        && eot_sample - last_musical_sample <= max_dangling_hold
    {
        eot_sample.min(max_frames)
    } else {
        last_musical_sample
            .saturating_add(sr as usize)
            .min(max_frames)
    };

    let mut channels = [ChannelState::default(); 16];
    let mut voices: Vec<Voice> = Vec::with_capacity(16);
    let mut samples: Vec<f32> = Vec::with_capacity((min_end_sample.saturating_add(sr as usize / 2)).min(max_frames) * 2);

    let dt = 1.0 / sr_f32;
    let nyquist_limit = sr_f32 * 0.46;
    let base_gain = 0.75_f32;
    let mut rng: u32 = 0x1234_5678;

    let mut frame_idx: usize = 0;
    let mut ev_idx: usize = 0;
    let mut auto_released = false;

    while frame_idx < max_frames {
        // Dispatch all MIDI events scheduled for `frame_idx`.
        while ev_idx < timed.len() && timed[ev_idx].sample <= frame_idx {
            let ev = timed[ev_idx];
            ev_idx += 1;
            match ev.kind {
                MidiEventKind::Tempo(_) => {}
                MidiEventKind::ProgramChange { ch, program } => {
                    channels[usize::from(ch)].program = program;
                }
                MidiEventKind::ControlChange {
                    ch,
                    controller,
                    value,
                } => {
                    let c = &mut channels[usize::from(ch)];
                    match controller {
                        1 => c.modulation = value,
                        6 => {
                            if c.rpn_msb == 0 && c.rpn_lsb == 0 {
                                c.bend_range = f32::from(value.clamp(1, 24));
                            }
                        }
                        7 => {
                            c.volume = value;
                            c.recompute_gains();
                        }
                        10 => {
                            c.pan = value;
                            c.recompute_gains();
                        }
                        11 => {
                            c.expression = value;
                            c.recompute_gains();
                        }
                        64 => {
                            let down = value >= 64;
                            let was_down = c.sustain;
                            c.sustain = down;
                            if was_down && !down {
                                for v in &mut voices {
                                    if v.ch == ch && v.sustained {
                                        v.start_release(None, sr_f32);
                                    }
                                }
                            }
                        }
                        100 => c.rpn_lsb = value,
                        101 => c.rpn_msb = value,
                        120 => {
                            // All Sound Off: rapid 5 ms fade to avoid clicks
                            for v in &mut voices {
                                if v.ch == ch {
                                    v.start_release(Some(0.005), sr_f32);
                                }
                            }
                        }
                        121 => {
                            // Reset All Controllers
                            c.expression = 127;
                            c.modulation = 0;
                            c.pitch_bend = 0.0;
                            c.recompute_gains();
                            if c.sustain {
                                c.sustain = false;
                                for v in &mut voices {
                                    if v.ch == ch && v.sustained {
                                        v.start_release(None, sr_f32);
                                    }
                                }
                            }
                        }
                        123 => {
                            // All Notes Off
                            for v in &mut voices {
                                if v.ch == ch && v.stage != EnvStage::Release {
                                    v.start_release(None, sr_f32);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                MidiEventKind::PitchBend { ch, value } => {
                    channels[usize::from(ch)].pitch_bend = (f32::from(value) / 8192.0).clamp(-1.0, 1.0);
                }
                MidiEventKind::NoteOff { ch, note } => {
                    let sustain = channels[usize::from(ch)].sustain;
                    for v in &mut voices {
                        if v.ch == ch && v.note == note && v.stage != EnvStage::Release {
                            if sustain {
                                v.sustained = true;
                            } else {
                                v.start_release(None, sr_f32);
                            }
                        }
                    }
                }
                MidiEventKind::NoteOn { ch, note, velocity } => {
                    // Gently release any duplicate active pitch on the same channel.
                    if ch != 9 {
                        for v in &mut voices {
                            if v.ch == ch && v.note == note && v.stage != EnvStage::Release {
                                v.start_release(Some(0.015), sr_f32);
                            }
                        }
                    }
                    // Enforce polyphony cap by stealing the quietest releasing (or quietest overall) voice.
                    if voices.len() >= MAX_MIDI_VOICES {
                        if let Some((steal_idx, _)) = voices.iter().enumerate().min_by(|(_, a), (_, b)| {
                            let a_rel = u8::from(a.stage != EnvStage::Release);
                            let b_rel = u8::from(b.stage != EnvStage::Release);
                            a_rel
                                .cmp(&b_rel)
                                .then_with(|| a.env.total_cmp(&b.env))
                        }) {
                            voices.swap_remove(steal_idx);
                        }
                    }
                    let mut voice = if ch == 9 {
                        Voice::new_drum(ch, note, velocity, sr_f32)
                    } else {
                        let patch = patch_for_program(channels[usize::from(ch)].program);
                        Voice::new_melodic(ch, note, velocity, patch, sr_f32)
                    };
                    voice.update_pitch(&channels[usize::from(ch)], sr_f32);
                    voices.push(voice);
                }
            }
        }

        if ev_idx >= timed.len() {
            if !auto_released && frame_idx >= auto_release_sample {
                auto_released = true;
                for c in &mut channels {
                    c.sustain = false;
                }
                for v in &mut voices {
                    if v.stage != EnvStage::Release {
                        v.start_release(None, sr_f32);
                    }
                }
            }
            if voices.is_empty() && frame_idx >= min_end_sample {
                break;
            }
        }

        // Determine block end boundary (next MIDI event, auto-release boundary, or control block).
        let mut block_end = (frame_idx + CONTROL_BLOCK_SAMPLES).min(max_frames);
        if ev_idx < timed.len() {
            block_end = block_end.min(timed[ev_idx].sample);
        } else {
            if !auto_released && auto_release_sample > frame_idx {
                block_end = block_end.min(auto_release_sample);
            }
            if voices.is_empty() && min_end_sample > frame_idx {
                block_end = block_end.min(min_end_sample);
            }
        }
        let block_len = block_end.saturating_sub(frame_idx);
        if block_len == 0 {
            continue;
        }

        if voices.is_empty() {
            samples.resize(samples.len() + block_len * 2, 0.0);
            frame_idx = block_end;
            continue;
        }

        // Update control-rate pitch/vibrato once per 16-sample block.
        for v in &mut voices {
            v.update_pitch(&channels[usize::from(v.ch)], sr_f32);
        }

        for _ in 0..block_len {
            let mut sum_l = 0.0f32;
            let mut sum_r = 0.0f32;
            for v in &mut voices {
                if !v.alive {
                    continue;
                }
                let noise = next_noise(&mut rng);
                let s = if v.drum.is_some() {
                    v.sample_drum(dt, sr_f32, noise)
                } else {
                    v.sample_melodic(dt, sr_f32, nyquist_limit, noise)
                };
                if !v.alive {
                    continue;
                }
                let ch_state = &channels[usize::from(v.ch)];
                let scaled = s * base_gain;
                sum_l += scaled * ch_state.gain_l;
                sum_r += scaled * ch_state.gain_r;
            }
            samples.push(soft_limit(sum_l));
            samples.push(soft_limit(sum_r));
        }

        voices.retain(|v| v.alive);
        frame_idx = block_end;
    }

    // Apply a smooth 50 ms fade-out if synthesis hit the hard duration cap.
    let total_frames = samples.len() / 2;
    if total_frames == 0 {
        return Err("MIDI synthesis produced zero audio frames".to_string());
    }
    if total_frames >= max_frames {
        let fade_frames = (sr as usize / 20).min(total_frames);
        let start = total_frames - fade_frames;
        for i in 0..fade_frames {
            let k = 1.0 - (i as f32 / fade_frames as f32);
            let idx = (start + i) * 2;
            samples[idx] *= k;
            samples[idx + 1] *= k;
        }
    }

    let duration_secs = total_frames as f64 / sr_f64;
    Ok(DecodedMidiPcm {
        samples,
        channels: 2,
        sample_rate: sr,
        duration_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_vlq(buf: &mut Vec<u8>, mut val: u32) {
        let mut bytes = [0u8; 4];
        let mut n = 0usize;
        bytes[n] = (val & 0x7F) as u8;
        n += 1;
        val >>= 7;
        while val > 0 {
            bytes[n] = ((val & 0x7F) as u8) | 0x80;
            n += 1;
            val >>= 7;
        }
        while n > 0 {
            n -= 1;
            buf.push(bytes[n]);
        }
    }

    fn build_smf(format: u16, division: u16, tracks: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"MThd");
        out.extend_from_slice(&6u32.to_be_bytes());
        out.extend_from_slice(&format.to_be_bytes());
        out.extend_from_slice(&(tracks.len() as u16).to_be_bytes());
        out.extend_from_slice(&division.to_be_bytes());
        for trk in tracks {
            out.extend_from_slice(b"MTrk");
            out.extend_from_slice(&(trk.len() as u32).to_be_bytes());
            out.extend_from_slice(trk);
        }
        out
    }

    /// Estimate dominant fundamental frequency via Goertzel energy across candidate bins.
    fn goertzel_power(mono: &[f32], sample_rate: f32, target_hz: f32) -> f32 {
        let w = TAU * target_hz / sample_rate;
        let coeff = 2.0 * w.cos();
        let mut s1 = 0.0f32;
        let mut s2 = 0.0f32;
        for &x in mono {
            let s0 = x + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0)
    }

    fn stereo_to_mono(samples: &[f32]) -> Vec<f32> {
        samples
            .chunks_exact(2)
            .map(|lr| 0.5 * (lr[0] + lr[1]))
            .collect()
    }

    #[test]
    fn detects_midi_paths_and_magic_bytes() {
        assert!(is_midi_path("sound/runtime/instruments/harmonica/Db6.mid"));
        assert!(is_midi_path("MUSIC\\SONG.MIDI?v=2#loop"));
        assert!(!is_midi_path("sound/effects/mid.ogg"));
        assert!(!is_midi_path("sound/mid/beep.wav"));

        let trk = vec![0x00, 0x90, 69, 100, 0x60, 0x80, 69, 0, 0x00, 0xFF, 0x2F, 0x00];
        let smf = build_smf(0, 192, &[trk]);
        assert!(is_midi_bytes(&smf));
        assert!(!is_midi_bytes(b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00"));
        assert!(!is_midi_bytes(b"MThd\x00\x00\x00\x06")); // truncated

        // RIFF RMID wrapper detection
        let mut rmid = Vec::new();
        rmid.extend_from_slice(b"RIFF");
        rmid.extend_from_slice(&((12 + smf.len()) as u32).to_le_bytes());
        rmid.extend_from_slice(b"RMID");
        rmid.extend_from_slice(b"data");
        rmid.extend_from_slice(&(smf.len() as u32).to_le_bytes());
        rmid.extend_from_slice(&smf);
        assert!(is_midi_bytes(&rmid));
        let pcm = decode_midi_pcm(&rmid, 44_100).expect("RMID decodes cleanly");
        assert!(pcm.duration_secs > 0.2);
    }

    #[test]
    fn format_0_running_status_and_pitch_accuracy() {
        // Format 0: A4 (MIDI 69 = 440 Hz) using running status and NoteOn vel=0 as NoteOff.
        let mut trk = Vec::new();
        // Set program 74 (Recorder: strong fundamental)
        trk.extend_from_slice(&[0x00, 0xC0, 74]);
        // NoteOn ch0 A4 vel=100 at tick 0
        trk.extend_from_slice(&[0x00, 0x90, 69, 100]);
        // Running status: NoteOn ch0 A4 vel=0 (NoteOff) after 192 ticks (0.5s @ 120 BPM)
        push_vlq(&mut trk, 192);
        trk.extend_from_slice(&[69, 0]);
        // End of Track
        trk.extend_from_slice(&[0x00, 0xFF, 0x2F, 0x00]);

        let smf = build_smf(0, 192, &[trk]);
        let pcm = decode_midi_pcm(&smf, 44_100).expect("Format 0 decodes");
        assert_eq!(pcm.channels, 2);
        assert_eq!(pcm.sample_rate, 44_100);
        assert!(pcm.duration_secs > 0.50 && pcm.duration_secs < 0.80);

        let mono = stereo_to_mono(&pcm.samples);
        let peak = mono.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.15 && peak <= 1.0, "unexpected peak {peak}");

        // Analyze steady middle slice (0.10s..0.35s) for exact 440 Hz fundamental.
        let slice = &mono[4_410..15_435];
        let p440 = goertzel_power(slice, 44_100.0, 440.0);
        let p392 = goertzel_power(slice, 44_100.0, 392.0);
        let p523 = goertzel_power(slice, 44_100.0, 523.25);
        assert!(
            p440 > p392 * 20.0 && p440 > p523 * 20.0,
            "expected strong 440 Hz peak: p440={p440}, p392={p392}, p523={p523}"
        );
    }

    #[test]
    fn format_1_cross_track_program_change_tempo_and_excess_eot_trim() {
        // Mirrors real SS13 format-1 instrument files: Track 0 sets Tempo + Program Change (GM 22
        // Harmonica) + 20s bogus EOT, while Track 1 plays Note 85 (Db6 = 1108.73 Hz) for ~0.37s.
        let mut t0 = Vec::new();
        t0.extend_from_slice(&[0x00, 0xFF, 0x51, 0x03, 0x07, 0xA1, 0x20]); // 500,000 us = 120 BPM
        t0.extend_from_slice(&[0x00, 0xC0, 22]); // Harmonica on ch 0
        push_vlq(&mut t0, 7680); // 20.0 s empty EOT!
        t0.extend_from_slice(&[0xFF, 0x2F, 0x00]);

        let mut t1 = Vec::new();
        t1.extend_from_slice(&[0x0B, 0x90, 85, 100]); // NoteOn Db6
        push_vlq(&mut t1, 142);
        t1.extend_from_slice(&[0x80, 85, 0]); // NoteOff Db6
        push_vlq(&mut t1, 7527);
        t1.extend_from_slice(&[0xFF, 0x2F, 0x00]);

        let smf = build_smf(1, 192, &[t0, t1]);
        let pcm = decode_midi_pcm(&smf, 44_100).expect("Format 1 decodes");
        // Excess 20s silent EOT must be trimmed once release finishes (~0.55s).
        assert!(
            pcm.duration_secs > 0.45 && pcm.duration_secs < 1.2,
            "expected trimmed duration ~0.55s, got {}s",
            pcm.duration_secs
        );
        let mono = stereo_to_mono(&pcm.samples);
        let slice = &mono[3_000..15_000];
        let p_db6 = goertzel_power(slice, 44_100.0, 1108.73);
        let p_off = goertzel_power(slice, 44_100.0, 900.0);
        assert!(
            p_db6 > p_off * 15.0,
            "expected Db6 1108.73 Hz fundamental: p_db6={p_db6}, p_off={p_off}"
        );
    }

    #[test]
    fn tempo_change_doubles_note_duration() {
        let make = |tempo_us: u32| {
            let mut trk = Vec::new();
            trk.extend_from_slice(&[
                0x00,
                0xFF,
                0x51,
                0x03,
                ((tempo_us >> 16) & 0xFF) as u8,
                ((tempo_us >> 8) & 0xFF) as u8,
                (tempo_us & 0xFF) as u8,
            ]);
            trk.extend_from_slice(&[0x00, 0x90, 60, 100]);
            push_vlq(&mut trk, 192); // 1 quarter note
            trk.extend_from_slice(&[0x80, 60, 0, 0x00, 0xFF, 0x2F, 0x00]);
            decode_midi_pcm(&build_smf(0, 192, &[trk]), 22_050).unwrap()
        };
        let fast = make(250_000); // 240 BPM -> 0.25s note + release
        let slow = make(1_000_000); // 60 BPM -> 1.00s note + release
        assert!(
            slow.duration_secs > fast.duration_secs + 0.6,
            "slow={}s should be significantly longer than fast={}s",
            slow.duration_secs,
            fast.duration_secs
        );
    }

    #[test]
    fn sustain_pedal_holds_note_past_note_off() {
        let mut trk = Vec::new();
        trk.extend_from_slice(&[0x00, 0xC0, 22]); // Sustained instrument (harmonica)
        trk.extend_from_slice(&[0x00, 0xB0, 64, 127]); // Sustain pedal ON
        trk.extend_from_slice(&[0x00, 0x90, 69, 100]); // NoteOn at t=0
        push_vlq(&mut trk, 96); // t=0.25s: NoteOff (held by sustain!)
        trk.extend_from_slice(&[0x80, 69, 0]);
        push_vlq(&mut trk, 288); // t=1.00s: Sustain pedal OFF
        trk.extend_from_slice(&[0xB0, 64, 0, 0x00, 0xFF, 0x2F, 0x00]);

        let pcm = decode_midi_pcm(&build_smf(0, 192, &[trk]), 22_050).unwrap();
        assert!(
            pcm.duration_secs > 1.05,
            "sustain pedal must hold voice past NoteOff until t=1.0s, got {}s",
            pcm.duration_secs
        );
        // Audio at t=0.70s (well after NoteOff at 0.25s) must still have strong energy!
        let mono = stereo_to_mono(&pcm.samples);
        let at_700ms = &mono[15_000..16_500];
        let peak = at_700ms.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.15, "expected sustained note at 0.7s, peak={peak}");
    }

    #[test]
    fn pitch_bend_shifts_frequency_up_two_semitones() {
        // A4 (440 Hz) bent up full range (+2 semitones) -> B4 (493.88 Hz)
        let mut trk = Vec::new();
        trk.extend_from_slice(&[0x00, 0xC0, 74]); // Recorder
        trk.extend_from_slice(&[0x00, 0xE0, 0x7F, 0x7F]); // Max pitch bend up (+8191 -> ~+2 st)
        trk.extend_from_slice(&[0x00, 0x90, 69, 100]);
        push_vlq(&mut trk, 192);
        trk.extend_from_slice(&[0x80, 69, 0, 0x00, 0xFF, 0x2F, 0x00]);

        let pcm = decode_midi_pcm(&build_smf(0, 192, &[trk]), 44_100).unwrap();
        let mono = stereo_to_mono(&pcm.samples);
        let slice = &mono[4_410..15_435];
        let p_b4 = goertzel_power(slice, 44_100.0, 493.88);
        let p_a4 = goertzel_power(slice, 44_100.0, 440.0);
        assert!(
            p_b4 > p_a4 * 15.0,
            "pitch bend should shift 440 Hz to ~493.88 Hz: p_b4={p_b4}, p_a4={p_a4}"
        );
    }

    #[test]
    fn channel_9_percussion_and_all_gm_families_synthesize_cleanly() {
        // Verify every GM instrument family + Channel 9 drums produce finite, non-silent, non-clipping PCM.
        for prog in [0u8, 9, 13, 21, 22, 25, 33, 40, 57, 65, 74, 81, 89, 105, 118] {
            let mut trk = Vec::new();
            trk.extend_from_slice(&[0x00, 0xC0, prog, 0x00, 0x90, 60, 100]);
            push_vlq(&mut trk, 96);
            trk.extend_from_slice(&[0x80, 60, 0, 0x00, 0xFF, 0x2F, 0x00]);
            let pcm = decode_midi_pcm(&build_smf(0, 192, &[trk]), 22_050)
                .unwrap_or_else(|e| panic!("GM program {prog} failed: {e}"));
            let peak = pcm.samples.iter().fold(0.0f32, |m, &s| {
                assert!(s.is_finite(), "non-finite sample in GM program {prog}");
                m.max(s.abs())
            });
            assert!(
                peak > 0.10 && peak <= 1.0,
                "GM program {prog} unexpected peak={peak}"
            );
        }

        // Channel 9 percussion (kick 36, snare 38, closed hat 42, crash 49)
        let mut dtrk = Vec::new();
        for note in [36u8, 38, 42, 49] {
            dtrk.extend_from_slice(&[0x00, 0x99, note, 110]);
            push_vlq(&mut dtrk, 48);
        }
        dtrk.extend_from_slice(&[0x00, 0xFF, 0x2F, 0x00]);
        let drum_pcm = decode_midi_pcm(&build_smf(0, 192, &[dtrk]), 22_050).unwrap();
        let drum_peak = drum_pcm.samples.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(drum_peak > 0.15 && drum_peak <= 1.0);
    }

    #[test]
    fn rejects_malformed_truncated_and_noteless_midi() {
        assert!(decode_midi_pcm(b"", 44_100).is_err());
        assert!(decode_midi_pcm(b"not a midi file at all", 44_100).is_err());
        assert!(decode_midi_pcm(b"MThd\x00\x00\x00\x06\x00\x00\x00\x01\x00\x00", 44_100).is_err()); // zero division
        assert!(decode_midi_pcm(b"MThd\x00\x00\x00\x06\x00\x09\x00\x01\x00\xC0", 44_100).is_err()); // invalid format 9
        // Truncated track length
        assert!(
            decode_midi_pcm(
                b"MThd\x00\x00\x00\x06\x00\x00\x00\x01\x00\xC0MTrk\x00\x00\x00\x50\x00\x90\x3C\x64",
                44_100
            )
            .is_err()
        );
        // Valid header & track with zero notes
        let empty_trk = vec![0x00, 0xFF, 0x2F, 0x00];
        assert!(decode_midi_pcm(&build_smf(0, 192, &[empty_trk]), 44_100).is_err());
    }

    #[test]
    fn supports_smpte_division_pan_cc_volume_and_dangling_note_auto_release() {
        // SMPTE division: -25 fps (0xE7), 40 ticks/frame => 1000 ticks/sec.
        let smpte_div: u16 = 0xE728;
        let mut trk = Vec::new();
        trk.extend_from_slice(&[0x00, 0xC0, 74]); // Recorder
        trk.extend_from_slice(&[0x00, 0xB0, 10, 0]); // Full LEFT pan (CC 10 = 0)
        trk.extend_from_slice(&[0x00, 0xB0, 7, 120]); // Volume = 120
        trk.extend_from_slice(&[0x00, 0xB0, 11, 120]); // Expression = 120
        trk.extend_from_slice(&[0x00, 0x90, 69, 100]); // NoteOn A4 at t=0
        push_vlq(&mut trk, 500); // 0.500s in SMPTE (1000 ticks/s)
        trk.extend_from_slice(&[0x80, 69, 0, 0x00, 0xFF, 0x2F, 0x00]);

        let pcm = decode_midi_pcm(&build_smf(0, smpte_div, &[trk]), 22_050).unwrap();
        assert!(pcm.duration_secs > 0.50 && pcm.duration_secs < 0.80);
        let max_l = pcm.samples.iter().step_by(2).fold(0.0f32, |m, &s| m.max(s.abs()));
        let max_r = pcm.samples.iter().skip(1).step_by(2).fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(max_l > 0.2 && max_r < 1e-4, "expected full-left pan: L={max_l}, R={max_r}");

        // Dangling NoteOn without NoteOff auto-releases cleanly instead of hitting 120s cap.
        let mut dangling = Vec::new();
        dangling.extend_from_slice(&[0x00, 0xC0, 22, 0x00, 0x90, 60, 100]);
        push_vlq(&mut dangling, 192); // 0.5s EOT
        dangling.extend_from_slice(&[0xFF, 0x2F, 0x00]);
        let pcm2 = decode_midi_pcm(&build_smf(0, 192, &[dangling]), 22_050).unwrap();
        assert!(
            pcm2.duration_secs > 0.45 && pcm2.duration_secs < 1.5,
            "dangling NoteOn should auto-release cleanly, got {}s",
            pcm2.duration_secs
        );
    }

    #[test]
    fn all_notes_off_and_dense_chord_soft_limiting() {
        // 12-note chord cut short by CC 123 (All Notes Off) at t=0.25s must stay <= 1.0 (no clipping).
        let mut trk = Vec::new();
        trk.extend_from_slice(&[0x00, 0xC0, 21]); // Accordion
        for n in 48u8..60u8 {
            trk.extend_from_slice(&[0x00, 0x90, n, 127]);
        }
        push_vlq(&mut trk, 96); // t=0.25s
        trk.extend_from_slice(&[0xB0, 123, 0, 0x00, 0xFF, 0x2F, 0x00]);

        let pcm = decode_midi_pcm(&build_smf(0, 192, &[trk]), 22_050).unwrap();
        let peak = pcm.samples.iter().fold(0.0f32, |m, &s| {
            assert!(s.is_finite());
            m.max(s.abs())
        });
        assert!(peak > 0.5 && peak <= 1.0, "dense chord peak={peak}");
        assert!(pcm.duration_secs < 0.75, "CC 123 must release chord promptly");
    }

    #[test]
    fn estimate_midi_duration_matches_short_trimmed_and_long_songs() {
        // 1. Short trimmed note with 20s bogus EOT (Format 1, cross-track tempo).
        let mut t0 = Vec::new();
        t0.extend_from_slice(&[0x00, 0xFF, 0x51, 0x03, 0x07, 0xA1, 0x20]); // 120 BPM
        push_vlq(&mut t0, 7680); // 20s bogus EOT
        t0.extend_from_slice(&[0xFF, 0x2F, 0x00]);
        let mut t1 = Vec::new();
        t1.extend_from_slice(&[0x00, 0x90, 69, 100]);
        push_vlq(&mut t1, 192); // 0.5s note
        t1.extend_from_slice(&[0x80, 69, 0]);
        push_vlq(&mut t1, 7488);
        t1.extend_from_slice(&[0xFF, 0x2F, 0x00]);
        let short_smf = build_smf(1, 192, &[t0, t1]);
        let est_short = estimate_midi_duration_secs(&short_smf).expect("valid short MIDI");
        assert!(
            (est_short - 0.5).abs() < 0.02,
            "expected ~0.5s trimmed duration, got {est_short}s"
        );

        // 2. Long BGM song (12 seconds @ 120 BPM = 4608 ticks @ 192 TPQN).
        let mut long_trk = Vec::new();
        long_trk.extend_from_slice(&[0x00, 0x90, 60, 100]);
        push_vlq(&mut long_trk, 4608);
        long_trk.extend_from_slice(&[0x80, 60, 0, 0x00, 0xFF, 0x2F, 0x00]);
        let long_smf = build_smf(0, 192, &[long_trk]);
        let est_long = estimate_midi_duration_secs(&long_smf).expect("valid long MIDI");
        assert!(
            (est_long - 12.0).abs() < 0.05,
            "expected ~12.0s song duration, got {est_long}s"
        );

        // 3. Invalid / noteless MIDI returns None.
        assert!(estimate_midi_duration_secs(b"not midi").is_none());
        let empty_trk = vec![0x00, 0xFF, 0x2F, 0x00];
        assert!(estimate_midi_duration_secs(&build_smf(0, 192, &[empty_trk])).is_none());
    }
}
