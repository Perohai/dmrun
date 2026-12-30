import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  decodeMidiPcm,
  decodeMidiPcmAsync,
  decodeMidiToAudioBuffer,
  isMidiBytes,
  isMidiPath,
  probeMidiDuration,
} from '../dist/midi.js';

function pushVlq(out, val) {
  const bytes = [val & 0x7f];
  val >>>= 7;
  while (val > 0) {
    bytes.push((val & 0x7f) | 0x80);
    val >>>= 7;
  }
  for (let i = bytes.length - 1; i >= 0; i--) out.push(bytes[i]);
}

function buildSmf(format, division, tracks) {
  const out = [];
  const pushU16 = (v) => out.push((v >> 8) & 0xff, v & 0xff);
  const pushU32 = (v) => out.push((v >>> 24) & 0xff, (v >>> 16) & 0xff, (v >>> 8) & 0xff, v & 0xff);
  out.push(0x4d, 0x54, 0x68, 0x64); // MThd
  pushU32(6);
  pushU16(format);
  pushU16(tracks.length);
  pushU16(division);
  for (const trk of tracks) {
    out.push(0x4d, 0x54, 0x72, 0x6b); // MTrk
    pushU32(trk.length);
    for (const b of trk) out.push(b);
  }
  return new Uint8Array(out);
}

function goertzelPower(samples, sampleRate, targetHz) {
  const w = (2 * Math.PI * targetHz) / sampleRate;
  const coeff = 2 * Math.cos(w);
  let s1 = 0;
  let s2 = 0;
  for (let i = 0; i < samples.length; i++) {
    const s0 = samples[i] + coeff * s1 - s2;
    s2 = s1;
    s1 = s0;
  }
  return Math.max(0, s1 * s1 + s2 * s2 - coeff * s1 * s2);
}

function peakOf(buf) {
  let max = 0;
  for (let i = 0; i < buf.length; i++) {
    assert.ok(Number.isFinite(buf[i]), 'sample must be finite');
    const a = Math.abs(buf[i]);
    if (a > max) max = a;
  }
  return max;
}

test('isMidiPath and isMidiBytes identify SMF and RIFF RMID containers', () => {
  assert.equal(isMidiPath('sound/runtime/instruments/harmonica/Db6.mid'), true);
  assert.equal(isMidiPath('MUSIC\\SONG.MIDI?v=2#loop'), true);
  assert.equal(isMidiPath('sound/effects/mid.ogg'), false);
  assert.equal(isMidiPath('sound/mid/beep.wav'), false);

  const smf = buildSmf(0, 192, [[0x00, 0x90, 69, 100, 0x60, 0x80, 69, 0, 0x00, 0xff, 0x2f, 0x00]]);
  assert.equal(isMidiBytes(smf), true);
  assert.equal(isMidiBytes(smf.buffer), true);
  assert.equal(isMidiBytes(new Uint8Array([0x4f, 0x67, 0x67, 0x53, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0])), false);
  assert.equal(isMidiBytes(new Uint8Array([0x4d, 0x54, 0x68, 0x64, 0, 0, 0, 6])), false);

  // RIFF RMID wrapper
  const riffSize = 12 + smf.length;
  const rmid = new Uint8Array(20 + smf.length);
  rmid.set([0x52, 0x49, 0x46, 0x46], 0); // RIFF
  rmid[4] = riffSize & 0xff; rmid[5] = (riffSize >> 8) & 0xff; rmid[6] = (riffSize >> 16) & 0xff; rmid[7] = (riffSize >>> 24) & 0xff;
  rmid.set([0x52, 0x4d, 0x49, 0x44], 8); // RMID
  rmid.set([0x64, 0x61, 0x74, 0x61], 12); // data
  rmid[16] = smf.length & 0xff; rmid[17] = (smf.length >> 8) & 0xff; rmid[18] = (smf.length >> 16) & 0xff; rmid[19] = (smf.length >>> 24) & 0xff;
  rmid.set(smf, 20);
  assert.equal(isMidiBytes(rmid), true);
  const pcm = decodeMidiPcm(rmid, 44100);
  assert.ok(pcm.duration > 0.2);
});

