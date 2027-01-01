import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import type { Decoder } from "./decoder.ts";
import { Emitter } from "./emitter.ts";

// Record the graph and Web Audio automation as [method, value, time].
class FakeNode {
	readonly outputs = new Set<object>();
	readonly calls: [string, number, number][] = [];
	readonly param = {
		value: 0,
		setValueAtTime: (value: number, time: number) => this.calls.push(["set", value, time]),
		linearRampToValueAtTime: (value: number, time: number) => this.calls.push(["ramp", value, time]),
		cancelScheduledValues: (time: number) => this.calls.push(["cancel", 0, time]),
	};

	connect(destination: object) {
		this.outputs.add(destination);
	}

	disconnect() {
		this.outputs.clear();
	}
}

class FakeGainNode extends FakeNode {
	readonly context: BaseAudioContext;
	readonly gain = this.param;
	constructor(context: BaseAudioContext, options: GainOptions) {
		super();
		this.context = context;
		this.gain.value = options.gain ?? 1;
		nodes.push(this);
	}
}

class FakePanner extends FakeNode {
	readonly context: BaseAudioContext;
	readonly pan = this.param;
	constructor(context: BaseAudioContext, options: StereoPannerOptions) {
		super();
		this.context = context;
		this.pan.value = options.pan ?? 0;
		panners.push(this);
	}
}

const nodes: FakeGainNode[] = [];
const panners: FakePanner[] = [];
const globals = { GainNode: FakeGainNode, StereoPannerNode: FakePanner };
const saved = Object.keys(globals).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const);

let clock: Manual;
let installed: ReturnType<Manual["install"]>;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
	nodes.length = 0;
	panners.length = 0;
	for (const [key, value] of Object.entries(globals)) {
		Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
	}
});

afterEach(() => {
	installed.close();
	for (const [key, descriptor] of saved) {
		if (descriptor) Object.defineProperty(globalThis, key, descriptor);
		else Reflect.deleteProperty(globalThis, key);
	}
});

async function setup(level = 0.5, silenced = false, position?: number) {
	const context = { currentTime: 10, destination: {}, baseLatency: 0.01 };
	const source = {
		out: { root: new Signal({ context, connect: () => {}, disconnect: () => {} }) },
	} as unknown as Decoder;
	const volume = new Signal(level);
	const muted = new Signal(silenced);
	const pan = new Signal(position);
	const emitter = new Emitter({ decoder: source, volume, muted, pan });
	await clock.advance(Duration.ZERO);
	return { emitter, volume, muted, pan, node: nodes[0], context };
}

test("ramps a volume change from wherever the last ramp reached", async () => {
	const { emitter, volume, node } = await setup();
	try {
		node.calls.length = 0;
		volume.set(0);
		await clock.advance(Duration.millis(0));
		expect(node.calls).toEqual([
			["cancel", 0, 10],
			["set", 0.5, 10],
			["ramp", 0, 10.2],
		]);
	} finally {
		emitter.close();
	}
});

test("anchors the first ramp at the current gain", async () => {
	const { emitter, node } = await setup();
	try {
		expect(node.calls.slice(-2)).toEqual([
			["set", 0.5, 10],
			["ramp", 0.5, 10.2],
		]);
	} finally {
		emitter.close();
	}
});

test("a root arriving muted starts at zero gain and preserves the selected level", async () => {
	const { emitter, volume, node } = await setup(0.8, true);
	try {
		expect(node.gain.value).toBe(0);
		expect(node.calls.at(-1)).toEqual(["ramp", 0, 10.005]);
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
		await clock.advance(Duration.millis(0));
		expect(node.calls.at(-1)).toEqual(["ramp", 0, 10.005]);
		expect(volume.peek()).toBe(0.8);
		volume.set(0.3);
		// A volume change while muted should leave the gain at zero.
		await clock.advance(Duration.millis(0));
		expect(node.calls.at(-1)).toEqual(["ramp", 0, 10.005]);
		expect(muted.peek()).toBe(true);
		muted.set(false);
		await clock.advance(Duration.millis(0));
		expect(node.calls.at(-1)).toEqual(["ramp", 0.3, 10.2]);
		volume.set(0);
		await clock.advance(Duration.millis(0));
		expect(muted.peek()).toBe(false);
		expect(emitter.out.enabled.peek()).toBe(true);
		expect(node.calls.at(-1)).toEqual(["ramp", 0, 10.2]);
	} finally {
		emitter.close();
	}
});

