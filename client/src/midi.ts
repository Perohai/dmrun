/**
 * Zero-dependency Standard MIDI Format (`.mid`/`.midi`) parser and polyphonic
 * General MIDI synthesizer for the DMRun Web client.
 *
 * Mirrors `crates/dmrun-client-core/src/midi.rs` so Web and Native clients
 * share identical SMF parsing, timing, General MIDI instrument timbres,
 * polyphony limits, and soft limiting.
 */

export const MIDI_DEFAULT_SAMPLE_RATE = 44_100;
export const MAX_MIDI_DURATION_SECS = 120;
const MIN_SAMPLE_RATE = 8_000;
const MAX_SAMPLE_RATE = 96_000;
const MAX_MIDI_VOICES = 64;
const MAX_MIDI_EVENTS = 200_000;
const MAX_MIDI_TRACKS = 256;
const CONTROL_BLOCK_SAMPLES = 16;
const SILENCE_THRESHOLD = 1e-4;
const MAX_PRESERVED_EOT_TAIL_SECS = 1.5;
const TAU = Math.PI * 2;
const FRAC_PI_2 = Math.PI / 2;
const MIDI_BASE_GAIN = 0.75;
const ASYNC_SYNTH_SLICE_MS = 8;

const NOTE_FREQ = new Float64Array(128);
for (let n = 0; n < 128; n++) NOTE_FREQ[n] = 440 * Math.pow(2, (n - 69) / 12);

export interface DecodedMidiPcm {
  left: Float32Array;
  right: Float32Array;
  sampleRate: number;
  duration: number;
}

export type MidiPcm = DecodedMidiPcm;

function toBytes(input: ArrayBuffer | Uint8Array): Uint8Array {
  return input instanceof Uint8Array ? input : new Uint8Array(input);
}

function readU16BE(b: Uint8Array, i: number): number {
  return (b[i] << 8) | b[i + 1];
}

function readU32BE(b: Uint8Array, i: number): number {
  return (((b[i] << 24) | (b[i + 1] << 16) | (b[i + 2] << 8) | b[i + 3]) >>> 0);
}

function readU32LE(b: Uint8Array, i: number): number {
  return (((b[i]) | (b[i + 1] << 8) | (b[i + 2] << 16) | (b[i + 3] << 24)) >>> 0);
}

function ascii4(b: Uint8Array, i: number): string {
  return String.fromCharCode(b[i], b[i + 1], b[i + 2], b[i + 3]);
}

function unwrapMidiSlice(bytes: Uint8Array): Uint8Array | null {
  if (bytes.length >= 14 && ascii4(bytes, 0) === 'MThd') {
    const headerLen = readU32BE(bytes, 4);
    if (headerLen >= 6 && 8 + headerLen <= bytes.length) return bytes;
    return null;
  }
  if (bytes.length >= 28 && ascii4(bytes, 0) === 'RIFF' && ascii4(bytes, 8) === 'RMID') {
    let pos = 12;
    while (pos + 8 <= bytes.length) {
      const id = ascii4(bytes, pos);
      const len = readU32LE(bytes, pos + 4);
      const start = pos + 8;
      const end = Math.min(bytes.length, start + len);
      if (id === 'data') {
        const inner = bytes.subarray(start, end);
        if (inner.length >= 14 && ascii4(inner, 0) === 'MThd') {
          const headerLen = readU32BE(inner, 4);
          if (headerLen >= 6 && 8 + headerLen <= inner.length) return inner;
        }
        return null;
      }
      pos = start + len + (len & 1);
    }
  }
  return null;
}

/** Fast magic-byte check for Standard MIDI (`MThd`) and RIFF `RMID` containers. */
export function isMidiBytes(input: ArrayBuffer | Uint8Array): boolean {
  return unwrapMidiSlice(toBytes(input)) !== null;
}

