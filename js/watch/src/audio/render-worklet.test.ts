import { describe, expect, it } from "bun:test";
import type { Message } from "./render.ts";

import { Render } from "./render-worklet.test-util.ts";

// A 100 ms floor at 1 kHz, with no clock until a test sends one.
function renderer(rate = 1000) {
	const render = new Render();
	const send = (data: Message) => render.port.onmessage?.({ data } as MessageEvent<Message>);
	send({ type: "init", channels: 1, rate, latency: 100, bound: 0 });
	return {
		send,
		sent: render.sent,
		read(samples: number) {
			const output = new Float32Array(samples);
			// The context's time, at zero unless a test runs it.
			const time = Object.getOwnPropertyDescriptor(globalThis, "currentTime");
			if (!time) Object.defineProperty(globalThis, "currentTime", { configurable: true, value: 0 });
			try {
				expect(render.process([], [[output]], {})).toBe(true);
			} finally {
				if (!time) Reflect.deleteProperty(globalThis, "currentTime");
			}
			return output;
		},
	};
}

describe("render dispatch", () => {
	it("truncates the old track's tail without flushing the due prefix", () => {
		const { send, read } = renderer();
		send({ type: "data", timestamp: 0, data: [new Float32Array(200).fill(1)] });
		expect([...read(50)]).toEqual([0.5, ...Array(49).fill(1)]);
		send({ type: "truncate", timestamp: 100_000 });
		send({ type: "data", timestamp: 100_000, data: [new Float32Array(20).fill(2)] });
		const output = read(100);
		// A splice and a short quantum both ramp from the preceding sample. The full prefix remains untouched and the
		// retired tail is silent, so ignoring either message changes the output.
		expect([...output.slice(0, 6)]).toEqual(Array(6).fill(1));
		expect(output[50]).toBeGreaterThan(0);
		expect(output[50]).toBeLessThan(2);
		expect([...output.slice(70)]).toEqual([1, ...Array(29).fill(0)]);
	});

	it("keeps a 6 kHz tone within its peak when a quantum ends at a zero crossing", () => {
		const { send, read } = renderer(48_000);
		const tone = Float32Array.from({ length: 5120 }, (_, i) => 0.5 * Math.sin(((i + 1) * Math.PI) / 4));
		send({ type: "data", timestamp: 0, data: [tone] });
		for (let i = 0; i < 40; i++) read(128);
		expect(Math.max(...read(128).map(Math.abs))).toBeLessThanOrEqual(0.5);
	});

	it("fades into a hole at a rendition cut", () => {
		const { send, read } = renderer();
		send({ type: "data", timestamp: 0, data: [new Float32Array(100).fill(1)] });
		send({ type: "truncate", timestamp: 120_000 });
		send({ type: "data", timestamp: 120_000, data: [new Float32Array(100).fill(-1)] });
		expect([...read(110).slice(99, 102)]).toEqual([1, 0.5, 0]);
	});

	it("crossfades utterances when the clock skips the entire pause", () => {
		const { send, read } = renderer();
		send({ type: "data", timestamp: 0, data: [new Float32Array(100).fill(1)] });
		send({ type: "end", timestamp: 100_000 });
		send({ type: "reset", epoch: 1, next: true });
		send({ type: "data", timestamp: 104_000, data: [new Float32Array(100).fill(-1)] });
		send({ type: "clock", timestamp: 4_000, time: 0 });
		expect([...read(110).slice(99, 102)]).toEqual([1, 0, -1]);
	});

	it("echoes the applied reset epoch and anchors a replacement behind the previous timeline", () => {
		const { send, read, sent } = renderer();
		send({ type: "data", timestamp: 10_000_000, data: [new Float32Array(200).fill(1)] });
		read(20);
		send({ type: "reset", epoch: 7 });
		// Only the fade from the last heard sample survives the flush.
		expect([...read(20)]).toEqual([0.5, ...Array(19).fill(0)]);
		send({ type: "data", timestamp: 500_000, data: [new Float32Array(100).fill(2)] });
		for (let i = 0; i < 3; i++) read(20);
		expect(sent).toEqual([
			{
				type: "state",
				epoch: 7,
				timestamp: 560_000,
				// The end of the 20-sample quantum at 1 kHz, at a context time of zero.
				time: 0.02,
				stalled: false,
				anchored: true,
				underruns: 0,
				skips: 0,
				trimmed: 0,
				accelerated: 0,
				silent: false,
			},
		]);
	});

	it("keeps playing through a latency rise, keeping unread PCM", () => {
		const { send, read } = renderer();
		send({ type: "data", timestamp: 0, data: [new Float32Array(100).fill(1)] });
		expect([...read(20)]).toEqual([0.5, ...Array(19).fill(1)]);
		send({ type: "latency", latency: 200, bound: 0 });
		expect([...read(20)]).toEqual(Array(20).fill(1));
		send({ type: "data", timestamp: 100_000, data: [new Float32Array(120).fill(2)] });
		const output = read(100);
		expect(output.slice(0, 60).every((value) => value === 1)).toBe(true);
		expect(output.slice(-20).every((value) => value === 2)).toBe(true);
	});

	it("plays onto the clock it is sent, skipping only past the bound", () => {
		const { send, read, sent } = renderer();
		const time = Object.getOwnPropertyDescriptor(globalThis, "currentTime");
		// The context's time, advanced a quantum per read as the clock is.
		let now = 1;
		const tick = () => {
			read(20);
			now += 0.02;
		};
		try {
			Object.defineProperty(globalThis, "currentTime", { configurable: true, get: () => now });
			send({ type: "data", timestamp: 0, data: [new Float32Array(1000).fill(1)] });
			// Half a second behind a clock that allows none, so the next quantum lands on the clock.
			send({ type: "clock", timestamp: 500_000, time: now });
			for (let i = 0; i < 5; i++) tick();
			expect(sent.at(-1)).toMatchObject({ timestamp: 600_000, skips: 1, trimmed: 500 });
			// A latency update moves the clock, so one without a new reading leaves none.
			send({ type: "latency", latency: 100, bound: 0 });
			now += 1;
			for (let i = 0; i < 5; i++) tick();
			expect(sent.at(-1)).toMatchObject({ timestamp: 700_000, skips: 1, trimmed: 500 });
			// One carrying the moved clock keeps playing onto it.
			send({ type: "latency", latency: 100, bound: 0, clock: { timestamp: 800_000, time: now } });
			for (let i = 0; i < 5; i++) tick();
			expect(sent.at(-1)).toMatchObject({ timestamp: 900_000, skips: 2, trimmed: 600 });
		} finally {
			if (time) Object.defineProperty(globalThis, "currentTime", time);
			else Reflect.deleteProperty(globalThis, "currentTime");
		}
	});
});

