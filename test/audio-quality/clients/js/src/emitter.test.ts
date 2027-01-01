/**
 * The click detector after the player's output gain: what `<moq-watch>`'s emitter sends the speaker
 * across mute, unmute, and pause, which the harness's tap (fanned out before that gain) never hears.
 *
 * The emitter's `GainNode` is replaced by one that renders its automation as Web Audio specifies
 * (`setValueAtTime`, `linearRampToValueAtTime`, `cancelScheduledValues`) and applies a connection
 * change at the next render quantum, so a tone through it is what the destination would receive.
 */
import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import type { Decoder } from "../../../../../js/watch/src/audio/decoder.ts";
import { Emitter } from "../../../../../js/watch/src/audio/emitter.ts";
import { Detector } from "./clicks.ts";
import { RATE, tone } from "./signal.test-util.ts";

const QUANTUM = 128;

type Event = { kind: "set" | "ramp"; value: number; time: number };

/** A gain whose automation and connections are rendered rather than played. */
class RenderedGain {
	readonly context: Context;
	readonly #initial: number;
	#events: Event[] = [];
	/** Each change of connection to the destination, as [context time, connected]. */
	readonly connections: [number, boolean][] = [];

	readonly gain = {
		get value(): number {
			return 0;
		},
		setValueAtTime: (value: number, time: number) => this.#schedule({ kind: "set", value, time }),
		linearRampToValueAtTime: (value: number, time: number) => this.#schedule({ kind: "ramp", value, time }),
		cancelScheduledValues: (time: number) => {
			this.#events = this.#events.filter((event) => event.time < time);
		},
	};

	constructor(context: Context, options: GainOptions) {
		this.context = context;
		this.#initial = options.gain ?? 1;
		// The emitter holds a ramp in progress by reading where it has reached.
		Object.defineProperty(this.gain, "value", { get: () => this.at(context.currentTime) });
		gains.push(this);
	}

	#schedule(event: Event): void {
		this.#events.push(event);
		this.#events.sort((a, b) => a.time - b.time);
	}

	connect(): void {
		this.connections.push([this.context.currentTime, true]);
	}

	disconnect(): void {
		this.connections.push([this.context.currentTime, false]);
	}

	/** The gain at context time `time`. */
	at(time: number): number {
		let value = this.#initial;
		let from = 0;
		for (const event of this.#events) {
			if (event.time <= time) {
				value = event.value;
				from = event.time;
				continue;
			}
			if (event.kind === "ramp") return value + ((event.value - value) * (time - from)) / (event.time - from);
			break;
		}
		return value;
	}

	/** Whether the destination receives this node during the quantum starting at `time`. */
	connected(time: number): boolean {
		let connected = false;
		for (const [at, state] of this.connections) if (at <= time) connected = state;
		return connected;
	}
}

type Context = { currentTime: number; destination: object };

let gains: RenderedGain[] = [];
const original = Object.getOwnPropertyDescriptor(globalThis, "GainNode");
beforeEach(() => {
	gains = [];
	Object.defineProperty(globalThis, "GainNode", { configurable: true, writable: true, value: RenderedGain });
});
afterEach(() => {
	if (original) Object.defineProperty(globalThis, "GainNode", original);
	else Reflect.deleteProperty(globalThis, "GainNode");
});

/**
 * Play a tone through the emitter for `seconds`, applying each change at its context time, and
 * return what the destination received.
 */
async function render(seconds: number, changes: [number, (inputs: Inputs) => void][]): Promise<Float32Array> {
	const context: Context = { currentTime: 0, destination: {} };
	const root = { context, connect: () => {}, disconnect: () => {} };
	const decoder = { out: { root: new Signal(root) } } as unknown as Decoder;
	const inputs: Inputs = { volume: new Signal(1), muted: new Signal(false), paused: new Signal(false) };
	const clock = new Manual();
	const installed = clock.install();
	const emitter = new Emitter({ decoder, ...inputs });
	try {
		await clock.advance(Duration.millis(0));
		const gain = gains[0];
		if (!gain) throw new Error("the emitter built no gain");
		const input = tone(seconds, 440);
		const output = new Float32Array(input.length);
		const pending = [...changes];
		for (let start = 0; start < input.length; start += QUANTUM) {
			context.currentTime = start / RATE;
			if (start > 0) await clock.advance(Duration.secs(QUANTUM / RATE));
			while (pending.length > 0 && pending[0][0] <= context.currentTime) {
				pending.shift()?.[1](inputs);
				await clock.advance(Duration.millis(0));
			}
			if (!gain.connected(context.currentTime)) continue;
			for (let i = start; i < Math.min(input.length, start + QUANTUM); i++)
				output[i] = input[i] * gain.at(i / RATE);
		}
		return output;
	} finally {
		emitter.close();
		installed.close();
	}
}

type Inputs = { volume: Signal<number>; muted: Signal<boolean>; paused: Signal<boolean> };

function clicks(output: Float32Array, from: number, to: number): number {
	const detector = new Detector({ rate: RATE });
	detector.push([output.subarray(Math.round(from * RATE), Math.round(to * RATE))]);
	return detector.clicks;
}

test("unmuting once the fade out finished ramps back in without a click", async () => {
	const output = await render(3, [
		[1, (inputs) => inputs.muted.set(true)],
		[2, (inputs) => inputs.muted.set(false)],
	]);
	expect(clicks(output, 1.5, 3)).toBe(0);
	// Audible again: the ramp in reached the tone.
	expect(Math.max(...output.subarray(2.5 * RATE, 3 * RATE))).toBeGreaterThan(0.45);
});

test("a volume change ramps without a click", async () => {
	const output = await render(2, [[1, (inputs) => inputs.volume.set(0.2)]]);
	expect(clicks(output, 0.5, 2)).toBe(0);
});

test("muting fades out before the output disconnects", async () => {
	const output = await render(2, [[1, (inputs) => inputs.muted.set(true)]]);
	expect(clicks(output, 0.5, 2)).toBe(0);
	expect(gains[0].connected(1.01)).toBe(false);
});

test("pausing fades out before the output disconnects", async () => {
	const output = await render(2, [[1, (inputs) => inputs.paused.set(true)]]);
	expect(clicks(output, 0.5, 2)).toBe(0);
	expect(gains[0].connected(1.01)).toBe(false);
});

test("mute silences an audible tone within ten milliseconds", async () => {
	// Guard against a disconnected fixture and a long volume fade.
	const output = await render(2, [[1, (inputs) => inputs.muted.set(true)]]);
	expect(Math.max(...output.subarray(0.5 * RATE, RATE))).toBeGreaterThan(0.45);
	expect(output.subarray(1.01 * RATE).every((x) => x === 0)).toBe(true);
});
