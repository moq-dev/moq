import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { AudioBuffer, Backpressure } from "./buffer.ts";
import { AudioRingBuffer } from "./ring-buffer.ts";

type Op =
	| { kind: "write"; samples: number; value: number }
	| { kind: "read"; samples: number }
	| { kind: "truncate"; samples: number }
	| { kind: "latency"; milliseconds: number }
	| { kind: "reset" }
	| { kind: "end" };

// A deterministic command generator keeps this property reproducible in Bun without a second
// dependency. Every command is applied to both the ring and the small reference queue.
function commands(seed: number, count: number): Op[] {
	const result: Op[] = [];
	let state = seed >>> 0;
	const next = () => {
		state = (state * 1664525 + 1013904223) >>> 0;
		return state;
	};
	for (let i = 0; i < count; i++) {
		switch ((next() >>> 16) % 6) {
			case 0:
				result.push({ kind: "write", samples: 1 + (next() % 32), value: 1 + (next() % 4) });
				break;
			case 1:
				result.push({ kind: "read", samples: 1 + (next() % 64) });
				break;
			case 2:
				result.push({ kind: "truncate", samples: next() % 64 });
				break;
			case 3:
				result.push({ kind: "latency", milliseconds: 100 + (next() % 300) });
				break;
			case 4:
				result.push({ kind: "reset" });
				break;
			default:
				result.push({ kind: "end" });
		}
	}
	return result;
}

function channel(samples: number, value: number): Float32Array[] {
	const data = new Float32Array(samples);
	data.fill(value);
	return [data];
}