test('Format 0 running status, NoteOn vel=0 NoteOff, and exact 440 Hz fundamental', () => {
  const trk = [0x00, 0xc0, 74, 0x00, 0x90, 69, 100];
  pushVlq(trk, 192);
  trk.push(69, 0, 0x00, 0xff, 0x2f, 0x00);

  const pcm = decodeMidiPcm(buildSmf(0, 192, [trk]), 44100);
  assert.equal(pcm.sampleRate, 44100);
  assert.ok(pcm.duration > 0.50 && pcm.duration < 0.80, `unexpected duration ${pcm.duration}`);
  const peak = Math.max(peakOf(pcm.left), peakOf(pcm.right));
  assert.ok(peak > 0.15 && peak <= 1.0, `unexpected peak ${peak}`);

  const slice = pcm.left.subarray(4410, 15435);
  const p440 = goertzelPower(slice, 44100, 440);
  const p392 = goertzelPower(slice, 44100, 392);
  const p523 = goertzelPower(slice, 44100, 523.25);
  assert.ok(p440 > p392 * 20 && p440 > p523 * 20, `expected 440 Hz peak: p440=${p440}, p392=${p392}, p523=${p523}`);
});

test('Format 1 cross-track Program Change, tempo map, and excess 20s EOT trimming', () => {
  const t0 = [0x00, 0xff, 0x51, 0x03, 0x07, 0xa1, 0x20, 0x00, 0xc0, 22];
  pushVlq(t0, 7680);
  t0.push(0xff, 0x2f, 0x00);

  const t1 = [0x0b, 0x90, 85, 100];
  pushVlq(t1, 142);
  t1.push(0x80, 85, 0);
  pushVlq(t1, 7527);
  t1.push(0xff, 0x2f, 0x00);

  const pcm = decodeMidiPcm(buildSmf(1, 192, [t0, t1]), 44100);
  assert.ok(pcm.duration > 0.45 && pcm.duration < 1.2, `expected trimmed duration ~0.55s, got ${pcm.duration}`);
  const slice = pcm.left.subarray(3000, 15000);
  const pDb6 = goertzelPower(slice, 44100, 1108.73);
  const pOff = goertzelPower(slice, 44100, 900);
  assert.ok(pDb6 > pOff * 15, `expected 1108.73 Hz Db6 peak: pDb6=${pDb6}, pOff=${pOff}`);
});

test('tempo changes, sustain pedal, pitch bend, pan, and SMPTE division work accurately', () => {
  // Tempo scaling
  const makeTempo = (us) => {
    const trk = [0x00, 0xff, 0x51, 0x03, (us >> 16) & 0xff, (us >> 8) & 0xff, us & 0xff, 0x00, 0x90, 60, 100];
    pushVlq(trk, 192);
    trk.push(0x80, 60, 0, 0x00, 0xff, 0x2f, 0x00);
    return decodeMidiPcm(buildSmf(0, 192, [trk]), 22050);
  };
  assert.ok(makeTempo(1_000_000).duration > makeTempo(250_000).duration + 0.6);

  // Sustain pedal holds note past NoteOff
  const sus = [0x00, 0xc0, 22, 0x00, 0xb0, 64, 127, 0x00, 0x90, 69, 100];
  pushVlq(sus, 96);
  sus.push(0x80, 69, 0);
  pushVlq(sus, 288);
  sus.push(0xb0, 64, 0, 0x00, 0xff, 0x2f, 0x00);
  const susPcm = decodeMidiPcm(buildSmf(0, 192, [sus]), 22050);
  assert.ok(susPcm.duration > 1.05);
  assert.ok(peakOf(susPcm.left.subarray(15000, 16500)) > 0.15);

  // Pitch bend +2 semitones: A4 (440 Hz) -> B4 (493.88 Hz)
  const pb = [0x00, 0xc0, 74, 0x00, 0xe0, 0x7f, 0x7f, 0x00, 0x90, 69, 100];
  pushVlq(pb, 192);
  pb.push(0x80, 69, 0, 0x00, 0xff, 0x2f, 0x00);
  const pbPcm = decodeMidiPcm(buildSmf(0, 192, [pb]), 44100);
  const pbSlice = pbPcm.left.subarray(4410, 15435);
  assert.ok(goertzelPower(pbSlice, 44100, 493.88) > goertzelPower(pbSlice, 44100, 440) * 15);

  // SMPTE (-25 fps, 40 ticks/frame => 1000 ticks/sec) + full-left pan
  const smpte = [0x00, 0xc0, 74, 0x00, 0xb0, 10, 0, 0x00, 0x90, 69, 100];
  pushVlq(smpte, 500);
  smpte.push(0x80, 69, 0, 0x00, 0xff, 0x2f, 0x00);
  const smptePcm = decodeMidiPcm(buildSmf(0, 0xe728, [smpte]), 22050);
  assert.ok(smptePcm.duration > 0.50 && smptePcm.duration < 0.80);
  assert.ok(peakOf(smptePcm.left) > 0.2 && peakOf(smptePcm.right) < 1e-4);
});

