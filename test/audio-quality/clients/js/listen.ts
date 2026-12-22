/**
 * Turns a `--listen` run's recordings into something to listen to: for every clip and profile, the
 * reference beside what the browser and the native player rendered, aligned to start on the same
 * sample of it, cut to the same length, loudness matched, and offered blind on a local A/B page.
 *
 *     bun listen.ts --run <run dir> --clips ../../clips --out <run dir>/listen --rows <tag>,... [--visqol DIR]
 *
 * `--rows` names every recording run.sh expected (`<tag>.f32` and `<tag>.pcm.json`, from
 * `driver.ts --record`, `native.ts --record`, or `ptt.ts --clip`); one missing or empty fails the
 * run rather than leaving a trial short. A clip row's reference is its clip, looped: each recording
 * is aligned to it by cross-correlation a warmup past first audio, then exported from the next time
 * the clip starts over. A push-to-talk row's reference is what its publisher sent
 * (`reference-<clip>-48000-ptt`), found in each recording by its opening presses. The click detector
 * (`src/clicks.ts`) and a silence count run on exactly what is exported, and on the clip itself as a
 * control: a clean reference with a click voids the detector, not the player.
 *
 * Writes each export under an opaque name in `<clip>/<profile>/` (16-bit stereo WAV, 48 kHz),
 * `metrics.json` mapping names to sources, and `index.html`. The page needs no server and nothing
 * from the player: open it from disk. With --visqol pointing to the Nix package,
 * visqol.json contains per-segment full-band scores and coverage for looped clips.
 *
 * @module
 */
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import { parseArgs } from "node:util";
import { Detector } from "./src/clicks.ts";
import { type PcmLayout, PTT_RELEASE_MS, PTT_TALK_MS, type Sample } from "./src/schema.ts";
import { peak as correlationPeak, type Perceptual, RATE, score, spans } from "./src/visqol.ts";

const { values } = parseArgs({
	options: {
		run: { type: "string" },
		visqol: { type: "string" },
		clips: { type: "string" },
		out: { type: "string" },
		seconds: { type: "string", default: "30" },
		rows: { type: "string" },
	},
});
if (!values.run || !values.clips || !values.out || values.rows === undefined) {
	console.error("usage: listen.ts --run DIR --clips DIR --out DIR --rows TAG,... [--seconds 30] [--visqol DIR]");
	process.exit(2);
}
const { run, clips, out } = values as { run: string; clips: string; out: string };
const rows = values.rows.split(",").filter((tag) => tag !== "");
const seconds = Number(values.seconds);

/** Every export's rate and layout. */
const CHANNELS = 2;
/** First audio is the tune-in: alignment and export start this long after it. */
const WARMUP_S = 5;
/** Recorded audio the alignment correlates against the clip. */
const PROBE_S = 2;
/** The sent push-to-talk audio whose presses place it in each recording: several presses, which the clip's loop never lines up with twice. */
const PTT_PROBE_S = 20;
/** A 10 ms block quieter than this is silence: -60 dBFS, the harness's floor. */
const SILENCE_RMS = 0.001;

type Stereo = [Float32Array, Float32Array];

/** Decode any file ffmpeg reads, or raw float32 at `layout`, to planar stereo at {@link RATE}. */
function decode(path: string, layout?: PcmLayout): Stereo {
	const input = layout ? ["-f", "f32le", "-ar", String(layout.rate), "-ac", String(layout.channels)] : [];
	const result = Bun.spawnSync([
		"ffmpeg",
		"-v",
		"error",
		...input,
		"-i",
		path,
		"-ac",
		String(CHANNELS),
		"-ar",
		String(RATE),
		"-f",
		"f32le",
		"-",
	]);
	if (!result.success) throw new Error(`ffmpeg ${path}: ${result.stderr.toString()}`);
	const bytes = result.stdout;
	const interleaved = new Float32Array(bytes.buffer, bytes.byteOffset, bytes.byteLength / 4);
	const frames = interleaved.length / CHANNELS;
	const left = new Float32Array(frames);
	const right = new Float32Array(frames);
	for (let i = 0; i < frames; i++) {
		left[i] = interleaved[2 * i];
		right[i] = interleaved[2 * i + 1];
	}
	return [left, right];
}

const mono = ([l, r]: Stereo, from = 0, to = l.length): Float64Array => {
	const out = new Float64Array(to - from);
	for (let i = from; i < to; i++) out[i - from] = (l[i] + r[i]) / 2;
	return out;
};