// A declared end plays comfort noise at the level of the quietest audio heard before it, through the
// refill of the next utterance, and none of it counts as an underrun.
it("fills a declared silence with comfort noise and counts no underrun", () => {
	const { send, read, sent } = renderer();
	const quiet = 0.0002;
	send({ type: "data", timestamp: 0, data: [new Float32Array(200).fill(quiet)] });
	send({ type: "end", timestamp: 200_000 });
	for (let i = 0; i < 10; i++) expect(read(20)[0]).toBeCloseTo(i ? quiet : quiet / 2, 9);

	const rms = (samples: Float32Array) => Math.sqrt(samples.reduce((sum, x) => sum + x * x, 0) / samples.length);
	const noise = read(2000);
	expect(Math.max(...noise.map(Math.abs))).toBeLessThanOrEqual(quiet * Math.sqrt(3));
	expect(rms(noise)).toBeCloseTo(quiet, 4);
	for (let i = 0; i < 4; i++) read(20);
	expect(sent.at(-1)).toMatchObject({ underruns: 0, silent: true });

	// The next utterance refills before it plays, and the noise carries on meanwhile.
	send({ type: "reset", epoch: 1, next: true });
	send({ type: "data", timestamp: 9_000_000, data: [new Float32Array(50).fill(1)] });
	expect(rms(read(20))).toBeGreaterThan(0);
	send({ type: "data", timestamp: 9_050_000, data: [new Float32Array(50).fill(1)] });
	read(20);
	for (let i = 0; i < 3; i++) read(20);
	expect(sent.at(-1)).toMatchObject({ underruns: 0, silent: false, stalled: false });
});