test("undefined bypasses the panner while zero inserts it without interrupting gain", async () => {
	const { emitter, volume, node, context, pan } = await setup();
	try {
		expect(panners).toHaveLength(0);
		expect([...node.outputs]).toEqual([context.destination]);
		volume.set(0.8);
		await clock.advance(Duration.ZERO);
		const gainCalls = node.calls.slice();

		pan.set(0);
		await clock.advance(Duration.ZERO);
		expect(panners).toHaveLength(1);
		const panner = panners[0];
		expect(panner.pan.value).toBe(0);
		expect([...node.outputs]).toEqual([panner]);
		expect([...panner.outputs]).toEqual([context.destination]);

		pan.set(undefined);
		await clock.advance(Duration.ZERO);
		expect(panner.outputs.size).toBe(0);
		expect([...node.outputs]).toEqual([context.destination]);
		expect(nodes).toHaveLength(1);
		expect(node.calls).toEqual(gainCalls);
	} finally {
		emitter.close();
	}
	expect(node.outputs.size).toBe(0);
});

test("pan clamps at both ends and holds a partially completed ramp before reversing", async () => {
	const { emitter, context, pan } = await setup(0.5, false, -2);
	try {
		const panner = panners[0];
		expect(panner.pan.value).toBe(-1);
		pan.set(2);
		await clock.advance(Duration.ZERO);
		expect(panner.calls.at(-1)).toEqual(["ramp", 1, 10.2]);

		// Web Audio reports the interpolated value a quarter of the way through the ramp.
		context.currentTime += 0.05;
		panner.pan.value = -0.5;
		pan.set(-0.75);
		await clock.advance(Duration.ZERO);
		expect(panners).toHaveLength(1);
		expect(panner.calls.slice(-3)).toEqual([
			["cancel", 0, context.currentTime],
			["set", -0.5, context.currentTime],
			["ramp", -0.75, context.currentTime + 0.2],
		]);
	} finally {
		emitter.close();
	}
});

test("mute disconnects the current tail after the fade and device latency, unless resumed", async () => {
	const { emitter, context, node, muted, pan } = await setup(0.5, false, 0.4);
	try {
		const panner = panners[0];
		expect(panner.pan.value).toBe(0.4);
		muted.set(true);
		await clock.advance(Duration.millis(14));
		expect(panner.outputs.has(context.destination)).toBe(true);
		await clock.advance(Duration.millis(1));
		expect(panner.outputs.size).toBe(0);
		expect(node.outputs.has(panner)).toBe(true);

		muted.set(false);
		await clock.advance(Duration.ZERO);
		expect(panner.outputs.has(context.destination)).toBe(true);
		muted.set(true);
		await clock.advance(Duration.millis(2));
		pan.set(undefined);
		await clock.advance(Duration.millis(12));
		expect(node.outputs.has(context.destination)).toBe(true);
		await clock.advance(Duration.millis(1));
		expect(node.outputs.size).toBe(0);

		pan.set(-0.4);
		await clock.advance(Duration.ZERO);
		expect(panners[1].outputs.size).toBe(0);
		muted.set(false);
		await clock.advance(Duration.ZERO);
		muted.set(true);
		await clock.advance(Duration.millis(2));
		muted.set(false);
		await clock.advance(Duration.millis(15));
		expect(panners[1].outputs.has(context.destination)).toBe(true);
	} finally {
		emitter.close();
	}
	expect(node.outputs.size).toBe(0);
	expect(panners[1].outputs.size).toBe(0);
	const calls = panners[1].calls.slice();
	pan.set(0.1);
	await clock.advance(Duration.ZERO);
	expect(panners[1].calls).toEqual(calls);
});

test("a position that is no number plays from the center", async () => {
	for (const position of [Number.NaN, Number.POSITIVE_INFINITY]) {
		panners.length = 0;
		const { emitter } = await setup(0.5, false, position);
		expect(panners[0].pan.value).toBe(0);
		emitter.close();
	}
});