/** In-place iterative radix-2 FFT; `inverse` leaves the result unscaled. */
function fft(re: Float64Array, im: Float64Array, inverse = false): void {
	const n = re.length;
	for (let i = 1, j = 0; i < n; i++) {
		let bit = n >> 1;
		for (; j & bit; bit >>= 1) j ^= bit;
		j ^= bit;
		if (i < j) {
			[re[i], re[j]] = [re[j], re[i]];
			[im[i], im[j]] = [im[j], im[i]];
		}
	}
	for (let size = 2; size <= n; size <<= 1) {
		const angle = ((inverse ? 2 : -2) * Math.PI) / size;
		const wr = Math.cos(angle);
		const wi = Math.sin(angle);
		for (let start = 0; start < n; start += size) {
			let cr = 1;
			let ci = 0;
			for (let k = 0; k < size / 2; k++) {
				const a = start + k;
				const b = a + size / 2;
				const tr = re[b] * cr - im[b] * ci;
				const ti = re[b] * ci + im[b] * cr;
				re[b] = re[a] - tr;
				im[b] = im[a] - ti;
				re[a] += tr;
				im[a] += ti;
				[cr, ci] = [cr * wr - ci * wi, cr * wi + ci * wr];
			}
		}
	}
}

/**
 * Where in the looped `clip` the `probe` starts, and how well it matches there (a normalized
 * correlation, 1 for identical): the lag of the cross-correlation's peak against two loops of it.
 */
function align(clip: Float64Array, probe: Float64Array, reference?: number): { offset: number; match: number } {
	const length = clip.length;
	let n = 1;
	while (n < 2 * length + probe.length) n <<= 1;
	const ar = new Float64Array(n);
	const ai = new Float64Array(n);
	ar.set(clip);
	ar.set(clip, length);
	const br = new Float64Array(n);
	const bi = new Float64Array(n);
	br.set(probe);
	fft(ar, ai);
	fft(br, bi);
	// A times the conjugate of B: the correlation of the probe sliding along the clip.
	for (let i = 0; i < n; i++) {
		const r = ar[i] * br[i] + ai[i] * bi[i];
		const m = ai[i] * br[i] - ar[i] * bi[i];
		ar[i] = r;
		ai[i] = m;
	}
	fft(ar, ai, true);
	const offset = correlationPeak(ar.subarray(0, length), probe.length, reference);
	let probeEnergy = 0;
	let clipEnergy = 0;
	for (let i = 0; i < probe.length; i++) {
		probeEnergy += probe[i] ** 2;
		clipEnergy += clip[(offset + i) % length] ** 2;
	}
	return { offset, match: ar[offset] / n / Math.sqrt(probeEnergy * clipEnergy || 1) };
}

/** `frames` of `clip`, looped from its start. */
function loop(clip: Stereo, frames: number, offset = 0): Stereo {
	const out: Stereo = [new Float32Array(frames), new Float32Array(frames)];
	for (let c = 0; c < CHANNELS; c++)
		for (let i = 0; i < frames; i++) out[c][i] = clip[c][(offset + i) % clip[c].length];
	return out;
}

/** The first frame louder than the silence floor. */
function firstAudio(audio: Stereo): number | undefined {
	const index = audio[0].findIndex((x, i) => Math.abs(x) > SILENCE_RMS || Math.abs(audio[1][i]) > SILENCE_RMS);
	return index < 0 ? undefined : index;
}

/** Gated RMS over 400 ms blocks: absolute at -50 dBFS, then 10 dB under the gated mean, as BS.1770 gates (unweighted). */
function loudness(audio: Stereo): number {
	const block = RATE * 0.4;
	const levels: number[] = [];
	for (let i = 0; i + block <= audio[0].length; i += block) {
		let sum = 0;
		for (const channel of audio) for (let k = i; k < i + block; k++) sum += channel[k] ** 2;
		levels.push(sum / (block * CHANNELS));
	}
	const mean = (xs: number[]) => xs.reduce((a, b) => a + b, 0) / Math.max(1, xs.length);
	const absolute = levels.filter((p) => p > 10 ** (-50 / 10));
	const relative = absolute.filter((p) => p > mean(absolute) / 10);
	return Math.sqrt(mean(relative));
}

