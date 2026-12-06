import { afterEach, beforeEach, expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Signal } from "@moq/signals";
import { waitFor } from "../wait-for.test-util.ts";
import type { Decoder } from "./decoder.ts";
import { Emitter } from "./emitter.ts";

// Records the automation a GainNode is scheduled with, as [method, value, time].
class FakeGainNode {
	readonly context: { currentTime: number };
	readonly calls: [string, number, number][] = [];
	readonly gain = {
		value: 0,
		setValueAtTime: (value: number, time: number) => this.calls.push(["set", value, time]),
		linearRampToValueAtTime: (value: number, time: number) => this.calls.push(["ramp", value, time]),
		cancelScheduledValues: (time: number) => this.calls.push(["cancel", 0, time]),
	};

	constructor(context: { currentTime: number }, options: GainOptions) {
		this.context = context;
		this.gain.value = options.gain ?? 1;
		nodes.push(this);
	}

	connected = false;
	connect(): void {
		this.connected = true;
	}
	disconnect(): void {
		this.connected = false;
	}
}

// A context the decoder closes, as it does a graph it no longer plays.
class FakeContext extends EventTarget {
	readonly currentTime = 10;
	readonly destination = {};
	state: AudioContextState = "running";
	close(): void {
		this.state = "closed";
		this.dispatchEvent(new Event("statechange"));
	}
}

function graph(context = new FakeContext()) {
	return { context, connect: () => {} } as unknown as AudioNode;
}

let nodes: FakeGainNode[] = [];
const original = Object.getOwnPropertyDescriptor(globalThis, "GainNode");

beforeEach(() => {
	nodes = [];
	Object.defineProperty(globalThis, "GainNode", { configurable: true, writable: true, value: FakeGainNode });
});

afterEach(() => {
	if (original) Object.defineProperty(globalThis, "GainNode", original);
	else Reflect.deleteProperty(globalThis, "GainNode");
});

async function setup(level = 0.5, silenced = false) {
	const root = new Signal<AudioNode | undefined>(graph());
	const source = { out: { root } } as unknown as Decoder;
	const volume = new Signal(level);
	const muted = new Signal(silenced);
	const emitter = new Emitter({ decoder: source, volume, muted });
	await waitFor(
		() => nodes[0]?.calls.at(-1)?.[0] === "ramp",
		(value) => value,
	);
	return { emitter, volume, muted, root, node: nodes[0] };
}

test("ramps a volume change from wherever the last ramp reached", async () => {
	const { emitter, volume, node } = await setup();
	try {
		node.calls.length = 0;
		volume.set(0);
		await waitFor(
			() => node.calls.length >= 3,
			(value) => value,
		);
		expect(node.calls).toEqual([
			["cancel", 0, 10],
			["set", 0.5, 10],
			["ramp", 0, 10.2],
		]);
	} finally {
		emitter.close();
	}
});

test("a root arriving muted starts at zero gain and preserves the selected level", async () => {
	const { emitter, volume, node } = await setup(0.8, true);
	try {
		expect(node.gain.value).toBe(0);
		expect(node.calls.at(-1)).toEqual(["ramp", 0, 10.2]);
		expect(volume.peek()).toBe(0.8);
		expect(emitter.out.enabled.peek()).toBe(false);
	} finally {
		emitter.close();
	}
});

test("mute gates gain while level edits and zero volume stay independent", async () => {
	const { emitter, volume, muted, node } = await setup(0.8);
	try {
		muted.set(true);
		await waitFor(
			() => node.calls.at(-1)?.[1] === 0,
			(value) => value,
		);
		expect(node.calls.at(-1)).toEqual(["ramp", 0, 10.2]);
		expect(volume.peek()).toBe(0.8);
		volume.set(0.3);
		// A volume change while muted should leave the gain at zero.
		await yieldNow();
		expect(node.calls.at(-1)).toEqual(["ramp", 0, 10.2]);
		expect(muted.peek()).toBe(true);
		muted.set(false);
		await waitFor(
			() => node.calls.at(-1)?.[1] === 0.3,
			(value) => value,
		);
		expect(node.calls.at(-1)).toEqual(["ramp", 0.3, 10.2]);
		volume.set(0);
		await waitFor(
			() => node.calls.at(-1)?.[1] === 0,
			(value) => value,
		);
		expect(muted.peek()).toBe(false);
		expect(emitter.out.enabled.peek()).toBe(true);
		expect(node.calls.at(-1)).toEqual(["ramp", 0, 10.2]);
	} finally {
		emitter.close();
	}
});

test("keeps a replaced graph connected until the decoder closes its context", async () => {
	const { emitter, root, node } = await setup();
	try {
		const old = node.context as unknown as FakeContext;
		root.set(graph());
		await waitFor(
			() => nodes.length,
			(value) => value === 2,
		);
		await yieldNow();
		expect(node.connected).toBe(true);
		expect(nodes[1].connected).toBe(true);

		old.close();
		await waitFor(
			() => node.connected,
			(value) => !value,
		);
		expect(nodes[1].connected).toBe(true);
	} finally {
		emitter.close();
	}
});