/** Case-insensitive path check for `.mid` / `.midi` (ignoring `?query` and `#fragment`). */
export function isMidiPath(file: string): boolean {
  const path = file.split(/[?#]/, 1)[0];
  const dot = path.lastIndexOf('.');
  if (dot <= Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'))) return false;
  const ext = path.slice(dot + 1).toLowerCase();
  return ext === 'mid' || ext === 'midi';
}

// ── SMF Parser ───────────────────────────────────────────────────────────────

const enum EvType {
  Tempo = 0,
  ProgramChange = 1,
  ControlChange = 2,
  PitchBend = 3,
  NoteOff = 4,
  NoteOn = 5,
}

interface RawMidiEvent {
  tick: number;
  priority: number;
  order: number;
  type: EvType;
  ch: number;
  a: number;
  b: number;
}

interface TimedMidiEvent {
  sample: number;
  type: EvType;
  ch: number;
  a: number;
  b: number;
}

interface ParsedMidi {
  smpteTicksPerSec: number | null;
  tpqn: number;
  events: RawMidiEvent[];
  eotTick: number;
}

function eventPriority(type: EvType): number {
  if (type === EvType.Tempo) return 0;
  if (type === EvType.ProgramChange || type === EvType.ControlChange || type === EvType.PitchBend) return 1;
  if (type === EvType.NoteOff) return 2;
  return 3;
}

function isMusicalBoundary(ev: TimedMidiEvent): boolean {
  return (
    ev.type === EvType.NoteOn ||
    ev.type === EvType.NoteOff ||
    (ev.type === EvType.ControlChange && (ev.a === 64 || ev.a === 120 || ev.a === 123))
  );
}

function parseSmf(input: Uint8Array): ParsedMidi {
  const data = unwrapMidiSlice(input);
  if (!data) throw new Error('Invalid or truncated MIDI header (missing MThd)');

  const headerLen = readU32BE(data, 4);
  const format = readU16BE(data, 8);
  if (format > 2) throw new Error(`Unsupported MIDI format ${format}`);
  const declaredTracks = readU16BE(data, 10);
  if (declaredTracks === 0) throw new Error('MIDI header declares zero tracks');

  const rawDiv = readU16BE(data, 12);
  let smpteTicksPerSec: number | null = null;
  let tpqn = 192;
  if ((rawDiv & 0x8000) === 0) {
    if (rawDiv === 0) throw new Error('MIDI header has zero ticks-per-quarter-note division');
    tpqn = rawDiv;
  } else {
    const signedFps = ((rawDiv >> 8) << 24) >> 24; // sign-extend int8
    const absFps = -signedFps;
    const fps = absFps === 29 ? 29.97 : absFps > 0 ? absFps : 25;
    const tpf = Math.max(1, rawDiv & 0x00ff);
    smpteTicksPerSec = fps * tpf;
  }

  let cursor = 8 + headerLen;
  const events: RawMidiEvent[] = [];
  let parsedTracks = 0;
  let order = 0;
  let eotTick = 0;
  let seqBaseTick = 0;

  while (cursor + 8 <= data.length && parsedTracks < MAX_MIDI_TRACKS) {
    const id = ascii4(data, cursor);
    const chunkLen = readU32BE(data, cursor + 4);
    const chunkStart = cursor + 8;
    const chunkEnd = chunkStart + chunkLen;
    if (chunkEnd > data.length) {
      throw new Error(`Truncated MIDI chunk (expected ${chunkLen} bytes, got ${data.length - chunkStart})`);
    }
    cursor = chunkEnd;

    if (id !== 'MTrk') continue;
    parsedTracks++;

    let pos = chunkStart;
    let tick = format === 2 ? seqBaseTick : 0;
    let runningStatus = 0;

    const readVlq = (): number => {
      let val = 0;
      for (let i = 0; i < 4; i++) {
        if (pos >= chunkEnd) throw new Error('Unexpected EOF in MIDI variable-length quantity');
        const byte = data[pos++];
        val = (val << 7) | (byte & 0x7f);
        if ((byte & 0x80) === 0) return val >>> 0;
        if (i === 3) throw new Error('MIDI variable-length quantity exceeds 4 bytes');
      }
      throw new Error('MIDI variable-length quantity exceeds 4 bytes');
    };

    while (pos < chunkEnd) {
      const delta = readVlq();
      tick += delta;
      if (pos >= chunkEnd) throw new Error('Unexpected EOF reading MIDI event status');

      const first = data[pos];
      let status: number;
      if (first >= 0x80) {
        pos++;
        if (first < 0xf0) runningStatus = first;
        else if (first < 0xf8) runningStatus = 0;
        status = first;
      } else {
        if (runningStatus === 0) {
          throw new Error('MIDI data byte encountered without active running status');
        }
        status = runningStatus;
      }

      if (status === 0xff) {
        if (pos >= chunkEnd) throw new Error('Unexpected EOF in MIDI meta event type');
        const metaType = data[pos++];
        const metaLen = readVlq();
        const metaEnd = pos + metaLen;
        if (metaEnd > chunkEnd) throw new Error('Truncated MIDI meta event payload');
        if (metaType === 0x51 && metaLen === 3) {
          const us = (data[pos] << 16) | (data[pos + 1] << 8) | data[pos + 2];
          if (us > 0 && events.length < MAX_MIDI_EVENTS) {
            events.push({
              tick,
              priority: eventPriority(EvType.Tempo),
              order: order++,
              type: EvType.Tempo,
              ch: 0,
              a: Math.max(10_000, Math.min(10_000_000, us)),
              b: 0,
            });
          }
        } else if (metaType === 0x2f) {
          if (tick > eotTick) eotTick = tick;
          break;
        }
        pos = metaEnd;
        continue;
      }

      if (status === 0xf0 || status === 0xf7) {
        const sysexLen = readVlq();
        const sysexEnd = pos + sysexLen;
        if (sysexEnd > chunkEnd) throw new Error('Truncated MIDI SysEx payload');
        pos = sysexEnd;
        continue;
      }

      if (status >= 0xf0) {
        const skip = status === 0xf1 || status === 0xf3 ? 1 : status === 0xf2 ? 2 : 0;
        if (pos + skip > chunkEnd) throw new Error('Truncated MIDI system message');
        pos += skip;
        continue;
      }

      const hi = status & 0xf0;
      const ch = status & 0x0f;
      const dataBytes = hi === 0xc0 || hi === 0xd0 ? 1 : 2;
      if (pos + dataBytes > chunkEnd) throw new Error('Truncated MIDI channel event data');
      const d1 = data[pos] & 0x7f;
      const d2 = dataBytes === 2 ? data[pos + 1] & 0x7f : 0;
      pos += dataBytes;

      if (events.length >= MAX_MIDI_EVENTS) continue;

      let type: EvType | null = null;
      let a = d1;
      let b = d2;
      if (hi === 0x80) {
        type = EvType.NoteOff;
      } else if (hi === 0x90) {
        type = d2 === 0 ? EvType.NoteOff : EvType.NoteOn;
      } else if (hi === 0xb0) {
        type = EvType.ControlChange;
      } else if (hi === 0xc0) {
        type = EvType.ProgramChange;
      } else if (hi === 0xe0) {
        type = EvType.PitchBend;
        a = ((d2 << 7) | d1) - 8192;
        b = 0;
      }

      if (type !== null) {
        events.push({
          tick,
          priority: eventPriority(type),
          order: order++,
          type,
          ch,
          a,
          b,
        });
      }
    }

    if (tick > eotTick) eotTick = tick;
    if (format === 2) seqBaseTick = tick;
  }

  if (parsedTracks === 0) throw new Error('MIDI file contains no MTrk chunks');

  events.sort((x, y) => (x.tick - y.tick) || (x.priority - y.priority) || (x.order - y.order));
  return { smpteTicksPerSec, tpqn, events, eotTick };
}

// ── General MIDI Timbre Bank ─────────────────────────────────────────────────

interface GmPatch {
  harmonics: readonly number[];
  inharmonic: readonly (readonly [number, number])[];
  attack: number;
  decay: number;
  sustain: number;
  release: number;
  holdDecay: number;
  brightDecay: number;
  brightAttack: number;
  vibRate: number;
  vibCents: number;
  vibDelay: number;
  noiseLevel: number;
  noiseDecay: number;
  detuneCents: number;
  detuneMix: number;
  drive: number;
  norm: number;
  maxHarmonic: number;
  detuneRatio: number;
  detuneNorm: number;
  driveScale: number;
  driveNorm: number;
  brightAttackInv: number;
}

type GmPatchBase = Omit<
  GmPatch,
  'norm' | 'maxHarmonic' | 'detuneRatio' | 'detuneNorm' | 'driveScale' | 'driveNorm' | 'brightAttackInv'
>;

function makePatch(p: GmPatchBase): GmPatch {
  let sumSq = 0;
  let maxHarmonic = 0;
  if (p.inharmonic.length > 0) {
    for (const [, amp] of p.inharmonic) sumSq += amp * amp;
  } else {
    for (let i = 0; i < p.harmonics.length; i++) {
      const amp = p.harmonics[i];
      if (amp > 0) {
        sumSq += amp * amp;
        maxHarmonic = i + 1;
      }
    }
  }
  return {
    ...p,
    norm: sumSq > 1e-6 ? 1 / Math.sqrt(sumSq) : 1,
    maxHarmonic,
    detuneRatio: p.detuneMix > 0 ? Math.pow(2, p.detuneCents / 1200) : 1,
    detuneNorm: 1 / (1 + p.detuneMix * 0.5),
    driveScale: 1 + p.drive,
    driveNorm: 1 / (1 + p.drive * 0.5),
    brightAttackInv: p.brightAttack > 0 ? 0.65 / p.brightAttack : 0,
  };
}

const PATCH_CACHE = new Map<number, GmPatch>();

function patchForProgram(program: number): GmPatch {
  const cached = PATCH_CACHE.get(program);
  if (cached) return cached;

  let patch: GmPatch;
  if (program === 4 || program === 5) {
    // Electric Piano
    patch = makePatch({
      harmonics: [1.0, 0.36, 0.14, 0.08, 0.03, 0.015, 0, 0],
      inharmonic: [],
      attack: 0.004, decay: 0.38, sustain: 0.35, release: 0.30,
      holdDecay: 0.85, brightDecay: 3.0, brightAttack: 0,
      vibRate: 4.5, vibCents: 2.5, vibDelay: 0.12,
      noiseLevel: 0.015, noiseDecay: 0.012, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program === 6) {
    // Harpsichord
    patch = makePatch({
      harmonics: [1.0, 0.72, 0.56, 0.42, 0.30, 0.22, 0.14, 0.09],
      inharmonic: [],
      attack: 0.002, decay: 0.22, sustain: 0.30, release: 0.14,
      holdDecay: 1.6, brightDecay: 1.8, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.04, noiseDecay: 0.010, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 7) {
    // Acoustic Piano
    patch = makePatch({
      harmonics: [1.0, 0.54, 0.29, 0.17, 0.10, 0.055, 0.028, 0.014],
      inharmonic: [],
      attack: 0.004, decay: 0.35, sustain: 0.45, release: 0.28,
      holdDecay: 0.80, brightDecay: 2.3, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.025, noiseDecay: 0.014, detuneCents: 1.5, detuneMix: 0.18, drive: 0,
    });
  } else if (program === 9 || program === 10 || program === 14) {
    // Glockenspiel (GM 9) / Music Box / Tubular Bells
    patch = makePatch({
      harmonics: [1.0],
      inharmonic: [[1.0, 1.0], [2.756, 0.44], [5.404, 0.18], [8.93, 0.06]],
      attack: 0.002, decay: 0.28, sustain: 0.22, release: 0.42,
      holdDecay: 2.8, brightDecay: 4.5, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.045, noiseDecay: 0.006, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program === 13) {
    // Xylophone (GM 13)
    patch = makePatch({
      harmonics: [1.0],
      inharmonic: [[1.0, 1.0], [3.0, 0.50], [6.0, 0.16], [2.0, 0.08]],
      attack: 0.002, decay: 0.16, sustain: 0.15, release: 0.22,
      holdDecay: 4.8, brightDecay: 6.5, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.075, noiseDecay: 0.008, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 15) {
    // Celesta / Vibraphone / Marimba / Dulcimer
    patch = makePatch({
      harmonics: [1.0],
      inharmonic: [[1.0, 1.0], [3.98, 0.28], [9.0, 0.08], [2.0, 0.10]],
      attack: 0.003, decay: 0.25, sustain: 0.25, release: 0.34,
      holdDecay: 2.4, brightDecay: 4.2, brightAttack: 0,
      vibRate: program === 11 ? 5.2 : 0, vibCents: program === 11 ? 6.0 : 0, vibDelay: 0.06,
      noiseLevel: 0.04, noiseDecay: 0.010, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program === 21 || program === 23) {
    // Accordion (GM 21) / Tango Accordion (GM 23)
    patch = makePatch({
      harmonics: [1.0, 0.72, 0.56, 0.38, 0.26, 0.18, 0.12, 0.07],
      inharmonic: [],
      attack: 0.024, decay: 0.10, sustain: 0.86, release: 0.16,
      holdDecay: 0, brightDecay: 0.25, brightAttack: 0,
      vibRate: 4.8, vibCents: 4.0, vibDelay: 0.12,
      noiseLevel: 0.022, noiseDecay: 0.035, detuneCents: 5.5, detuneMix: 0.38, drive: 0,
    });
  } else if (program === 22) {
    // Harmonica (GM 22)
    patch = makePatch({
      harmonics: [1.0, 0.68, 0.74, 0.32, 0.42, 0.18, 0.14, 0.07],
      inharmonic: [],
      attack: 0.022, decay: 0.08, sustain: 0.88, release: 0.15,
      holdDecay: 0, brightDecay: 0.35, brightAttack: 0.018,
      vibRate: 5.4, vibCents: 10.0, vibDelay: 0.09,
      noiseLevel: 0.032, noiseDecay: 0.045, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 20) {
    // Organs
    patch = makePatch({
      harmonics: [1.0, 0.65, 0.45, 0.32, 0.18, 0.12, 0.08, 0.05],
      inharmonic: [],
      attack: 0.012, decay: 0.06, sustain: 0.92, release: 0.12,
      holdDecay: 0, brightDecay: 0.15, brightAttack: 0,
      vibRate: 5.6, vibCents: 4.0, vibDelay: 0.15,
      noiseLevel: 0.012, noiseDecay: 0.015, detuneCents: 2.0, detuneMix: 0.22, drive: 0,
    });
  } else if (program === 29 || program === 30) {
    // Overdriven / Distortion Guitar
    patch = makePatch({
      harmonics: [1.0, 0.65, 0.75, 0.45, 0.50, 0.30, 0.25, 0.16],
      inharmonic: [],
      attack: 0.005, decay: 0.22, sustain: 0.60, release: 0.18,
      holdDecay: 0.75, brightDecay: 1.5, brightAttack: 0,
      vibRate: 5.2, vibCents: 7.0, vibDelay: 0.15,
      noiseLevel: 0.03, noiseDecay: 0.012, detuneCents: 0, detuneMix: 0, drive: 1.4,
    });
  } else if (program <= 31) {
    // Acoustic / Clean Guitar
    patch = makePatch({
      harmonics: [1.0, 0.66, 0.44, 0.27, 0.17, 0.10, 0.06, 0.03],
      inharmonic: [],
      attack: 0.004, decay: 0.30, sustain: 0.38, release: 0.22,
      holdDecay: 1.65, brightDecay: 3.4, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.035, noiseDecay: 0.010, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 39) {
    // Bass
    patch = makePatch({
      harmonics: [1.0, 0.58, 0.30, 0.15, 0.07, 0.03, 0.015, 0],
      inharmonic: [],
      attack: 0.007, decay: 0.26, sustain: 0.52, release: 0.18,
      holdDecay: 1.15, brightDecay: 2.8, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.02, noiseDecay: 0.010, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program === 45 || program === 46) {
    // Pizzicato / Harp
    patch = makePatch({
      harmonics: [1.0, 0.58, 0.34, 0.18, 0.10, 0.05, 0.025, 0.01],
      inharmonic: [],
      attack: 0.004, decay: 0.25, sustain: 0.28, release: 0.26,
      holdDecay: 2.2, brightDecay: 3.8, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.03, noiseDecay: 0.010, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 44) {
    // Solo Bowed Strings: Violin (GM 40), Viola, Cello, Contrabass
    patch = makePatch({
      harmonics: [1.0, 0.70, 0.50, 0.36, 0.25, 0.17, 0.11, 0.07],
      inharmonic: [],
      attack: 0.052, decay: 0.12, sustain: 0.88, release: 0.22,
      holdDecay: 0, brightDecay: 0.20, brightAttack: 0.035,
      vibRate: 5.6, vibCents: 13.0, vibDelay: 0.10,
      noiseLevel: 0.024, noiseDecay: 0, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program === 47) {
    // Timpani
    patch = makePatch({
      harmonics: [1.0, 0.45, 0.20, 0.08, 0, 0, 0, 0],
      inharmonic: [],
      attack: 0.005, decay: 0.35, sustain: 0.18, release: 0.30,
      holdDecay: 2.8, brightDecay: 4.5, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.05, noiseDecay: 0.025, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 55) {
    // String Ensemble / Choir
    patch = makePatch({
      harmonics: [1.0, 0.64, 0.42, 0.28, 0.18, 0.11, 0.07, 0.04],
      inharmonic: [],
      attack: 0.11, decay: 0.18, sustain: 0.85, release: 0.34,
      holdDecay: 0, brightDecay: 0.15, brightAttack: 0.05,
      vibRate: 5.0, vibCents: 9.0, vibDelay: 0.14,
      noiseLevel: 0.015, noiseDecay: 0, detuneCents: 6.5, detuneMix: 0.42, drive: 0,
    });
  } else if (program <= 63) {
    // Brass: Trumpet 56, Trombone 57, Tuba 58, French Horn 60, Brass Section 61
    patch = makePatch({
      harmonics: [1.0, 0.86, 0.68, 0.48, 0.32, 0.20, 0.12, 0.06],
      inharmonic: [],
      attack: 0.036, decay: 0.12, sustain: 0.85, release: 0.17,
      holdDecay: 0, brightDecay: 0.35, brightAttack: 0.048,
      vibRate: 4.6, vibCents: 8.0, vibDelay: 0.14,
      noiseLevel: 0.022, noiseDecay: 0.035,
      detuneCents: program >= 61 ? 4.5 : 0, detuneMix: program >= 61 ? 0.30 : 0, drive: 0,
    });
  } else if (program === 71) {
    // Clarinet
    patch = makePatch({
      harmonics: [1.0, 0.10, 0.68, 0.08, 0.36, 0.05, 0.16, 0.03],
      inharmonic: [],
      attack: 0.026, decay: 0.10, sustain: 0.86, release: 0.14,
      holdDecay: 0, brightDecay: 0.25, brightAttack: 0.02,
      vibRate: 5.0, vibCents: 7.0, vibDelay: 0.12,
      noiseLevel: 0.028, noiseDecay: 0, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 70) {
    // Reed: Saxophone (GM 64..67), Oboe, Bassoon
    patch = makePatch({
      harmonics: [1.0, 0.82, 0.56, 0.34, 0.22, 0.13, 0.075, 0.04],
      inharmonic: [],
      attack: 0.028, decay: 0.10, sustain: 0.85, release: 0.15,
      holdDecay: 0, brightDecay: 0.30, brightAttack: 0.026,
      vibRate: 5.2, vibCents: 12.0, vibDelay: 0.10,
      noiseLevel: 0.030, noiseDecay: 0.040, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 79) {
    // Pipe: Flute 73, Recorder 74, Piccolo 72, Pan Flute 75
    patch = makePatch({
      harmonics: [1.0, 0.24, 0.14, 0.045, 0.02, 0.008, 0, 0],
      inharmonic: [],
      attack: 0.024, decay: 0.08, sustain: 0.88, release: 0.13,
      holdDecay: 0, brightDecay: 0.20, brightAttack: 0.015,
      vibRate: 5.0, vibCents: 5.5, vibDelay: 0.14,
      noiseLevel: 0.042, noiseDecay: 0, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else if (program <= 87) {
    // Synth Lead
    patch = makePatch({
      harmonics: [1.0, 0.60, 0.48, 0.32, 0.22, 0.14, 0.09, 0.05],
      inharmonic: [],
      attack: 0.010, decay: 0.14, sustain: 0.82, release: 0.16,
      holdDecay: 0, brightDecay: 0.4, brightAttack: 0,
      vibRate: 5.5, vibCents: 6.0, vibDelay: 0.16,
      noiseLevel: 0, noiseDecay: 0, detuneCents: 4.0, detuneMix: 0.28, drive: 0,
    });
  } else if (program <= 95) {
    // Synth Pad
    patch = makePatch({
      harmonics: [1.0, 0.45, 0.26, 0.14, 0.07, 0.03, 0.015, 0],
      inharmonic: [],
      attack: 0.14, decay: 0.22, sustain: 0.80, release: 0.42,
      holdDecay: 0, brightDecay: 0.25, brightAttack: 0.06,
      vibRate: 4.2, vibCents: 7.0, vibDelay: 0.18,
      noiseLevel: 0.012, noiseDecay: 0, detuneCents: 8.0, detuneMix: 0.45, drive: 0,
    });
  } else if (program <= 103) {
    // Synth FX
    patch = makePatch({
      harmonics: [1.0, 0.38, 0.24, 0.18, 0.10, 0.05, 0.02, 0],
      inharmonic: [],
      attack: 0.028, decay: 0.30, sustain: 0.55, release: 0.35,
      holdDecay: 0.7, brightDecay: 1.4, brightAttack: 0,
      vibRate: 4.8, vibCents: 10.0, vibDelay: 0.10,
      noiseLevel: 0.02, noiseDecay: 0.06, detuneCents: 6.0, detuneMix: 0.35, drive: 0,
    });
  } else if (program <= 111) {
    // Ethnic Plucked
    patch = makePatch({
      harmonics: [1.0, 0.74, 0.58, 0.42, 0.28, 0.18, 0.10, 0.05],
      inharmonic: [],
      attack: 0.004, decay: 0.24, sustain: 0.32, release: 0.22,
      holdDecay: 2.1, brightDecay: 2.8, brightAttack: 0,
      vibRate: 5.0, vibCents: 5.0, vibDelay: 0.10,
      noiseLevel: 0.04, noiseDecay: 0.012, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  } else {
    // Percussive / SFX
    patch = makePatch({
      harmonics: [1.0, 0.42, 0.24, 0.12, 0.05, 0, 0, 0],
      inharmonic: [],
      attack: 0.003, decay: 0.20, sustain: 0.18, release: 0.20,
      holdDecay: 3.8, brightDecay: 5.0, brightAttack: 0,
      vibRate: 0, vibCents: 0, vibDelay: 0,
      noiseLevel: 0.05, noiseDecay: 0.02, detuneCents: 0, detuneMix: 0, drive: 0,
    });
  }

  PATCH_CACHE.set(program, patch);
  return patch;
}

// ── Polyphonic Synthesizer Engine ────────────────────────────────────────────

interface ChannelState {
  program: number;
  volume: number;
  expression: number;
  pan: number;
  modulation: number;
  sustain: boolean;
  pitchBend: number;
  bendRange: number;
  rpnMsb: number;
  rpnLsb: number;
  gain: number;
  panL: number;
  panR: number;
  leftGain: number;
  rightGain: number;
}

function updateChannelDerived(c: ChannelState): void {
  c.gain = (c.volume / 127) * (c.expression / 127);
  const norm = Math.max(0, Math.min(1, c.pan <= 64 ? c.pan / 128 : 0.5 + (c.pan - 64) / 126));
  const angle = norm * FRAC_PI_2;
  c.panL = Math.cos(angle);
  c.panR = Math.sin(angle);
  const g = c.gain * MIDI_BASE_GAIN;
  c.leftGain = g * c.panL;
  c.rightGain = g * c.panR;
}

function createChannel(): ChannelState {
  const c: ChannelState = {
    program: 0,
    volume: 100,
    expression: 127,
    pan: 64,
    modulation: 0,
    sustain: false,
    pitchBend: 0,
    bendRange: 2,
    rpnMsb: 127,
    rpnLsb: 127,
    gain: 100 / 127,
    panL: Math.SQRT1_2,
    panR: Math.SQRT1_2,
    leftGain: (100 / 127) * MIDI_BASE_GAIN * Math.SQRT1_2,
    rightGain: (100 / 127) * MIDI_BASE_GAIN * Math.SQRT1_2,
  };
  updateChannelDerived(c);
  return c;
}

const enum EnvStage {
  Attack = 0,
  Decay = 1,
  Sustain = 2,
  Release = 3,
}

const enum DrumKind {
  None = 0,
  Kick = 1,
  Snare = 2,
  ClosedHat = 3,
  OpenHat = 4,
  Cymbal = 5,
  Tom = 6,
  Ping = 7,
}

function drumDurationSecs(note: number): number {
  if (note === 35 || note === 36) return 0.24;
  if (note >= 37 && note <= 40) return 0.19;
  if (note === 42 || note === 44) return 0.065;
  if (note === 46) return 0.34;
  if (note === 49 || note === 51 || note === 52 || note === 55 || note === 57 || note === 59) return 0.65;
  if (note === 41 || note === 43 || note === 45 || note === 47 || note === 48 || note === 50 || (note >= 60 && note <= 66)) return 0.22;
  return 0.16;
}

interface Voice {
  ch: number;
  note: number;
  velGain: number;
  patch: GmPatch;
  drum: DrumKind;
  drumFreq: number;
  stage: EnvStage;
  sustained: boolean;
  env: number;
  attackInc: number;
  decayDec: number;
  releaseMul: number;
  holdDecayMul: number;
  brightStep: number;
  brightStepMul: number;
  noiseEnv: number;
  noiseDecayMul: number;
  drumDecay1: number;
  drumDecay1Mul: number;
  drumDecay2: number;
  drumDecay2Mul: number;
  ageSecs: number;
  phase: number;
  phase2: number;
  inharmonicPhases: [number, number, number, number];
  baseFreqHz: number;
  basePhaseInc: number;
  basePhase2Inc: number;
  pitchModulated: boolean;
  lastBendSt: number;
  freqHz: number;
  phaseInc: number;
  phase2Inc: number;
  noiseLp: number;
  noiseHpPrev: number;
  alive: boolean;
}

function createMelodicVoice(ch: number, note: number, velocity: number, patch: GmPatch, sr: number): Voice {
  const dt = 1 / sr;
  const nyq = sr * 0.46;
  const rawFreq = NOTE_FREQ[note & 127];
  const baseFreqHz = Math.max(16, Math.min(nyq, rawFreq));
  const basePhaseInc = (TAU * baseFreqHz) / sr;
  const basePhase2Inc = patch.detuneMix > 0 ? (TAU * Math.min(nyq, baseFreqHz * patch.detuneRatio)) / sr : basePhaseInc;
  const velGain = Math.pow(velocity / 127, 1.25);
  const releaseMul = Math.pow(SILENCE_THRESHOLD, 1 / Math.max(1, patch.release * sr));
  const holdDecayMul = patch.holdDecay > 0 ? Math.exp(-patch.holdDecay * dt) : 1;
  const brightStepMul = patch.brightDecay > 0 ? Math.exp(-patch.brightDecay * dt) : 1;
  const noiseDecayMul = patch.noiseDecay > 0 ? Math.exp(-dt / patch.noiseDecay) : 1;
  return {
    ch,
    note,
    velGain,
    patch,
    drum: DrumKind.None,
    drumFreq: 0,
    stage: EnvStage.Attack,
    sustained: false,
    env: 0,
    attackInc: dt / Math.max(0.002, patch.attack),
    decayDec: ((1 - patch.sustain) * dt) / Math.max(0.005, patch.decay),
    releaseMul,
    holdDecayMul,
    brightStep: 1,
    brightStepMul,
    noiseEnv: 1,
    noiseDecayMul,
    drumDecay1: 1,
    drumDecay1Mul: 1,
    drumDecay2: 1,
    drumDecay2Mul: 1,
    ageSecs: 0,
    phase: 0,
    phase2: 0,
    inharmonicPhases: [0, 0, 0, 0],
    baseFreqHz,
    basePhaseInc,
    basePhase2Inc,
    pitchModulated: false,
    lastBendSt: 0,
    freqHz: baseFreqHz,
    phaseInc: basePhaseInc,
    phase2Inc: basePhase2Inc,
    noiseLp: 0,
    noiseHpPrev: 0,
    alive: true,
  };
}

function createDrumVoice(ch: number, note: number, velocity: number, sr: number): Voice {
  const dt = 1 / sr;
  let drum = DrumKind.Ping;
  let drumFreq = 440;
  const dur = drumDurationSecs(note);
  let phaseInc = 0;
  let phase2Inc = 0;
  let drumDecay1Mul = 1;
  let drumDecay2Mul = 1;

  if (note === 35 || note === 36) {
    drum = DrumKind.Kick;
    drumDecay1Mul = Math.exp(-28 * dt);
  } else if (note >= 37 && note <= 40) {
    drum = DrumKind.Snare;
    drumDecay1Mul = Math.exp(-40 * dt);
    drumDecay2Mul = Math.exp(-22 * dt);
  } else if (note === 42 || note === 44) {
    drum = DrumKind.ClosedHat;
  } else if (note === 46) {
    drum = DrumKind.OpenHat;
    phaseInc = (TAU * 6100) / sr;
  } else if (note === 49 || note === 51 || note === 52 || note === 55 || note === 57 || note === 59) {
    drum = DrumKind.Cymbal;
    phaseInc = (TAU * 5200) / sr;
    phase2Inc = (TAU * 7830) / sr;
  } else if (note === 41 || note === 43 || note === 45 || note === 47 || note === 48 || note === 50 || (note >= 60 && note <= 66)) {
    drum = DrumKind.Tom;
    const tomTable: Record<number, number> = { 41: 85, 43: 100, 45: 120, 47: 145, 48: 175, 50: 210 };
    drumFreq = tomTable[note] ?? (160 + (note - 60) * 28);
    drumDecay1Mul = Math.exp(-18 * dt);
  } else {
    drumFreq = Math.max(220, Math.min(4000, NOTE_FREQ[note & 127]));
    phaseInc = (TAU * drumFreq) / sr;
    phase2Inc = (TAU * Math.min(sr * 0.45, drumFreq * 1.503)) / sr;
  }

  return {
    ch,
    note,
    velGain: Math.pow(velocity / 127, 1.2),
    patch: patchForProgram(0),
    drum,
    drumFreq,
    stage: EnvStage.Release,
    sustained: false,
    env: 1,
    attackInc: 0,
    decayDec: 0,
    releaseMul: Math.pow(SILENCE_THRESHOLD, 1 / Math.max(1, dur * sr)),
    holdDecayMul: 1,
    brightStep: 1,
    brightStepMul: 1,
    noiseEnv: 1,
    noiseDecayMul: 1,
    drumDecay1: 1,
    drumDecay1Mul,
    drumDecay2: 1,
    drumDecay2Mul,
    ageSecs: 0,
    phase: 0,
    phase2: 0,
    inharmonicPhases: [0, 0, 0, 0],
    baseFreqHz: 150,
    basePhaseInc: phaseInc,
    basePhase2Inc: phase2Inc,
    pitchModulated: false,
    lastBendSt: 0,
    freqHz: 150,
    phaseInc,
    phase2Inc,
    noiseLp: 0,
    noiseHpPrev: 0,
    alive: true,
  };
}

function startRelease(v: Voice, fastSecs: number | null, sr: number): void {
  if (v.drum !== DrumKind.None) return;
  v.sustained = false;
  v.stage = EnvStage.Release;
  if (fastSecs !== null) {
    v.releaseMul = Math.pow(SILENCE_THRESHOLD, 1 / Math.max(1, fastSecs * sr));
  }
}

function updateVoicePitch(v: Voice, ch: ChannelState, sr: number): void {
  if (v.drum !== DrumKind.None) return;
  const bendSt = ch.pitchBend * ch.bendRange;
  const vibDepth = v.patch.vibCents + (ch.modulation / 127) * 35;
  const vibActive = vibDepth > 0 && v.ageSecs > v.patch.vibDelay;
  if (bendSt === 0 && !vibActive) {
    if (v.pitchModulated) {
      v.freqHz = v.baseFreqHz;
      v.phaseInc = v.basePhaseInc;
      v.phase2Inc = v.basePhase2Inc;
      v.pitchModulated = false;
      v.lastBendSt = 0;
    }
    return;
  }
  if (!vibActive && v.pitchModulated && bendSt === v.lastBendSt) {
    return;
  }
  let vibCents = 0;
  if (vibActive) {
    const ramp = Math.min(1, (v.ageSecs - v.patch.vibDelay) / 0.14);
    const rate = v.patch.vibRate > 0 ? v.patch.vibRate : 5.2;
    vibCents = Math.sin(TAU * rate * v.ageSecs) * vibDepth * ramp;
  }
  const semitones = (v.note - 69) + bendSt + vibCents / 100;
  const nyq = sr * 0.46;
  v.freqHz = Math.max(16, Math.min(nyq, 440 * Math.pow(2, semitones / 12)));
  v.phaseInc = (TAU * v.freqHz) / sr;
  if (v.patch.detuneMix > 0) {
    v.phase2Inc = (TAU * Math.min(nyq, v.freqHz * v.patch.detuneRatio)) / sr;
  }
  v.pitchModulated = true;
  v.lastBendSt = bendSt;
}

function sampleDrum(v: Voice, dt: number, tauOverSr: number, noise: number): number {
  const t = v.ageSecs;
  v.ageSecs += dt;
  v.env *= v.releaseMul;
  if (v.env < SILENCE_THRESHOLD) {
    v.alive = false;
    return 0;
  }
  const hpNoise = noise - v.noiseHpPrev;
  v.noiseHpPrev = noise * 0.85;

  let raw = 0;
  switch (v.drum) {
    case DrumKind.Kick: {
      const f = 48 + 120 * v.drumDecay1;
      v.drumDecay1 *= v.drumDecay1Mul;
      let p = v.phase + f * tauOverSr;
      if (p >= TAU) p -= TAU;
      v.phase = p;
      const click = t < 0.006 ? noise * 0.25 : 0;
      raw = (Math.sin(p) * 1.15 + click) * v.env;
      break;
    }
    case DrumKind.Snare: {
      const f = 185 + 45 * v.drumDecay1;
      v.drumDecay1 *= v.drumDecay1Mul;
      const bodyEnv = v.drumDecay2;
      v.drumDecay2 *= v.drumDecay2Mul;
      let p = v.phase + f * tauOverSr;
      if (p >= TAU) p -= TAU;
      v.phase = p;
      raw = Math.sin(p) * bodyEnv * 0.65 + hpNoise * 0.55 * v.env;
      break;
    }
    case DrumKind.ClosedHat:
      raw = hpNoise * 0.45 * v.env;
      break;
    case DrumKind.OpenHat: {
      let p = v.phase + v.phaseInc;
      if (p >= TAU) p -= TAU;
      v.phase = p;
      raw = (hpNoise * 0.38 + Math.sin(p) * 0.10) * v.env;
      break;
    }
    case DrumKind.Cymbal: {
      let p = v.phase + v.phaseInc;
      if (p >= TAU) p -= TAU;
      v.phase = p;
      let p2 = v.phase2 + v.phase2Inc;
      if (p2 >= TAU) p2 -= TAU;
      v.phase2 = p2;
      raw = (hpNoise * 0.34 + (Math.sin(p) + Math.sin(p2)) * 0.08) * v.env;
      break;
    }
    case DrumKind.Tom: {
      const f = v.drumFreq * (0.78 + 0.52 * v.drumDecay1);
      v.drumDecay1 *= v.drumDecay1Mul;
      let p = v.phase + f * tauOverSr;
      if (p >= TAU) p -= TAU;
      v.phase = p;
      raw = Math.sin(p) * v.env;
      break;
    }
    case DrumKind.Ping: {
      let p = v.phase + v.phaseInc;
      if (p >= TAU) p -= TAU;
      v.phase = p;
      let p2 = v.phase2 + v.phase2Inc;
      if (p2 >= TAU) p2 -= TAU;
      v.phase2 = p2;
      raw = (Math.sin(p) * 0.7 + Math.sin(p2) * 0.3) * v.env;
      break;
    }
    default:
      break;
  }
  return raw * v.velGain;
}

function sampleMelodic(
  v: Voice,
  dt: number,
  tauOverSr: number,
  nyquistLimit: number,
  aaStart: number,
  aaInv: number,
  nextNoise: () => number,
): number {
  const patch = v.patch;
  if (v.stage === EnvStage.Attack) {
    v.env += v.attackInc;
    if (v.env >= 1) {
      v.env = 1;
      v.stage = EnvStage.Decay;
    }
  } else if (v.stage === EnvStage.Decay) {
    v.env -= v.decayDec;
    if (v.env <= patch.sustain) {
      v.env = patch.sustain;
      v.stage = EnvStage.Sustain;
    }
    v.env *= v.holdDecayMul;
  } else if (v.stage === EnvStage.Sustain) {
    v.env *= v.holdDecayMul;
    if (v.env < SILENCE_THRESHOLD) {
      v.alive = false;
      return 0;
    }
  } else {
    v.env *= v.releaseMul;
    if (v.env < SILENCE_THRESHOLD) {
      v.alive = false;
      return 0;
    }
  }

  const t = v.ageSecs;
  v.ageSecs += dt;

  const brightEnv = patch.brightAttack > 0 && t < patch.brightAttack ? 0.35 + t * patch.brightAttackInv : 1;
  const brightStep = v.brightStep;
  v.brightStep = brightStep * v.brightStepMul;

  let sig = 0;
  const freqHz = v.freqHz;
  if (patch.inharmonic.length > 0) {
    let bPow = 1;
    const inharm = patch.inharmonic;
    const phases = v.inharmonicPhases;
    for (let i = 0; i < inharm.length; i++) {
      const pair = inharm[i];
      const pf = freqHz * pair[0];
      if (pf < nyquistLimit) {
        let p = phases[i] + pf * tauOverSr;
        if (p >= TAU) p -= TAU;
        phases[i] = p;
        const aa = pf <= aaStart ? 1 : (nyquistLimit - pf) * aaInv;
        sig += Math.sin(p) * pair[1] * bPow * aa;
      }
      bPow *= brightStep;
    }
  } else {
    let p = v.phase + v.phaseInc;
    if (p >= TAU) p -= TAU;
    v.phase = p;
    const s1 = Math.sin(p);
    const c1 = Math.cos(p);
    const twoC1 = 2 * c1;
    let sPrev2 = 0;
    let sPrev1 = s1;
    let bPow = brightStep;
    const harmonics = patch.harmonics;
    const maxH = patch.maxHarmonic;

    if (maxH > 0) {
      const amp0 = harmonics[0];
      if (amp0 > 0 && freqHz < nyquistLimit) {
        const aa0 = freqHz <= aaStart ? 1 : (nyquistLimit - freqHz) * aaInv;
        sig += s1 * amp0 * aa0;
      }
      if (freqHz * maxH <= aaStart) {
        for (let idx = 1; idx < maxH; idx++) {
          const sK = twoC1 * sPrev1 - sPrev2;
          sPrev2 = sPrev1;
          sPrev1 = sK;
          const amp = harmonics[idx];
          if (amp > 0) sig += sK * amp * bPow * brightEnv;
          bPow *= brightStep;
        }
      } else {
        for (let idx = 1; idx < maxH; idx++) {
          const hf = freqHz * (idx + 1);
          if (hf >= nyquistLimit) break;
          const sK = twoC1 * sPrev1 - sPrev2;
          sPrev2 = sPrev1;
          sPrev1 = sK;
          const amp = harmonics[idx];
          if (amp > 0) {
            const aa = hf <= aaStart ? 1 : (nyquistLimit - hf) * aaInv;
            sig += sK * amp * bPow * brightEnv * aa;
          }
          bPow *= brightStep;
        }
      }
    }

    if (patch.detuneMix > 0) {
      let p2 = v.phase2 + v.phase2Inc;
      if (p2 >= TAU) p2 -= TAU;
      v.phase2 = p2;
      const d1 = Math.sin(p2);
      const dc1 = Math.cos(p2);
      const d2 = 2 * dc1 * d1;
      const d3 = 2 * dc1 * d2 - d1;
      let detuned = d1 * harmonics[0];
      if (freqHz * 2 < nyquistLimit && harmonics.length > 1) {
        detuned += d2 * harmonics[1] * brightStep;
      }
      if (freqHz * 3 < nyquistLimit && harmonics.length > 2) {
        detuned += d3 * harmonics[2] * brightStep * brightStep;
      }
      sig = (sig + detuned * patch.detuneMix) * patch.detuneNorm;
    }
  }

  sig *= patch.norm;

  if (patch.noiseLevel > 0 && v.noiseEnv > 0.01) {
    v.noiseLp += 0.22 * (nextNoise() - v.noiseLp);
    sig += v.noiseLp * patch.noiseLevel * v.noiseEnv;
    v.noiseEnv *= v.noiseDecayMul;
  }

  if (patch.drive > 0) {
    sig = Math.tanh(sig * patch.driveScale) * patch.driveNorm;
  }

  return sig * v.env * v.velGain;
}

function softLimit(x: number): number {
  const a = Math.abs(x);
  if (a <= 0.85) return x;
  return Math.sign(x) * (0.85 + 0.14 * Math.tanh((a - 0.85) / 0.14));
}

const PROBE_NOTE_STATE = new Uint8Array(16 * 128);

/**
 * Fast SMF duration probe in seconds without synthesizing any PCM samples.
 * Parses SMF tracks, tempo map, SMPTE division, sustain pedal, and EOT tail
 * trimming in <1 ms; returns `null` for invalid or note-less inputs.
 */
export function probeMidiDuration(input: ArrayBuffer | Uint8Array): number | null {
  let parsed: ParsedMidi;
  try {
    parsed = parseSmf(toBytes(input));
  } catch {
    return null;
  }

  const ticksToSecs = (dt: number, tempoUs: number): number =>
    parsed.smpteTicksPerSec !== null
      ? dt / parsed.smpteTicksPerSec
      : (dt * tempoUs) / (1_000_000 * parsed.tpqn);

  let currentTempoUs = 500_000;
  let lastTick = 0;
  let currentSecs = 0;
  let hasAnyNote = false;
  let lastMusicalSecs = 0;
  let tailEndSecs = 0;

  const chProg = new Uint8Array(16);
  const chSustain = new Uint8Array(16);
  const noteState = PROBE_NOTE_STATE;
  noteState.fill(0);

  for (let i = 0; i < parsed.events.length; i++) {
    const ev = parsed.events[i];
    const dt = Math.max(0, ev.tick - lastTick);
    currentSecs += ticksToSecs(dt, currentTempoUs);
    lastTick = ev.tick;

    if (ev.type === EvType.Tempo) {
      currentTempoUs = ev.a;
      continue;
    }
    if (currentSecs > MAX_MIDI_DURATION_SECS) break;

    const ch = ev.ch;
    const base = ch << 7;
    switch (ev.type) {
      case EvType.ProgramChange:
        chProg[ch] = ev.a;
        break;
      case EvType.ControlChange:
        if (ev.a === 64) {
          if (currentSecs > lastMusicalSecs) lastMusicalSecs = currentSecs;
          const down = ev.b >= 64 ? 1 : 0;
          if (chSustain[ch] && !down) {
            const rel = patchForProgram(chProg[ch]).release;
            for (let n = 0; n < 128; n++) {
              if (noteState[base + n] === 2) {
                noteState[base + n] = 0;
                const end = currentSecs + rel;
                if (end > tailEndSecs) tailEndSecs = end;
              }
            }
          }
          chSustain[ch] = down;
        } else if (ev.a === 120) {
          if (currentSecs > lastMusicalSecs) lastMusicalSecs = currentSecs;
          for (let n = 0; n < 128; n++) {
            if (noteState[base + n] !== 0) {
              noteState[base + n] = 0;
              const end = currentSecs + 0.005;
              if (end > tailEndSecs) tailEndSecs = end;
            }
          }
        } else if (ev.a === 121) {
          if (chSustain[ch]) {
            chSustain[ch] = 0;
            const rel = patchForProgram(chProg[ch]).release;
            for (let n = 0; n < 128; n++) {
              if (noteState[base + n] === 2) {
                noteState[base + n] = 0;
                const end = currentSecs + rel;
                if (end > tailEndSecs) tailEndSecs = end;
              }
            }
          }
        } else if (ev.a === 123) {
          if (currentSecs > lastMusicalSecs) lastMusicalSecs = currentSecs;
          const rel = patchForProgram(chProg[ch]).release;
          for (let n = 0; n < 128; n++) {
            if (noteState[base + n] !== 0) {
              noteState[base + n] = 0;
              const end = currentSecs + rel;
              if (end > tailEndSecs) tailEndSecs = end;
            }
          }
        }
        break;
      case EvType.NoteOff:
        if (currentSecs > lastMusicalSecs) lastMusicalSecs = currentSecs;
        if (ch !== 9 && noteState[base + (ev.a & 127)] === 1) {
          if (chSustain[ch]) {
            noteState[base + (ev.a & 127)] = 2;
          } else {
            noteState[base + (ev.a & 127)] = 0;
            const end = currentSecs + patchForProgram(chProg[ch]).release;
            if (end > tailEndSecs) tailEndSecs = end;
          }
        }
        break;
      case EvType.NoteOn:
        hasAnyNote = true;
        if (currentSecs > lastMusicalSecs) lastMusicalSecs = currentSecs;
        if (ch === 9) {
          const end = currentSecs + drumDurationSecs(ev.a);
          if (end > tailEndSecs) tailEndSecs = end;
        } else {
          noteState[base + (ev.a & 127)] = 1;
        }
        break;
      default:
        break;
    }
  }

  if (!hasAnyNote) return null;

  const eotDt = Math.max(0, parsed.eotTick - lastTick);
  const eotSecs = Math.min(MAX_MIDI_DURATION_SECS, currentSecs + ticksToSecs(eotDt, currentTempoUs));

  const minEndSecs =
    eotSecs > lastMusicalSecs && eotSecs - lastMusicalSecs <= MAX_PRESERVED_EOT_TAIL_SECS
      ? Math.min(MAX_MIDI_DURATION_SECS, eotSecs)
      : Math.min(MAX_MIDI_DURATION_SECS, lastMusicalSecs);

  const autoReleaseSecs =
    eotSecs > lastMusicalSecs && eotSecs - lastMusicalSecs <= 4
      ? Math.min(MAX_MIDI_DURATION_SECS, eotSecs)
      : Math.min(MAX_MIDI_DURATION_SECS, lastMusicalSecs + 1);

  for (let ch = 0; ch < 16; ch++) {
    if (ch === 9) continue;
    const base = ch << 7;
    let anyHeld = false;
    for (let n = 0; n < 128; n++) {
      if (noteState[base + n] !== 0) {
        anyHeld = true;
        break;
      }
    }
    if (anyHeld) {
      const end = autoReleaseSecs + patchForProgram(chProg[ch]).release;
      if (end > tailEndSecs) tailEndSecs = end;
    }
  }

  const duration = Math.min(MAX_MIDI_DURATION_SECS, Math.max(minEndSecs, tailEndSecs));
  return duration > 0 ? duration : null;
}

interface MidiSynthSession {
  /** Runs synthesis blocks until complete (`false`) or `deadlineMs` reached (`true`). */
  run(deadlineMs: number, minVoiceSamples?: number): boolean;
  /** Finalizes fade-out and returns PCM views (zero-copy when `trimCopy` is false or exact fit). */
  finish(trimCopy: boolean): DecodedMidiPcm;
}

function createMidiSynth(
  input: ArrayBuffer | Uint8Array,
  sampleRate = MIDI_DEFAULT_SAMPLE_RATE,
): MidiSynthSession {
  const parsed = parseSmf(toBytes(input));
  const sr =
    Number.isFinite(sampleRate) && sampleRate > 0
      ? Math.max(MIN_SAMPLE_RATE, Math.min(MAX_SAMPLE_RATE, Math.round(sampleRate)))
      : MIDI_DEFAULT_SAMPLE_RATE;
  const maxFrames = Math.round(MAX_MIDI_DURATION_SECS * sr);

  const ticksToSecs = (dt: number, tempoUs: number): number =>
    parsed.smpteTicksPerSec !== null
      ? dt / parsed.smpteTicksPerSec
      : (dt * tempoUs) / (1_000_000 * parsed.tpqn);

  const timed: TimedMidiEvent[] = [];
  let currentTempoUs = 500_000;
  let lastTick = 0;
  let currentSecs = 0;
  let hasAnyNote = false;
  let lastMusicalSample = 0;

  for (const ev of parsed.events) {
    const dt = Math.max(0, ev.tick - lastTick);
    currentSecs += ticksToSecs(dt, currentTempoUs);
    lastTick = ev.tick;

    if (ev.type === EvType.Tempo) {
      currentTempoUs = ev.a;
      continue;
    }
    if (currentSecs > MAX_MIDI_DURATION_SECS) break;
    const sample = Math.round(currentSecs * sr);
    if (sample >= maxFrames) break;
    if (ev.type === EvType.NoteOn) hasAnyNote = true;
    const item: TimedMidiEvent = { sample, type: ev.type, ch: ev.ch, a: ev.a, b: ev.b };
    if (isMusicalBoundary(item) && sample > lastMusicalSample) {
      lastMusicalSample = sample;
    }
    timed.push(item);
  }

  if (!hasAnyNote) throw new Error('MIDI file contains no playable notes');

  const eotDt = Math.max(0, parsed.eotTick - lastTick);
  const eotSecs = Math.min(MAX_MIDI_DURATION_SECS, currentSecs + ticksToSecs(eotDt, currentTempoUs));
  const eotSample = Math.round(eotSecs * sr);

  const maxPreservedTail = Math.round(MAX_PRESERVED_EOT_TAIL_SECS * sr);
  const minEndSample =
    eotSample > lastMusicalSample && eotSample - lastMusicalSample <= maxPreservedTail
      ? Math.min(maxFrames, eotSample)
      : Math.min(maxFrames, lastMusicalSample);

  const maxDanglingHold = Math.round(4 * sr);
  const autoReleaseSample =
    eotSample > lastMusicalSample && eotSample - lastMusicalSample <= maxDanglingHold
      ? Math.min(maxFrames, eotSample)
      : Math.min(maxFrames, lastMusicalSample + sr);

  const channels: ChannelState[] = Array.from({ length: 16 }, createChannel);
  const voices: Voice[] = [];

  let cap = Math.min(maxFrames, Math.max(Math.round(sr * 0.5), minEndSample + Math.round(sr * 0.6)));
  let left = new Float32Array(cap);
  let right = new Float32Array(cap);
  const ensureCapacity = (needed: number) => {
    if (needed <= cap) return;
    let nextCap = cap;
    while (nextCap < needed) nextCap = Math.min(maxFrames, nextCap * 2);
    const nl = new Float32Array(nextCap);
    const nr = new Float32Array(nextCap);
    nl.set(left);
    nr.set(right);
    left = nl;
    right = nr;
    cap = nextCap;
  };

  const dt = 1 / sr;
  const tauOverSr = TAU / sr;
  const nyquistLimit = sr * 0.46;
  const aaStart = nyquistLimit * 0.88;
  const aaInv = 1 / (nyquistLimit * 0.12);
  let rng = 0x12345678 | 0;
  const nextNoise = (): number => {
    let x = rng;
    x ^= x << 13;
    x ^= x >>> 17;
    x ^= x << 5;
    rng = x | 0;
    return rng / 2_147_483_648;
  };

  let frameIdx = 0;
  let evIdx = 0;
  let autoReleased = false;

  const run = (deadlineMs: number, minVoiceSamples = 65_536): boolean => {
    let voiceSamplesInSlice = 0;
    let sinceCheck = 0;
    const bounded = deadlineMs < Infinity;
    while (frameIdx < maxFrames) {
      if (bounded && voiceSamplesInSlice >= minVoiceSamples && sinceCheck >= 8192) {
        sinceCheck = 0;
        if (performance.now() >= deadlineMs) return true;
      }
      while (evIdx < timed.length && timed[evIdx].sample <= frameIdx) {
        const ev = timed[evIdx++];
        const ch = channels[ev.ch];
        switch (ev.type) {
          case EvType.ProgramChange:
            ch.program = ev.a;
            break;
          case EvType.ControlChange:
            switch (ev.a) {
              case 1: ch.modulation = ev.b; break;
              case 6:
                if (ch.rpnMsb === 0 && ch.rpnLsb === 0) {
                  ch.bendRange = Math.max(1, Math.min(24, ev.b));
                }
                break;
              case 7: ch.volume = ev.b; updateChannelDerived(ch); break;
              case 10: ch.pan = ev.b; updateChannelDerived(ch); break;
              case 11: ch.expression = ev.b; updateChannelDerived(ch); break;
              case 64: {
                const down = ev.b >= 64;
                const wasDown = ch.sustain;
                ch.sustain = down;
                if (wasDown && !down) {
                  for (const v of voices) {
                    if (v.ch === ev.ch && v.sustained) startRelease(v, null, sr);
                  }
                }
                break;
              }
              case 100: ch.rpnLsb = ev.b; break;
              case 101: ch.rpnMsb = ev.b; break;
              case 120:
                for (const v of voices) {
                  if (v.ch === ev.ch) startRelease(v, 0.005, sr);
                }
                break;
              case 121:
                ch.expression = 127;
                ch.modulation = 0;
                ch.pitchBend = 0;
                updateChannelDerived(ch);
                if (ch.sustain) {
                  ch.sustain = false;
                  for (const v of voices) {
                    if (v.ch === ev.ch && v.sustained) startRelease(v, null, sr);
                  }
                }
                break;
              case 123:
                for (const v of voices) {
                  if (v.ch === ev.ch && v.stage !== EnvStage.Release) startRelease(v, null, sr);
                }
                break;
            }
            break;
          case EvType.PitchBend:
            ch.pitchBend = Math.max(-1, Math.min(1, ev.a / 8192));
            break;
          case EvType.NoteOff:
            for (const v of voices) {
              if (v.ch === ev.ch && v.note === ev.a && v.stage !== EnvStage.Release) {
                if (ch.sustain) v.sustained = true;
                else startRelease(v, null, sr);
              }
            }
            break;
          case EvType.NoteOn: {
            if (ev.ch !== 9) {
              for (const v of voices) {
                if (v.ch === ev.ch && v.note === ev.a && v.stage !== EnvStage.Release) {
                  startRelease(v, 0.015, sr);
                }
              }
            }
            if (voices.length >= MAX_MIDI_VOICES) {
              let stealIdx = 0;
              let bestRel = voices[0].stage !== EnvStage.Release ? 1 : 0;
              let bestEnv = voices[0].env;
              for (let i = 1; i < voices.length; i++) {
                const rel = voices[i].stage !== EnvStage.Release ? 1 : 0;
                if (rel < bestRel || (rel === bestRel && voices[i].env < bestEnv)) {
                  stealIdx = i;
                  bestRel = rel;
                  bestEnv = voices[i].env;
                }
              }
              voices[stealIdx] = voices[voices.length - 1];
              voices.pop();
            }
            const voice =
              ev.ch === 9
                ? createDrumVoice(ev.ch, ev.a, ev.b, sr)
                : createMelodicVoice(ev.ch, ev.a, ev.b, patchForProgram(ch.program), sr);
            updateVoicePitch(voice, ch, sr);
            voices.push(voice);
            break;
          }
          default:
            break;
        }
      }

      if (evIdx >= timed.length) {
        if (!autoReleased && frameIdx >= autoReleaseSample) {
          autoReleased = true;
          for (const c of channels) c.sustain = false;
          for (const v of voices) {
            if (v.stage !== EnvStage.Release) startRelease(v, null, sr);
          }
        }
        if (voices.length === 0 && frameIdx >= minEndSample) break;
      }

      let blockEnd = Math.min(maxFrames, frameIdx + CONTROL_BLOCK_SAMPLES);
      if (evIdx < timed.length) {
        blockEnd = Math.min(blockEnd, timed[evIdx].sample);
      } else {
        if (!autoReleased && autoReleaseSample > frameIdx) {
          blockEnd = Math.min(blockEnd, autoReleaseSample);
        }
        if (voices.length === 0 && minEndSample > frameIdx) {
          blockEnd = Math.min(blockEnd, minEndSample);
        }
      }
      const blockLen = Math.max(0, blockEnd - frameIdx);
      if (blockLen === 0) continue;

      ensureCapacity(blockEnd);

      if (voices.length === 0) {
        frameIdx = blockEnd;
        continue;
      }

      const vLen = voices.length;
      for (let i = 0; i < vLen; i++) {
        updateVoicePitch(voices[i], channels[voices[i].ch], sr);
      }

      for (let f = frameIdx; f < blockEnd; f++) {
        let sumL = 0;
        let sumR = 0;
        for (let i = 0; i < vLen; i++) {
          const v = voices[i];
          if (!v.alive) continue;
          const s =
            v.drum !== DrumKind.None
              ? sampleDrum(v, dt, tauOverSr, nextNoise())
              : sampleMelodic(v, dt, tauOverSr, nyquistLimit, aaStart, aaInv, nextNoise);
          if (!v.alive) continue;
          const chState = channels[v.ch];
          sumL += s * chState.leftGain;
          sumR += s * chState.rightGain;
        }
        left[f] = softLimit(sumL);
        right[f] = softLimit(sumR);
      }

      // Compact dead voices in-place
      const work = vLen * blockLen;
      voiceSamplesInSlice += work;
      sinceCheck += work;
      let write = 0;
      for (let read = 0; read < vLen; read++) {
        if (voices[read].alive) voices[write++] = voices[read];
      }
      voices.length = write;
      frameIdx = blockEnd;
    }
    return false;
  };

  const finish = (trimCopy: boolean): DecodedMidiPcm => {
    if (frameIdx === 0) throw new Error('MIDI synthesis produced zero audio frames');

    if (frameIdx >= maxFrames) {
      const fadeFrames = Math.min(frameIdx, Math.floor(sr / 20));
      const start = frameIdx - fadeFrames;
      for (let i = 0; i < fadeFrames; i++) {
        const k = 1 - i / fadeFrames;
        left[start + i] *= k;
        right[start + i] *= k;
      }
    }

    const outLeft =
      frameIdx === left.length
        ? left
        : !trimCopy || left.length - frameIdx <= (left.length >>> 3)
          ? left.subarray(0, frameIdx)
          : left.slice(0, frameIdx);
    const outRight =
      frameIdx === right.length
        ? right
        : !trimCopy || right.length - frameIdx <= (right.length >>> 3)
          ? right.subarray(0, frameIdx)
          : right.slice(0, frameIdx);

    return {
      left: outLeft,
      right: outRight,
      sampleRate: sr,
      duration: frameIdx / sr,
    };
  };

  return { run, finish };
}

/**
 * Parse a Standard MIDI File (`.mid`/`.midi`) and synthesize stereo `Float32Array` PCM.
 */
export function decodeMidiPcm(
  input: ArrayBuffer | Uint8Array,
  sampleRate = MIDI_DEFAULT_SAMPLE_RATE,
): DecodedMidiPcm {
  const synth = createMidiSynth(input, sampleRate);
  synth.run(Infinity);
  return synth.finish(true);
}

let asyncMidiQueue: Promise<void> = Promise.resolve();

function synthesizeMidiAsync(
  input: ArrayBuffer | Uint8Array,
  sampleRate: number,
  sliceMs: number,
  trimCopy: boolean,
): Promise<DecodedMidiPcm | null> {
  const runTask = async (): Promise<DecodedMidiPcm | null> => {
    let synth: MidiSynthSession;
    try {
      synth = createMidiSynth(input, sampleRate);
    } catch {
      return null;
    }
    const budget = Number.isFinite(sliceMs) && sliceMs > 0 ? sliceMs : ASYNC_SYNTH_SLICE_MS;
    const minVoiceSamples = budget < 4 ? 16_384 : 65_536;
    let sliceStart = performance.now();
    while (synth.run(sliceStart + budget, minVoiceSamples)) {
      await new Promise<void>(resolve => setTimeout(resolve, 0));
      sliceStart = performance.now();
    }
    try {
      return synth.finish(trimCopy);
    } catch {
      return null;
    }
  };
  const result = asyncMidiQueue.then(runTask, runTask);
  asyncMidiQueue = result.then(() => undefined, () => undefined);
  return result;
}

/**
 * Non-blocking chunked SMF synthesizer that yields back to the event loop every
 * ~8 ms via `setTimeout(0)` (works under strict CSP and sandboxed iframes).
 * Returns `null` on invalid or note-less MIDI data.
 */
export function decodeMidiPcmAsync(
  input: ArrayBuffer | Uint8Array,
  sampleRate = MIDI_DEFAULT_SAMPLE_RATE,
  sliceMs = ASYNC_SYNTH_SLICE_MS,
): Promise<DecodedMidiPcm | null> {
  return synthesizeMidiAsync(input, sampleRate, sliceMs, true);
}

/**
 * Decode a Standard MIDI File asynchronously into a stereo Web Audio `AudioBuffer`
 * without blocking the main thread. Returns `null` for invalid or note-less MIDI.
 */
export async function decodeMidiToAudioBuffer(
  ctx: Pick<AudioContext, 'createBuffer' | 'sampleRate'>,
  input: ArrayBuffer | Uint8Array,
): Promise<AudioBuffer | null> {
  const pcm = await synthesizeMidiAsync(
    input,
    ctx.sampleRate || MIDI_DEFAULT_SAMPLE_RATE,
    ASYNC_SYNTH_SLICE_MS,
    false,
  );
  if (!pcm) return null;
  const buffer = ctx.createBuffer(2, pcm.left.length, pcm.sampleRate);
  buffer.getChannelData(0).set(pcm.left);
  buffer.getChannelData(1).set(pcm.right);
  return buffer;
}