function peak(audio: Stereo): number {
	let p = 0;
	for (const channel of audio) for (const x of channel) p = Math.max(p, Math.abs(x));
	return p;
}

/** Milliseconds of 10 ms blocks under the silence floor. */
function silence(audio: Stereo): number {
	const block = RATE / 100;
	let quiet = 0;
	for (let i = 0; i + block <= audio[0].length; i += block) {
		let sum = 0;
		for (const channel of audio) for (let k = i; k < i + block; k++) sum += channel[k] ** 2;
		if (Math.sqrt(sum / (block * CHANNELS)) < SILENCE_RMS) quiet++;
	}
	return quiet * 10;
}

function wav(path: string, audio: Stereo, gain: number): void {
	const frames = audio[0].length;
	const data = new DataView(new ArrayBuffer(44 + frames * CHANNELS * 2));
	const text = (at: number, s: string) => {
		for (let i = 0; i < s.length; i++) data.setUint8(at + i, s.charCodeAt(i));
	};
	text(0, "RIFF");
	data.setUint32(4, 36 + frames * CHANNELS * 2, true);
	text(8, "WAVEfmt ");
	data.setUint32(16, 16, true);
	data.setUint16(20, 1, true);
	data.setUint16(22, CHANNELS, true);
	data.setUint32(24, RATE, true);
	data.setUint32(28, RATE * CHANNELS * 2, true);
	data.setUint16(32, CHANNELS * 2, true);
	data.setUint16(34, 16, true);
	text(36, "data");
	data.setUint32(40, frames * CHANNELS * 2, true);
	for (let i = 0; i < frames; i++) {
		for (let c = 0; c < CHANNELS; c++) {
			const x = Math.max(-1, Math.min(1, audio[c][i] * gain));
			data.setInt16(44 + (i * CHANNELS + c) * 2, Math.round(x * 32767), true);
		}
	}
	writeFileSync(path, new Uint8Array(data.buffer));
}

/** What a listener is told about one export, once they reveal it. */
type Item = {
	who: string;
	/** An opaque name, so the file reveals nothing before the listener asks. */
	file: string;
	/** Clicks in the export, and per minute of it. */
	clicks: number;
	clicksPerMin: number;
	/** Export time inside blocks whose envelope repeats every render quantum, in ms. */
	buzzMs: number;
	/** Export time under -60 dBFS, in ms. */
	silenceMs: number;
	/** The gain applied to match loudness, in dB: 0 for an export too quiet to measure. */
	gainDb: number;
	/** How well the recording matched the reference where it was aligned (normalized correlation, 1 identical). */
	match?: number;
	/** The player's own counts over the whole row, from its last sample. */
	player?: Pick<Sample, "playerUnderruns" | "playerSkips" | "trimmed" | "accelerated">;
	audio: Stereo;
};

type Trial = { clip: string; profile: string; note: string; seconds: number; items: Item[] };

const PROFILE_NOTES: Record<string, string> = {
	"near-zero": "Clean path: the codec and the player alone.",
	congestion:
		"Bufferbloat: 1 Mbit/s behind a 1 s queue, collapsing to 16 kbit/s from 25 s to 26.5 s after the shaper started.",
	evict: "The same congestion, with the publisher declaring a 500 ms max age, so the relay drops groups the queue holds longer.",
	"drift-slow": "The publisher's media clock runs 0.1% slow against the wall clock.",
	"drift-fast": "The publisher's media clock runs 0.1% fast against the wall clock.",
	bluetooth:
		"Browser only, simulated: the viewer mutes for 2 s every 6 s, and each unmute wakes a Bluetooth sink that reports 250 ms more output latency. Recorded before the output gain, so the resume is heard but not the gain ramp.",
	ptt: "Push-to-talk, live: the clip is the publisher's microphone, pressed for 3 s and released for 1.5 s, each release a declared end. The reference is what the publisher's encoder took in, its voice gate's silences included.",
};

/** A recording's tag: `<who>-<clip>-48000-<profile>`. */
function parse(tag: string): { who: string; clip: string; profile: string } {
	const [who, clip, , ...rest] = tag.split("-");
	if (!who || !clip || rest.length === 0) throw new Error(`not a listening row: ${tag}`);
	return { who, clip, profile: rest.join("-") };
}

/** A recording, or an error naming why it can't be heard. */
function recording(tag: string): Stereo {
	const layout = JSON.parse(readFileSync(join(run, `${tag}.pcm.json`), "utf8")) as PcmLayout;
	const audio = decode(join(run, `${tag}.f32`), layout);
	if (audio[0].length === 0) throw new Error("no PCM");
	return audio;
}