test("ring state machine preserves its queue contract across randomized writes, reads, cuts, and latency changes", () => {
	// Fixed transition probes make the model's important boundaries explicit. The randomized
	// commands below then exercise those same transitions in different orders.
	const dry = new AudioRingBuffer({ rate: 1_000, channels: 1, latency: 100, bound: 0 });
	dry.write(0, channel(100, 0));
	dry.clock(dry.timestamp);
	expect(dry.read([new Float32Array(100)])).toBe(100);
	dry.read([new Float32Array(1)]);
	expect(dry.underruns).toBe(1);

	const overflow = new AudioRingBuffer({ rate: 1_000, channels: 1, latency: 100, bound: 0 });
	overflow.write(0, channel(overflow.capacity * 2, 1));
	expect(overflow.length).toBe(overflow.capacity);

	// A nonzero bound exercises the clock correction paths independently of the ring playhead. A
	// backlog past the bound skips onto the clock, while a future utterance pads until its timestamp.
	const correction = new AudioRingBuffer({ rate: 1_000, channels: 1, latency: 100, bound: 200 });
	correction.write(0, channel(1_000, 0.5));
	correction.clock(0);
	correction.read([new Float32Array(128)]);
	const beforeSkip = correction.skips;
	correction.clock(correction.timestamp + 500_000);
	correction.read([new Float32Array(128)]);
	expect(correction.skips).toBeGreaterThan(beforeSkip);
	expect(correction.timestamp).toBeGreaterThan(400_000);

	const pad = new AudioRingBuffer({ rate: 1_000, channels: 1, latency: 100, bound: 200 });
	pad.write(500_000, channel(1_000, 1));
	pad.clock(0);
	const silence = new Float32Array(128).fill(1);
	pad.read([silence]);
	expect(silence.every((sample) => sample === 0)).toBe(true);
	expect(pad.timestamp).toBeGreaterThanOrEqual(500_000);

	// `next` preserves a finished tail and reports the gap before the successor as declared silence.
	const utterances = new AudioRingBuffer({ rate: 1_000, channels: 1, latency: 50, bound: 0 });
	utterances.write(0, channel(100, 1));
	utterances.end(100_000);
	utterances.next();
	utterances.write(300_000, channel(100, 2));
	utterances.clock(0);
	const first = new Float32Array(128);
	utterances.read([first]);
	expect(utterances.quiet).toBeDefined();

	const port = Object.assign(new EventTarget(), { postMessage() {}, start() {} });
	const context = {
		baseLatency: 0,
		outputLatency: 0,
		currentTime: 0,
		sampleRate: 1_000,
		getOutputTimestamp: () => ({ contextTime: 0, performanceTime: 0 }),
		audioWorklet: { addModule: async () => {} },
	};
	const worklet = Object.create(null) as AudioWorkletNode;
	Object.assign(worklet, { context, port });
	const manual = new Manual();
	const installed = manual.install();
	try {
		const decoded = new AudioBuffer(worklet, {
			channels: 1,
			rate: 1_000,
			delay: Duration.millis(100),
			buffered: false,
		});
		expect(decoded.lead.peek().isZero()).toBe(true);
		decoded.close();
	} finally {
		installed.close();
	}

	const tail = new AudioRingBuffer({ rate: 1_000, channels: 1, latency: 100, bound: 0 });
	tail.write(0, channel(100, 1));
	tail.end(100_000);
	tail.clock(tail.timestamp);
	tail.read([new Float32Array(100)]);
	tail.read([new Float32Array(1)]);
	expect(tail.silent).toBe(true);

	const ordered = new AudioRingBuffer({ rate: 1_000, channels: 1, latency: 100, bound: 0 });
	ordered.write(0, channel(100, 1));
	ordered.write(100_000, channel(100, 2));
	ordered.clock(ordered.timestamp);
	const orderedOutput = new Float32Array(200);
	expect(ordered.read([orderedOutput])).toBe(200);
	expect(orderedOutput.slice(0, 100).every((value) => value === 1)).toBe(true);
	expect(orderedOutput.slice(100).every((value) => value === 2)).toBe(true);

	for (let seed = 1; seed <= 128; seed++) {
		const ring = new AudioRingBuffer({ rate: 1_000, channels: 1, latency: 100, bound: 0 });
		let cursor = 100;
		let expected: number[] = [];
		// Fill the startup floor so reads exercise playback rather than only the initial stall.
		ring.write(0, channel(100, 0));
		expected = new Array(100).fill(0);
		for (const op of commands(seed, 80)) {
			switch (op.kind) {
				case "write":
					ring.write(cursor * 1_000, channel(op.samples, op.value));
					cursor += op.samples;
					expected.push(...new Array(op.samples).fill(op.value));
					expected = expected.slice(-ring.capacity);
					break;
				case "read": {
					// Pin the ring to its own playhead. This makes the property about queue semantics rather
					// than the implementation's optional time stretch.
					ring.clock(ring.timestamp);
					const output = new Float32Array(op.samples);
					const count = ring.read([output]);
					expect(count).toBeGreaterThanOrEqual(0);
					expect(count).toBeLessThanOrEqual(op.samples);
					for (let i = 0; i < count; i++) expect(output[i]).toBe(expected[i]);
					expected.splice(0, count);
					expect(ring.length).toBe(expected.length);
					break;
				}
				case "truncate":
					{
						const dropped = Math.min(op.samples, expected.length);
						const target = Math.max(0, cursor - dropped);
						ring.truncate(target * 1_000);
						cursor -= dropped;
						expected = expected.slice(0, expected.length - dropped);
						ring.clock(ring.timestamp);
					}
					break;
				case "latency":
					ring.setLatency(op.milliseconds);
					break;
				case "reset":
					ring.reset();
					cursor = 0;
					expected = [];
					break;
				case "end":
					ring.end(cursor * 1_000);
					break;
			}

			expect(Number.isFinite(ring.timestamp)).toBe(true);
			expect(ring.length).toBeGreaterThanOrEqual(0);
			expect(ring.length).toBeLessThanOrEqual(ring.capacity + 128);
			expect(ring.underruns).toBeGreaterThanOrEqual(0);
			expect(ring.skips).toBeGreaterThanOrEqual(0);
			const quiet = ring.quiet;
			if (quiet) expect(quiet[0]).toBeLessThanOrEqual(quiet[1]);
		}
	}
});

test("backpressure admits queued media at the decoded floor and resets cleanly", async () => {
	const backpressure = new Backpressure(1_000, true, Duration.millis(600));
	const abort = new AbortController();
	let released = false;
	const waiting = backpressure.wait(0, abort.signal).then(() => {
		released = true;
	});
	await Promise.resolve();
	expect(released).toBe(false);
	backpressure.queued(200_000);
	await waiting;
	expect(released).toBe(true);

	backpressure.observe(0, false, 0);
	backpressure.inserted(0, 50_000);
	backpressure.pass(50_000);
	backpressure.reset();
	backpressure.dropped();
	expect(backpressure.playhead).toBeUndefined();
	expect(backpressure.offset).toBe(0);
	backpressure.close();
	abort.abort();
});
