// Rust replays these same generated inputs. Keep the entire trace on stdout
// so a mismatch identifies a seed and a step without sharing a PRNG across languages.
import { Jitter } from "../js/hang/src/container/jitter.ts";
import { AudioRingBuffer } from "../js/watch/src/audio/ring-buffer.ts";
import { decide, Stretch } from "../js/watch/src/audio/stretch.ts";
import { Detector } from "./audio-quality/clients/js/src/clicks.ts";

function bits(value: number): string {
	return new BigUint64Array(new Float64Array([value]).buffer)[0].toString();
}

function trace(seed: number) {
	let state = seed;
	function pick(values: number[]) {
		state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
		return values[state % values.length];
	}
	const jitter = new Jitter();
	const rate = 8000;
	const ring = new AudioRingBuffer({ rate, channels: 1, latency: 1 });
	const stretch = new Stretch(rate, 1);
	// Leave room for every step to go backwards on the native unsigned clocks.
	let arrival = 256,
		media = 256 * 20,
		written = 0;
	const samples = Float32Array.from({ length: 257 }, (_, i) => (i - 128) / 128);
	const steps = Array.from({ length: 256 }, (_, i) => {
		arrival += pick([20, 20, 20, 19.5, 0, -1, 0, 21, 500, 20, 20, 4096, 0]);
		media += pick([20, 20, 20, 0, -20, 20, 0.5, 20, 20, 1024, 20]);
		const end = pick([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]) === 0;
		const backlog = i % 23 === 0;
		if (end) jitter.end();
		if (backlog) jitter.backlog(arrival);
		else jitter.observe(arrival, media);

		// No device correction. The JS timestamp gap corresponds to explicit
		// zero PCM on the native writer, which takes contiguous samples.
		const frames = pick([31, 64, 80, 127, 128, 159, 240]);
		const gap = written === 0 ? 0 : pick([0, 0, 0, 0, 12, 80, 160]);
		const input = Float32Array.from({ length: frames }, (_, j) => samples[(written + gap + j) % samples.length]);
		// Keep the first gap sample buffered. A drained ring re-anchors at the next
		// timestamp, while a gap inside buffered audio must still read as zeros.
		if (gap) ring.write(written * 125, [new Float32Array(1)]);
		ring.write((written + gap) * 125, [input]);
		written += frames + gap;
		const pcm = new Float32Array(frames + gap);
		if (ring.read([pcm]) !== pcm.length || ring.length !== 0) throw new Error(`ring lost frames at ${i}`);

		const lag = pick([-800, -81, -40, 0, 40, 41, 120, 500, 800]);
		const depth = pick([0, 79, 160, 240, 500, 2000, 4000]);
		const decision = decide(rate, { lag, depth, trough: stretch.trough(depth), bound: 800, read: frames });
		const count = Math.min(stretch.room(), Math.max(0, stretch.window - stretch.queued));
		stretch.push([samples], written % samples.length, count);
		const shift = stretch.next(decision);
		const played = new Float32Array(stretch.hop);
		if (stretch.read([played], 0, stretch.hop) !== stretch.hop) throw new Error("short stretch hop");
		return {
			arrival,
			media,
			end,
			backlog,
			jitter: bits(jitter.measured),
			frames,
			gap,
			pcm: Array.from(pcm),
			lag,
			depth,
			pace: bits(decision.pace),
			low: decision.low,
			high: decision.high,
			urgent: decision.urgent,
			shift,
			played: Array.from(new Uint32Array(played.buffer)),
			queued: stretch.queued,
			available: stretch.available,
		};
	});
	return { seed, steps, samples: Array.from(samples) };
}
if (Bun.argv[2] === "clicks") {
	const samples = new Float32Array(await Bun.stdin.arrayBuffer());
	const detector = new Detector({ rate: 48000 });
	detector.push([samples]);
	if (!samples.length || detector.clicks) throw new Error(JSON.stringify(detector.clickEvents));
} else {
	console.log(JSON.stringify([1, 42, 0xdeadbeef, 0x80000000].map(trace)));
}