/** The cross-correlation of `needle` at every placement inside `haystack`, unnormalized. */
function correlate(haystack: Float64Array, needle: Float64Array): Float64Array {
	const last = haystack.length - needle.length;
	if (last < 0) return new Float64Array(0);
	let n = 1;
	while (n < haystack.length + needle.length) n <<= 1;
	const ar = new Float64Array(n);
	const ai = new Float64Array(n);
	ar.set(haystack);
	const br = new Float64Array(n);
	const bi = new Float64Array(n);
	br.set(needle);
	fft(ar, ai);
	fft(br, bi);
	for (let i = 0; i < n; i++) {
		const r = ar[i] * br[i] + ai[i] * bi[i];
		const m = ai[i] * br[i] - ar[i] * bi[i];
		ar[i] = r;
		ai[i] = m;
	}
	fft(ar, ai, true);
	return ar.slice(0, last + 1).map((x) => x / n);
}

const argmax = (xs: Float64Array) => xs.reduce((best, x, i) => (x > xs[best] ? i : best), 0);

/** 10 ms RMS blocks, less their mean, so loudness alone draws no correlation. */
function envelope(audio: Float64Array): Float64Array {
	const block = RATE / 100;
	const out = new Float64Array(Math.floor(audio.length / block));
	for (let b = 0; b < out.length; b++) {
		let sum = 0;
		for (let i = b * block; i < (b + 1) * block; i++) sum += audio[i] ** 2;
		out[b] = Math.sqrt(sum / block);
	}
	const mean = out.reduce((a, x) => a + x, 0) / Math.max(1, out.length);
	return out.map((x) => x - mean);
}

/**
 * Where the push-to-talk audio a publisher `sent` starts in a player's `recording`, and how well its
 * second press matches there. The microphone loops the clip, so speech alone repeats; the presses
 * over it do not, so the envelope of the opening presses places it coarsely. Each press re-anchors
 * the player, so the waveform then aligns on one press, the second (the first plays out of a
 * release the run began with), within half a second of that.
 */
function placePtt(recording: Float64Array, sent: Float64Array): { offset: number; match: number } | undefined {
	const block = RATE / 100;
	const cycle = ((PTT_TALK_MS + PTT_RELEASE_MS) * RATE) / 1000;
	const talk = (PTT_TALK_MS * RATE) / 1000;
	const slack = RATE / 2;
	const coarse = correlate(
		envelope(recording),
		envelope(sent.subarray(0, Math.min(sent.length, PTT_PROBE_S * RATE))),
	);
	if (coarse.length === 0 || sent.length < cycle + talk) return undefined;
	const near = argmax(coarse) * block + cycle;
	const from = Math.max(0, near - slack);
	const needle = sent.subarray(cycle, cycle + talk);
	const fine = correlate(recording.subarray(from, Math.min(recording.length, near + talk + slack)), needle);
	if (fine.length === 0) return undefined;
	const k = argmax(fine);
	let energy = 0;
	let needleEnergy = 0;
	for (let i = 0; i < talk; i++) {
		energy += recording[from + k + i] ** 2;
		needleEnergy += needle[i] ** 2;
	}
	return { offset: from + k - cycle, match: fine[k] / Math.sqrt(Math.max(energy * needleEnergy, 1e-24)) };
}

function measure(who: string, file: string, audio: Stereo): Omit<Item, "gainDb"> {
	const detector = new Detector({ rate: RATE });
	detector.push(audio);
	const minutes = audio[0].length / RATE / 60;
	return {
		who,
		file,
		clicks: detector.clicks,
		clicksPerMin: Math.round((detector.clicks / minutes) * 10) / 10,
		buzzMs: Math.round((detector.buzz / RATE) * 1000),
		silenceMs: silence(audio),
		audio,
	};
}

/**
 * Match every item's gated loudness, as loud as the loudest peak allows without clipping. An item
 * too quiet to measure keeps its level, rather than dragging every other item down to it.
 */
function match(items: Omit<Item, "gainDb">[]): Item[] {
	const levels = items.map((item) => loudness(item.audio));
	let target = 10 ** (-20 / 20);
	items.forEach((item, i) => {
		if (levels[i] > 0) target = Math.min(target, (0.98 * levels[i]) / (peak(item.audio) || 1));
	});
	return items.map((item, i) => ({
		...item,
		gainDb: levels[i] > 0 ? Math.round(20 * Math.log10(target / levels[i]) * 10) / 10 : 0,
	}));
}