// Back-to-back presses leave a short declared silence buffered between two utterances, which plays as
// the same comfort noise as a longer one.
it("fills a declared silence between buffered utterances with comfort noise", () => {
	const { send, read, sent } = renderer();
	const quiet = 0.0002;
	send({ type: "data", timestamp: 0, data: [new Float32Array(200).fill(quiet)] });
	send({ type: "end", timestamp: 200_000 });
	for (let i = 0; i < 9; i++) read(20);
	send({ type: "reset", epoch: 1, next: true });
	send({ type: "data", timestamp: 400_000, data: [new Float32Array(200).fill(1)] });

	const output = read(20);
	expect(output[0]).toBeCloseTo(quiet, 9);
	const noise = read(200);
	expect(noise.some((value) => value !== 0)).toBe(true);
	expect(Math.max(...noise.map(Math.abs))).toBeLessThanOrEqual(quiet * Math.sqrt(3));
	// The next utterance fades in from the noise and then plays as sent.
	const resumed = read(150);
	expect(resumed[0]).toBeLessThan(1);
	expect(resumed[149]).toBe(1);
	for (let i = 0; i < 4; i++) read(10);
	expect(sent.at(-1)).toMatchObject({ underruns: 0, stalled: false });
});

it("caps comfort noise at -60 dBFS after loud audio", () => {
	const { send, read } = renderer();
	send({ type: "data", timestamp: 0, data: [new Float32Array(200).fill(0.5)] });
	send({ type: "end", timestamp: 200_000 });
	for (let i = 0; i < 10; i++) read(20);
	const output = read(2000);
	expect(output[0]).toBeCloseTo(0.25, 2); // causal fade from the last sample
	expect(Math.max(...output.slice(1).map(Math.abs))).toBeLessThanOrEqual(0.001 * Math.sqrt(3));
});

it("adds no noise to a source that was already silent", () => {
	const { send, read } = renderer();
	send({ type: "data", timestamp: 0, data: [new Float32Array(200)] });
	send({ type: "end", timestamp: 200_000 });
	for (let i = 0; i < 10; i++) read(20);
	expect([...read(100)]).toEqual(Array(100).fill(0));
});

it("holds PCM without consuming it until the shared startup gate opens", () => {
	const { send, read, sent } = renderer();
	send({ type: "playing", playing: false, epoch: 0 });
	send({ type: "data", timestamp: 500_000, data: [new Float32Array(200).fill(1)] });
	for (let i = 0; i < 5; i++) expect([...read(20)]).toEqual(Array(20).fill(0));
	expect(sent[0]).toMatchObject({ timestamp: 500_000, underruns: 0 });
	send({ type: "playing", playing: true, epoch: 0 });
	expect(read(100)[99]).toBe(1);
	send({ type: "reset", epoch: 1, playing: false });
	send({ type: "data", timestamp: 0, data: [new Float32Array(200).fill(2)] });
	send({ type: "playing", playing: true, epoch: 0 });
	expect([...read(20)]).toEqual([0.5, ...Array(19).fill(0)]);
	send({ type: "playing", playing: true, epoch: 1 });
	expect(read(100)[99]).toBe(2);
});

it("clears comfort noise when the timeline resets", () => {
	const { send, read } = renderer();
	send({ type: "data", timestamp: 0, data: [new Float32Array(200).fill(0.0002)] });
	send({ type: "end", timestamp: 200_000 });
	for (let i = 0; i < 10; i++) read(20);
	expect(read(20).some((value) => value !== 0)).toBe(true);
	send({ type: "reset", epoch: 1 });
	expect([...read(20)]).toEqual(Array(20).fill(0));
});
