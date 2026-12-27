import { expect, mock, test } from "bun:test";
import type * as Moq from "@moq/net";
import { Path } from "@moq/net";
import { Signal } from "@moq/signals";

const sources: FakeSource[] = [];
const encoders: Record<string, unknown>[] = [];
const videos: FakeVideo[] = [];
const audios: FakeAudio[] = [];
class FakeSource {
	out = { source: new Signal<unknown>(undefined), state: new Signal<unknown>({ kind: "off" }) };
	constructor() {
		sources.push(this);
	}
	close() {}
}
class FakePipeline {
	out = {
		display: new Signal(undefined),
		frame: new Signal(undefined),
		error: new Signal<Error | undefined>(undefined),
	};
	close() {}
}
class FakeCapture extends FakePipeline {
	blocked = new Signal<"gesture" | "failed" | undefined>(undefined);
}
class FakeEncoder extends FakePipeline {
	readonly props: Record<string, unknown>;
	retries = 0;
	constructor(props: Record<string, unknown>) {
		super();
		this.props = props;
		encoders.push(props);
	}
	// Recovers, as the encoder does once its retry succeeds, and ignores a healthy one.
	retry() {
		if (!this.out.error.peek()) return;
		this.retries++;
		this.out.error.set(undefined);
	}
}
class FakeVideo extends FakeEncoder {
	constructor(_name: string, props: Record<string, unknown>) {
		super(props);
		videos.push(this);
	}
}
class FakeAudio extends FakeEncoder {
	constructor(_name: string, props: Record<string, unknown>) {
		super(props);
		audios.push(this);
	}
}
type BroadcastProps = { enabled: Signal<boolean> } & Record<string, unknown>;
const broadcasts: BroadcastProps[] = [];
class FakeBroadcast {
	out = { active: new Signal(undefined) };
	catalog = { mutate: (fn: (value: object) => void) => fn({}) };
	constructor(props: BroadcastProps) {
		broadcasts.push(props);
	}
	close() {}
}
// Exercise room lifecycle wiring independently of camera drivers and browser workers.
mock.module("../../publish/src/index.ts", () => ({
	Source: { Camera: FakeSource, Microphone: FakeSource, Screen: FakeSource },
	Video: { Capture: FakePipeline, Encoder: FakeVideo },
	Audio: { Capture: FakeCapture, Encoder: FakeAudio },
	Broadcast: FakeBroadcast,
}));
const { Local } = await import("./local.ts");
async function flush() {
	for (let i = 0; i < 30; i++) await Promise.resolve();
}

function setup() {
	// Each test counts only its own Local's sources and encoders.
	sources.length = 0;
	encoders.length = 0;
	videos.length = 0;
	audios.length = 0;
	broadcasts.length = 0;
	const bandwidth = new Signal(undefined);
	const local = new Local({
		origin: new Signal(undefined),
		bandwidth: bandwidth as never,
		identity: Path.from("alice"),
	});
	const [camera, screenBroadcast] = broadcasts;
	if (!camera || !screenBroadcast) throw new Error("expected the camera and screen broadcasts");
	return { local, bandwidth, screen: sources.at(-1) as FakeSource, broadcasts: { camera, screen: screenBroadcast } };
}

// Replays LeavingStopsPublishing in `flow.test.ts`: a participant who has not joined, or has
// left, neither publishes nor encodes their screen, even with a live share.
test("a screen share publishes only while joined", async () => {
	const { local, screen, broadcasts } = setup();
	// The screen's hd, sd, and audio encoders are constructed last.
	const screenEncoders = () => encoders.slice(-3).map((e) => (e.enabled as Signal<boolean>).peek());
	try {
		local.screen.enabled.set(true);
		screen.out.state.set({ kind: "live", media: { video: {} } });
		await flush();
		expect(broadcasts.camera).not.toHaveProperty("flip", true);
		expect(broadcasts.camera.enabled.peek()).toBe(false);
		expect(broadcasts.screen.enabled.peek()).toBe(false);
		expect(screenEncoders()).toEqual([false, false, false]);

		local.enabled.set(true);
		await flush();
		expect(broadcasts.screen.enabled.peek()).toBe(true);
		expect(screenEncoders()).toEqual([true, true, true]);

		local.enabled.set(false);
		await flush();
		expect(broadcasts.camera.enabled.peek()).toBe(false);
		expect(broadcasts.screen.enabled.peek()).toBe(false);
		expect(screenEncoders()).toEqual([false, false, false]);
	} finally {
		local.close();
	}
});

test("screen capture stays enabled while prompting and resets after a live share ends", async () => {
	const { local, bandwidth, screen } = setup();
	try {
		await flush();
		expect(encoders).toHaveLength(6);
		expect(encoders.every((props) => props.bandwidth === bandwidth)).toBe(true);
		local.screen.enabled.set(true);
		screen.out.state.set({ kind: "prompting" });
		await flush();
		expect(local.screen.enabled.peek()).toBe(true);
		expect(local.out.preview.peek().screen).toBe(false);

		screen.out.state.set({ kind: "live", media: { video: {} } });
		await flush();
		expect(local.out.preview.peek().screen).toBe(true);

		screen.out.state.set({ kind: "ended", reason: "stopped" });
		await flush();
		expect(local.screen.enabled.peek()).toBe(false);
		expect(local.out.preview.peek().screen).toBe(false);
	} finally {
		local.close();
	}
});

// The share never went live, so nothing but its state says the picker is gone.
test("a dismissed screen picker turns sharing off", async () => {
	const { local, screen } = setup();
	try {
		local.screen.enabled.set(true);
		screen.out.state.set({ kind: "prompting" });
		await flush();
		screen.out.state.set({ kind: "ended", reason: "dismissed" });
		await flush();
		expect(local.screen.enabled.peek()).toBe(false);
		expect(local.out.preview.peek().screen).toBe(false);
	} finally {
		local.close();
	}
});