/** The player's own counters from a row's last sample. */
function player(samples: Sample[]): Item["player"] {
	const last = samples.at(-1);
	if (!last) return undefined;
	return {
		playerUnderruns: last.playerUnderruns,
		playerSkips: last.playerSkips,
		trimmed: last.trimmed,
		accelerated: last.accelerated,
	};
}

const references = new Map<string, Stereo>();
const reference = (clip: string): Stereo => {
	let audio = references.get(clip);
	if (!audio) {
		audio = decode(join(clips, `${clip}.opus`));
		references.set(clip, audio);
	}
	return audio;
};

/** An opaque file name for one export, stable within a run. */
const opaque = (clip: string, profile: string, who: string) =>
	`${clip}/${profile}/${Bun.hash(`${basename(run)}/${clip}/${profile}/${who}`)
		.toString(16)
		.padStart(16, "0")}.wav`;

let failed = false;
const fail = (message: string) => {
	console.error(message);
	failed = true;
};

/** One aligned recording: where its export starts, and how well it matched there. */
type Aligned = { tag: string; who: string; audio: Stereo; start: number; match: number };

// The rows run.sh expects, each of which must have left a recording.
const byTrial = new Map<string, { clip: string; profile: string; rows: Aligned[] }>();
for (const tag of rows) {
	const { who, clip, profile } = parse(tag);
	const key = `${clip}/${profile}`;
	const trial = byTrial.get(key) ?? { clip, profile, rows: [] };
	byTrial.set(key, trial);
	let audio: Stereo;
	try {
		audio = recording(tag);
	} catch (error) {
		fail(`${tag}: no recording to hear: ${error instanceof Error ? error.message : String(error)}`);
		continue;
	}
	trial.rows.push({ tag, who, audio, start: 0, match: 0 });
}
if (byTrial.size === 0) fail("no listening rows were selected");