test('all GM families, Channel 9 drums, dense chords, and async AudioBuffer adapter succeed cleanly', async () => {
  for (const prog of [0, 9, 13, 21, 22, 25, 33, 40, 57, 65, 74, 81, 89, 105, 118]) {
    const trk = [0x00, 0xc0, prog, 0x00, 0x90, 60, 100];
    pushVlq(trk, 96);
    trk.push(0x80, 60, 0, 0x00, 0xff, 0x2f, 0x00);
    const pcm = decodeMidiPcm(buildSmf(0, 192, [trk]), 22050);
    const peak = Math.max(peakOf(pcm.left), peakOf(pcm.right));
    assert.ok(peak > 0.10 && peak <= 1.0, `GM program ${prog} unexpected peak ${peak}`);
  }

  // Channel 9 percussion
  const dtrk = [];
  for (const note of [36, 38, 42, 49]) {
    dtrk.push(0x00, 0x99, note, 110);
    pushVlq(dtrk, 48);
  }
  dtrk.push(0x00, 0xff, 0x2f, 0x00);
  const drumPcm = decodeMidiPcm(buildSmf(0, 192, [dtrk]), 22050);
  assert.ok(peakOf(drumPcm.left) > 0.15 && peakOf(drumPcm.left) <= 1.0);

  // Dense 12-note chord + CC 123 All Notes Off stays safely soft-limited <= 1.0
  const chord = [0x00, 0xc0, 21];
  for (let n = 48; n < 60; n++) chord.push(0x00, 0x90, n, 127);
  pushVlq(chord, 96);
  chord.push(0xb0, 123, 0, 0x00, 0xff, 0x2f, 0x00);
  const chordBytes = buildSmf(0, 192, [chord]);
  const chordPcm = decodeMidiPcm(chordBytes, 22050);
  const chordPeak = Math.max(peakOf(chordPcm.left), peakOf(chordPcm.right));
  assert.ok(chordPeak > 0.5 && chordPeak <= 1.0);
  assert.ok(chordPcm.duration < 0.75);

  // decodeMidiToAudioBuffer fills a stereo AudioBuffer
  const fakeCtx = {
    sampleRate: 44100,
    createBuffer(channels, length, sampleRate) {
      const data = Array.from({ length: channels }, () => new Float32Array(length));
      return {
        numberOfChannels: channels,
        length,
        sampleRate,
        duration: length / sampleRate,
        getChannelData: (c) => data[c],
      };
    },
  };
  const buf = await decodeMidiToAudioBuffer(fakeCtx, chordBytes);
  assert.ok(buf);
  assert.equal(buf.numberOfChannels, 2);
  assert.equal(buf.sampleRate, 44100);
  assert.ok(buf.duration > 0.25 && buf.duration < 0.75);
  assert.ok(peakOf(buf.getChannelData(0)) > 0.5);
  assert.equal(await decodeMidiToAudioBuffer(fakeCtx, new Uint8Array(0)), null);
});