for (const kind of ["microphone", "screen audio"] as const) {
	test(`the ${kind} surfaces a failure, retries it, and says when only a gesture is missing`, async () => {
		const { local } = setup();
		const [microphone, share] = audios;
		if (!microphone || !share) throw new Error("expected two audio encoders");
		const [encoder, media, others] =
			kind === "microphone"
				? [microphone, local.microphone, [local.screen.audio, local.camera, local.screen]]
				: [share, local.screen.audio, [local.microphone, local.camera, local.screen]];
		const capture = encoder.props.capture as FakeCapture;
		const { error, retry, blocked } = media;
		if (!error || !retry || !blocked) throw new Error("expected an error, a retry, and blocked");
		const seen: boolean[] = [];
		const dispose = blocked.subscribe((value) => seen.push(value));
		try {
			for (const readable of [error, blocked]) expect(readable).not.toHaveProperty("set");
			expect(error.peek()).toBeUndefined();
			expect(blocked.peek()).toBe(false);

			capture.blocked.set("gesture");
			await flush();
			expect(blocked.peek()).toBe(true);
			expect(error.peek()).toBeUndefined();

			// No gesture fixes a broken graph.
			const failure = new Error("addModule failed");
			capture.blocked.set("failed");
			encoder.out.error.set(failure);
			await flush();
			expect(blocked.peek()).toBe(false);
			expect(error.peek()).toBe(failure);
			for (const other of others) expect(other.error?.peek()).toBeUndefined();
			expect(seen).toEqual([true, false]);

			const captures = sources.length;
			retry();
			expect(error.peek()).toBeUndefined();
			expect(audios.map((audio) => audio.retries)).toEqual(audios.map((audio) => Number(audio === encoder)));
			expect(videos.every((video) => video.retries === 0)).toBe(true);
			expect(sources).toHaveLength(captures);
		} finally {
			dispose();
			local.close();
		}
	});
}

for (const kind of ["camera", "screen"] as const) {
	test(`a failed ${kind} rendition surfaces and retries on the same source`, async () => {
		const { local } = setup();
		const [cameraHd, cameraSd, screenHd, screenSd] = videos;
		if (!cameraHd || !cameraSd || !screenHd || !screenSd) throw new Error("expected four video encoders");
		const [hd, sd] = kind === "camera" ? [cameraHd, cameraSd] : [screenHd, screenSd];
		const other = kind === "camera" ? local.screen : local.camera;
		const { error, retry } = local[kind];
		if (!error || !retry) throw new Error("expected an error and a retry");
		const seen: (string | undefined)[] = [];
		const dispose = error.subscribe((value) => seen.push(value?.message));
		try {
			expect(error).not.toHaveProperty("set");
			expect(error.peek()).toBeUndefined();

			sd.out.error.set(new Error("no supported codec"));
			await flush();
			expect(seen).toEqual(["no supported codec"]);
			expect(other.error?.peek()).toBeUndefined();

			local[kind].enabled.set(true);
			const captures = sources.length;
			retry();
			await flush();
			expect(seen).toEqual(["no supported codec", undefined]);
			expect([hd.retries, sd.retries]).toEqual([0, 1]);

			hd.out.error.set(new Error("GPU encoder failed"));
			sd.out.error.set(new Error("no supported codec"));
			await flush();
			expect(error.peek()?.message).toBe("GPU encoder failed");
			hd.out.error.set(undefined);
			await flush();
			expect(error.peek()?.message).toBe("no supported codec");
			retry();
			expect(error.peek()).toBeUndefined();
			expect([hd.retries, sd.retries]).toEqual([0, 2]);
			expect(local[kind].enabled.peek()).toBe(true);
			expect(sources).toHaveLength(captures);
		} finally {
			dispose();
			local.close();
		}
	});
}

test("a read-only switch is refused before anything captures", () => {
	sources.length = 0;
	// It would otherwise be stored as the switch's value and read as on.
	const enabled = { peek: () => false, subscribe: () => () => {}, changed: () => () => {}, watch: () => () => {} };
	expect(
		() =>
			new Local({
				origin: new Signal(undefined),
				identity: Path.from("alice"),
				enabled: enabled as never,
			}),
	).toThrow(TypeError);
	expect(sources).toHaveLength(0);
});

test("stats, probe, sample, transport and echoPath reach both broadcasts", () => {
	broadcasts.length = 0;
	const stats = new Signal(true);
	const probe = new Signal(undefined);
	const sample = new Signal(undefined);
	const transport = new Signal<Moq.Connection.Transport | undefined>("websocket");
	const echoPath = new Signal(Path.normalizeRelative("viewers"));
	const local = new Local({
		origin: new Signal(undefined),
		identity: Path.from("alice"),
		stats,
		probe,
		sample,
		transport,
		echoPath,
	});
	try {
		expect(broadcasts).toHaveLength(2);
		for (const props of broadcasts) {
			expect(props.stats).toBe(stats);
			expect(props.probe).toBe(probe);
			expect(props.sample).toBe(sample);
			expect(props.transport).toBe(transport);
			expect(props.echoPath).toBe(echoPath);
		}
	} finally {
		local.close();
	}
});

test("stats default to off", () => {
	const { local, broadcasts } = setup();
	try {
		for (const props of [broadcasts.camera, broadcasts.screen]) {
			expect((props.stats as Signal<boolean>).peek()).toBe(false);
			expect((props.echoPath as Signal<unknown>).peek()).toBeUndefined();
		}
	} finally {
		local.close();
	}
});