const trials: Trial[] = [];
const perceptual: Perceptual[] = [];
for (const { clip, profile, rows: recorded } of byTrial.values()) {
	if (recorded.length === 0) continue;
	// Push-to-talk compares against what the publisher sent; every other profile against the clip, looped.
	let sent: Stereo | undefined;
	if (profile === "ptt") {
		try {
			sent = recording(`reference-${clip}-48000-${profile}`);
		} catch (error) {
			fail(`${clip}/${profile}: no reference: ${error instanceof Error ? error.message : String(error)}`);
			continue;
		}
	}
	const clean = reference(clip);
	const voice = mono(clean);
	const length = clean[0].length;
	for (const row of recorded) {
		const { audio } = row;
		if (sent) {
			const found = placePtt(mono(audio), mono(sent));
			if (!found || found.offset < 0) {
				fail(`${row.tag}: the sent push-to-talk audio is not in the recording`);
				row.start = -1;
				continue;
			}
			row.start = found.offset;
			row.match = found.match;
			continue;
		}
		const first = firstAudio(audio);
		const from = first === undefined ? undefined : first + WARMUP_S * RATE;
		if (from === undefined || from + PROBE_S * RATE > audio[0].length) {
			fail(`${row.tag}: no audio past the ${WARMUP_S} s warmup to align`);
			row.start = -1;
			continue;
		}
		const { offset } = align(voice, mono(audio, from, from + PROBE_S * RATE));
		// The next frame the recording is at the clip's start, so every export of this clip starts
		// together. The player's time stretch moves the recording against the clip meanwhile, so align
		// again there and take the nearer way round the loop.
		let start = from + ((length - offset) % length);
		if (start + PROBE_S * RATE > audio[0].length) start -= length;
		const again = align(voice, mono(audio, start, start + PROBE_S * RATE));
		start = Math.max(0, start - (again.offset > length / 2 ? again.offset - length : again.offset));
		row.start = start;
		row.match = again.offset === 0 ? again.match : align(voice, mono(audio, start, start + PROBE_S * RATE)).match;
	}
	const aligned = recorded.filter((row) => row.start >= 0);
	if (aligned.length === 0) continue;
	// Every item in a trial covers the same stretch: as much as the shortest recording has past its
	// start, up to the requested window.
	let frames = Math.min(seconds * RATE, ...aligned.map((row) => row.audio[0].length - row.start));
	if (sent) frames = Math.min(frames, sent[0].length);
	if (frames < seconds * RATE) {
		console.warn(`${clip}/${profile}: only ${(frames / RATE).toFixed(1)} s of the ${seconds} s window recorded`);
	}
	const cut = (audio: Stereo, start: number, size = frames): Stereo => [
		audio[0].slice(start, start + size),
		audio[1].slice(start, start + size),
	];
	const items: Omit<Item, "gainDb">[] = [];
	const control = measure("reference", opaque(clip, profile, "reference"), sent ? cut(sent, 0) : loop(clean, frames));
	// The clip is clean by construction, so anything found in it is the detector's error, not a player's.
	// What a push-to-talk publisher sent has its own presses in it, which are its to have.
	if (!sent && (control.clicks > 0 || control.buzzMs > 0)) {
		fail(`${clip}: the detector finds ${control.clicks} clicks and ${control.buzzMs} ms of buzz in the clean clip`);
	}
	items.push(control);
	for (const row of aligned) {
		const samples = !existsSync(join(run, `${row.tag}.ndjson`))
			? []
			: readFileSync(join(run, `${row.tag}.ndjson`), "utf8")
					.split("\n")
					.filter(Boolean)
					.map((line) => JSON.parse(line) as Sample);
		if (values.visqol && !sent) {
			const layout = JSON.parse(readFileSync(join(run, `${row.tag}.pcm.json`), "utf8")) as PcmLayout;
			const { ranges, trimmedMs } = spans(samples, layout, row.audio[0].length, row.start, frames);
			const segments: Perceptual["segments"] = [];
			for (const { from, to, reference } of ranges) {
				// ImagePatchCreator needs 45 columns: an 80 ms Hann window and 44 hops of 20 ms.
				if (to - from < (0.08 + 44 * 0.02) * RATE) continue;
				const audio = cut(row.audio, from, to - from);
				const { offset, match } =
					from === row.start
						? { offset: 0, match: row.match }
						: align(voice, mono(audio, 0, Math.min(to - from, PROBE_S * RATE)), reference);
				// ViSQOL matches patches locally through stretch. Restart its search after every skip.
				let mos: number;
				try {
					mos = score(values.visqol, (ref, deg) => {
						wav(ref, loop(clean, to - from, offset), 1);
						wav(deg, audio, 1);
					});
				} catch (error) {
					// A tool failure invalidates the run, but keep the recordings and other scores.
					fail(`${row.tag} at frame ${from}: ViSQOL failed: ${error}`);
					continue;
				}
				segments.push({
					startMs: ((from - row.start) * 1000) / RATE,
					durationMs: ((to - from) * 1000) / RATE,
					offsetMs: (offset * 1000) / RATE,
					match,
					mos,
				});
			}
			const scoredMs = segments.reduce((sum, s) => sum + s.durationMs, 0);
			const mos = scoredMs ? segments.reduce((sum, s) => sum + s.durationMs * s.mos, 0) / scoredMs : null;
			perceptual.push({ tag: row.tag, mos, scoredMs, windowMs: (frames * 1000) / RATE, trimmedMs, segments });
		}
		items.push({
			...measure(row.who, opaque(clip, profile, row.who), cut(row.audio, row.start)),
			match: Math.round(row.match * 1000) / 1000,
			player: player(samples),
		});
		console.log(
			`${row.tag}: from ${(row.start / RATE).toFixed(3)} s, matching ${row.match.toFixed(3)} there, ${(frames / RATE).toFixed(1)} s`,
		);
	}
	const trial: Trial = {
		clip,
		profile,
		note: PROFILE_NOTES[profile] ?? "",
		seconds: Math.round((frames / RATE) * 10) / 10,
		items: match(items),
	};
	mkdirSync(join(out, clip, profile), { recursive: true });
	for (const item of trial.items) wav(join(out, item.file), item.audio, 10 ** (item.gainDb / 20));
	trials.push(trial);
}