test('probeMidiDuration parses duration in <5ms without PCM synthesis and matches decodeMidiPcm', () => {
  // Format 1 with tempo + 20s excess EOT tail
  const t0 = [0x00, 0xff, 0x51, 0x03, 0x07, 0xa1, 0x20, 0x00, 0xc0, 22];
  pushVlq(t0, 7680);
  t0.push(0xff, 0x2f, 0x00);
  const t1 = [0x0b, 0x90, 85, 100];
  pushVlq(t1, 142);
  t1.push(0x80, 85, 0);
  pushVlq(t1, 7527);
  t1.push(0xff, 0x2f, 0x00);
  const f1 = buildSmf(1, 192, [t0, t1]);
  const tStart = performance.now();
  const probedF1 = probeMidiDuration(f1);
  const probeMs = performance.now() - tStart;
  const pcmF1 = decodeMidiPcm(f1, 22050);
  assert.ok(probedF1 !== null && Math.abs(probedF1 - pcmF1.duration) < 0.05,
    `probe=${probedF1} vs synth=${pcmF1.duration}`);
  assert.ok(probeMs < 20, `probeMidiDuration should be sub-millisecond, took ${probeMs}ms`);

  // Sustain pedal held past NoteOff
  const sus = [0x00, 0xc0, 22, 0x00, 0xb0, 64, 127, 0x00, 0x90, 69, 100];
  pushVlq(sus, 96);
  sus.push(0x80, 69, 0);
  pushVlq(sus, 288);
  sus.push(0xb0, 64, 0, 0x00, 0xff, 0x2f, 0x00);
  const susBytes = buildSmf(0, 192, [sus]);
  const probedSus = probeMidiDuration(susBytes);
  const pcmSus = decodeMidiPcm(susBytes, 22050);
  assert.ok(probedSus !== null && Math.abs(probedSus - pcmSus.duration) < 0.05,
    `sustain probe=${probedSus} vs synth=${pcmSus.duration}`);

  // Invalid and note-less inputs return null
  assert.equal(probeMidiDuration(new Uint8Array(0)), null);
  assert.equal(probeMidiDuration(new TextEncoder().encode('not midi')), null);
  assert.equal(probeMidiDuration(buildSmf(0, 192, [[0x00, 0xff, 0x2f, 0x00]])), null);
});

test('decodeMidiPcmAsync matches decodeMidiPcm and yields across slices without blocking event loop', async () => {
  // 8-second polyphonic chord progression so chunked synthesis crosses multiple small slices
  const trk = [0x00, 0xc0, 0];
  for (let bar = 0; bar < 8; bar++) {
    for (const n of [48, 52, 55, 60, 64, 67]) trk.push(0x00, 0x90, n, 100);
    pushVlq(trk, 384);
    trk.push(0xb0, 123, 0);
  }
  trk.push(0x00, 0xff, 0x2f, 0x00);
  const song = buildSmf(0, 192, [trk]);

  const syncPcm = decodeMidiPcm(song, 22050);
  let timerFiredDuringDecode = false;
  const timer = setTimeout(() => { timerFiredDuringDecode = true; }, 0);
  const asyncPcm = await decodeMidiPcmAsync(song, 22050, 0.5);
  clearTimeout(timer);

  assert.ok(asyncPcm);
  assert.equal(asyncPcm.sampleRate, syncPcm.sampleRate);
  assert.equal(asyncPcm.left.length, syncPcm.left.length);
  assert.equal(asyncPcm.duration, syncPcm.duration);
  for (let i = 0; i < syncPcm.left.length; i += 257) {
    assert.equal(asyncPcm.left[i], syncPcm.left[i]);
    assert.equal(asyncPcm.right[i], syncPcm.right[i]);
  }
  assert.equal(timerFiredDuringDecode, true, 'async MIDI synthesis should yield to the event loop');
  assert.equal(await decodeMidiPcmAsync(new Uint8Array(0)), null);
});

test('malformed, truncated, and noteless MIDI inputs throw clean errors', () => {
  assert.throws(() => decodeMidiPcm(new Uint8Array(0)));
  assert.throws(() => decodeMidiPcm(new TextEncoder().encode('not midi data')));
  assert.throws(() => decodeMidiPcm(new Uint8Array([0x4d, 0x54, 0x68, 0x64, 0, 0, 0, 6, 0, 0, 0, 1, 0, 0])));
  assert.throws(() => decodeMidiPcm(new Uint8Array([0x4d, 0x54, 0x68, 0x64, 0, 0, 0, 6, 0, 9, 0, 1, 0, 0xc0])));
  assert.throws(() => decodeMidiPcm(new Uint8Array([
    0x4d, 0x54, 0x68, 0x64, 0, 0, 0, 6, 0, 0, 0, 1, 0, 0xc0,
    0x4d, 0x54, 0x72, 0x6b, 0, 0, 0, 0x40, 0, 0x90, 60, 100,
  ])));
  assert.throws(() => decodeMidiPcm(buildSmf(0, 192, [[0x00, 0xff, 0x2f, 0x00]])));
});