const ordered = trials.sort((a, b) => `${a.clip}/${a.profile}`.localeCompare(`${b.clip}/${b.profile}`));
const metrics = ordered.map(({ items, ...trial }) => ({
	...trial,
	items: items.map(({ audio: _, ...rest }) => rest),
}));
mkdirSync(out, { recursive: true });
if (values.visqol) writeFileSync(join(out, "visqol.json"), `${JSON.stringify(perceptual, null, 2)}\n`);
writeFileSync(join(out, "metrics.json"), `${JSON.stringify(metrics, null, 1)}\n`);
writeFileSync(join(out, "index.html"), page(metrics));
for (const { clip, profile, items } of metrics) {
	const row = items.map(
		(i) => `${i.who} ${i.clicksPerMin} clicks/min, ${i.buzzMs} ms buzz, ${i.silenceMs} ms silent`,
	);
	console.log(`${clip}/${profile}: ${row.join("; ")}`);
}
console.log(`listen: ${join(out, "index.html")}`);
process.exit(failed ? 1 : 0);

/** A blinded A/B page: each trial's exports in a seeded shuffle, revealed on request. */
function page(trials: { clip: string; profile: string; note: string; items: Omit<Item, "audio">[] }[]): string {
	const data = JSON.stringify(trials).replaceAll("<", "\\u003c");
	return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>moq listening baseline</title>
<style>
body { font: 15px system-ui, sans-serif; max-width: 980px; margin: 2em auto; padding: 0 1em; }
section { border-top: 1px solid #ccc; padding: 0.5em 0 1em; }
.players { display: flex; gap: 1em; flex-wrap: wrap; }
.players div { display: flex; flex-direction: column; align-items: center; }
table { border-collapse: collapse; margin-top: 0.5em; }
td, th { border: 1px solid #ddd; padding: 2px 8px; text-align: right; }
td:first-child, th:first-child { text-align: left; }
[hidden] { display: none; }
</style>
</head>
<body>
<h1>moq listening baseline</h1>
<p>Each trial plays the same stretch of a clip: the clean reference, the browser player, and the native
player, in an order shuffled per trial and loudness matched. Listen first, note which sound damaged and how,
then reveal. Every file starts on the same sample of the clip; drift rows slip against it over time.</p>
<p><button id="all">Reveal all</button></p>
<div id="trials"></div>
<script type="module">
const trials = ${data};
// A seeded shuffle, so the order stays put across reloads of one run.
function shuffle(items, seed) {
	let s = [...seed].reduce((h, c) => Math.imul(h ^ c.charCodeAt(0), 16777619), 2166136261) >>> 0;
	const next = () => ((s = Math.imul(s ^ (s >>> 15), 2246822507) ^ Math.imul(s ^ (s >>> 13), 3266489909)) >>> 0) / 4294967296;
	const out = [...items];
	for (let i = out.length - 1; i > 0; i--) {
		const j = Math.floor(next() * (i + 1));
		[out[i], out[j]] = [out[j], out[i]];
	}
	return out;
}
const root = document.getElementById("trials");
const reveals = [];
for (const trial of trials) {
	const section = document.createElement("section");
	const items = shuffle(trial.items, trial.clip + "/" + trial.profile);
	const labels = items.map((_, i) => String.fromCharCode(65 + i));
	section.innerHTML = "<h2></h2><p></p><div class=players></div><button>Reveal</button><table hidden><tr><th>label</th><th>source</th><th>clicks/min</th><th>buzz ms</th><th>silent ms</th><th>gain dB</th><th>match</th><th>player underruns / skips / trimmed ms</th></tr></table>";
	section.querySelector("h2").textContent = trial.clip + " / " + trial.profile;
	section.querySelector("p").textContent = trial.note;
	const players = section.querySelector(".players");
	const table = section.querySelector("table");
	items.forEach((item, i) => {
		const cell = document.createElement("div");
		const label = document.createElement("strong");
		label.textContent = labels[i];
		const audio = document.createElement("audio");
		audio.controls = true;
		audio.preload = "none";
		audio.src = item.file;
		cell.append(label, audio);
		players.append(cell);
		const row = table.insertRow();
		const p = item.player;
		for (const v of [labels[i], item.who, item.clicksPerMin, item.buzzMs, item.silenceMs, item.gainDb, item.match ?? "", p ? [p.playerUnderruns ?? "-", p.playerSkips ?? "-", Math.round(p.trimmed ?? 0)].join(" / ") : ""]) {
			row.insertCell().textContent = String(v);
		}
	});
	const reveal = () => { table.hidden = false; };
	section.querySelector("button").onclick = reveal;
	reveals.push(reveal);
	root.append(section);
}
document.getElementById("all").onclick = () => reveals.forEach((r) => r());
</script>
</body>
</html>
`;
}
