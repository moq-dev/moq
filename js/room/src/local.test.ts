import { expect, mock, test } from "bun:test";
import type * as Moq from "@moq/net";
import { Path } from "@moq/net";
import type { Video } from "@moq/publish";
import { Signal } from "@moq/signals";
import type { LocalProps } from "./local.ts";

const sources: FakeSource[] = [];
const encoders: Record<string, unknown>[] = [];
const videos: FakeVideo[] = [];
const audios: FakeAudio[] = [];
class FakeSource {
	out = {
		source: new Signal<unknown>(undefined),
		state: new Signal<unknown>({ kind: "off" }),
		error: new Signal<Error | undefined>(undefined),
	};
	readonly props: Record<string, unknown>;
	retries = 0;
	closes = 0;
	constructor(props: Record<string, unknown>) {
		this.props = props;
		sources.push(this);
	}
	close() {
		this.closes++;
	}
}
// The camera and microphone reopen their device; a screen needs another picker, so it has no retry.
class FakeDevice extends FakeSource {
	retry() {
		if (!this.out.error.peek()) return;
		this.retries++;
		this.out.error.set(undefined);
	}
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
	readonly name: string;
	readonly props: Record<string, unknown>;
	readonly volume: unknown;
	readonly config: unknown;
	retries = 0;
	constructor(name: string, props: Record<string, unknown>) {
		super();
		this.name = name;
		this.props = props;
		this.volume = props.volume;
		this.config = props.config;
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
	constructor(name: string, props: Record<string, unknown>) {
		super(name, props);
		videos.push(this);
	}
}
class FakeAudio extends FakeEncoder {
	constructor(name: string, props: Record<string, unknown>) {
		super(name, props);
		audios.push(this);
	}
}
type BroadcastProps = { enabled: Signal<boolean> } & Record<string, unknown>;
const broadcasts: BroadcastProps[] = [];
let refusal: Error | undefined;
class FakeBroadcast {
	static readonly CATALOG_TRACK = "catalog.json";
	out = { active: new Signal(undefined) };
	catalog = { mutate: (fn: (value: object) => void) => fn({}) };
	constructor(props: BroadcastProps) {
		if (refusal) throw refusal;
		broadcasts.push(props);
	}
	close() {}
}
// Exercise room lifecycle wiring independently of camera drivers and browser workers.
mock.module("../../publish/src/index.ts", () => ({
	Source: { Camera: FakeDevice, Microphone: FakeDevice, Screen: FakeSource },
	Video: { Capture: FakePipeline, Encoder: FakeVideo },
	Audio: { Capture: FakeCapture, Encoder: FakeAudio },
	Broadcast: FakeBroadcast,
}));
const { Local } = await import("./local.ts");
async function flush() {
	for (let i = 0; i < 30; i++) await Promise.resolve();
}

function setup(props: Pick<LocalProps, "camera" | "microphone" | "screen"> = {}) {
	// Each test counts only its own Local's sources and encoders.
	sources.length = 0;
	encoders.length = 0;
	videos.length = 0;
	audios.length = 0;
	broadcasts.length = 0;
	const local = new Local({ origin: new Signal(undefined), identity: Path.from("alice"), ...props });
	const [camera, screenBroadcast] = broadcasts;
	if (!camera || !screenBroadcast) throw new Error("expected the camera and screen broadcasts");
	const [webcam, mic, screen] = sources;
	if (!webcam || !mic || !screen) throw new Error("expected a camera, a microphone and a screen");
	return { local, webcam, mic, screen, broadcasts: { camera, screen: screenBroadcast } };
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
	const { local, screen } = setup();
	try {
		await flush();
		expect(encoders).toHaveLength(6);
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
			for (const other of others) expect(other.error.peek()).toBeUndefined();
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
		const seen: (string | undefined)[] = [];
		const dispose = error.subscribe((value) => seen.push(value?.message));
		try {
			expect(error).not.toHaveProperty("set");
			expect(error.peek()).toBeUndefined();

			sd.out.error.set(new Error("no supported codec"));
			await flush();
			expect(seen).toEqual(["no supported codec"]);
			expect(other.error.peek()).toBeUndefined();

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

for (const kind of ["camera", "microphone"] as const) {
	test(`a ${kind} that will not open surfaces ahead of its encoding, and retries both`, () => {
		const { local, webcam, mic } = setup();
		const device = kind === "camera" ? webcam : mic;
		const encoder = kind === "camera" ? videos[0] : audios[0];
		try {
			const busy = new Error("device busy");
			encoder?.out.error.set(new Error("no supported codec"));
			device.out.error.set(busy);
			expect(local[kind].error.peek()).toBe(busy);
			for (const other of [local.screen, kind === "camera" ? local.microphone : local.camera])
				expect(other.error.peek()).toBeUndefined();
			local[kind].retry();
			expect(local[kind].error.peek()).toBeUndefined();
			expect([device.retries, encoder?.retries]).toEqual([1, 1]);
		} finally {
			local.close();
		}
	});
}

test("a read-only setting is refused before anything captures", () => {
	sources.length = 0;
	// It would otherwise be stored as the switch's value and read as on.
	const enabled = { peek: () => false, subscribe: () => () => {}, changed: () => () => {}, watch: () => () => {} };
	for (const props of [{ enabled }, { stats: enabled }, { camera: { enabled } }, { screen: { enabled } }]) {
		expect(
			() => new Local({ origin: new Signal(undefined), identity: Path.from("alice"), ...(props as object) }),
		).toThrow(TypeError);
	}
	expect(sources).toHaveLength(0);
});

test("a refused destination leaves no device open", () => {
	sources.length = 0;
	refusal = new TypeError("a connection supplies its own origin");
	try {
		expect(() => setup({ camera: { enabled: true } })).toThrow(refusal);
	} finally {
		refusal = undefined;
	}
	expect(sources.map(({ closes }) => closes)).toEqual([1, 1, 1]);
});

test("identity renames both broadcasts, and stays the caller's own signal", async () => {
	broadcasts.length = 0;
	const identity = new Signal(Path.from("alice"));
	const local = new Local({ origin: new Signal(undefined), identity });
	const names = () => broadcasts.map(({ name }) => (name as Signal<Path.Valid>).peek());
	try {
		expect(names()).toEqual([Path.from("alice/camera.hang"), Path.from("alice/screen.hang")]);
		expect(local.identity).toBe(identity);
		local.identity.set(Path.from("bob"));
		await flush();
		expect(names()).toEqual([Path.from("bob/camera.hang"), Path.from("bob/screen.hang")]);
	} finally {
		local.close();
	}
});

test("a connection reaches both broadcasts whole", () => {
	broadcasts.length = 0;
	const connection = new Signal<Moq.Connection | undefined>(undefined);
	const local = new Local({ connection, identity: Path.from("alice") });
	try {
		expect(broadcasts).toHaveLength(2);
		for (const props of broadcasts) {
			expect(props.connection).toBe(connection);
			for (const key of ["origin", "bandwidth", "probe", "sample", "transport"])
				expect(props[key]).toBeUndefined();
		}
		// The encoders draw from their broadcast's own allocator.
		expect(encoders.every((props) => props.bandwidth === undefined)).toBe(true);
	} finally {
		local.close();
	}
});

test("an origin's bandwidth and measurements, and the shared settings, reach both broadcasts", () => {
	broadcasts.length = 0;
	const stats = new Signal(true);
	const bandwidth = new Signal(undefined);
	const probe = new Signal(undefined);
	const sample = new Signal(undefined);
	const transport = new Signal<Moq.Connection.Transport | undefined>("websocket");
	const echoPath = new Signal<Path.Relative | undefined>(Path.normalizeRelative("viewers"));
	const local = new Local({
		origin: new Signal(undefined),
		identity: Path.from("alice"),
		stats,
		bandwidth,
		probe,
		sample,
		transport,
		echoPath,
	});
	try {
		expect(broadcasts).toHaveLength(2);
		for (const props of broadcasts) {
			expect(props.stats).toBe(stats);
			expect(props.bandwidth).toBe(bandwidth);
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

for (const kind of ["camera", "screen"] as const) {
	// Each capture's encoders, by the broadcast they publish on.
	const own = (local: InstanceType<typeof Local>) =>
		videos.filter((video) => video.props.broadcast === local[kind].broadcast);

	test(`the ${kind} encodes an hd and an sd rendition by default`, () => {
		const { local } = setup();
		const [hd, sd] = kind === "camera" ? [1280 * 720, 640 * 360] : [1920 * 1080, 960 * 540];
		try {
			expect(own(local).map(({ name, props }) => [name, props.config])).toEqual([
				["video/hd", { maxPixels: hd }],
				["video/sd", { maxPixels: sd }],
			]);
		} finally {
			local.close();
		}
	});

	test(`custom ${kind} renditions share one capture, and recover alone`, () => {
		const constraints = new Signal<Video.Constraints | undefined>({ frameRate: { ideal: 60 } });
		const live = new Signal<Video.Config | undefined>({ maxPixels: 3840 * 2160 });
		const renditions = { "video/uhd": live, "video/hd": { maxPixels: 1920 * 1080 }, slides: {} };
		const { local, webcam, screen } = setup({ [kind]: { constraints, renditions } });
		try {
			// The caller's own signals, so a later write reaches the device and the encoder.
			expect(kind === "camera" ? webcam.props.constraints : screen.props.video).toBe(constraints);
			const encoders = own(local);
			expect(encoders.map(({ name, props }) => [name, props.config])).toEqual(Object.entries(renditions));
			expect(encoders[0]?.props.config).toBe(live);
			for (const { props } of encoders) expect(props.capture).toBe(local[kind].capture);

			// Every subset of failures should report the first in order and retry just the failed ones.
			const failures = encoders.map(({ name }) => new Error(name));
			for (let mask = 0; mask < 1 << encoders.length; mask++) {
				const expected = encoders.map((video, i) => {
					const failed = (mask & (1 << i)) !== 0;
					video.out.error.set(failed ? failures[i] : undefined);
					return video.retries + Number(failed);
				});
				expect(local[kind].error.peek()).toBe(failures.find((_, i) => mask & (1 << i)));
				local[kind].retry();
				expect(encoders.map((video) => video.retries)).toEqual(expected);
				expect(local[kind].error.peek()).toBeUndefined();
			}
		} finally {
			local.close();
		}
	});

	for (const renditions of [{}, { "": {} }, { audio: {} }, { "catalog.json": {} }, { "hang/user.json": {} }]) {
		test(`the ${kind} refuses to encode ${JSON.stringify(renditions)} before opening anything`, () => {
			sources.length = 0;
			broadcasts.length = 0;
			expect(() => setup({ [kind]: { enabled: true, renditions } })).toThrow(RangeError);
			expect(sources).toHaveLength(0);
			expect(broadcasts).toHaveLength(0);
		});
	}
}

test("the microphone and the share's audio take the same settings", () => {
	const volume = new Signal(0.5);
	const { local } = setup({ microphone: { volume }, screen: { audio: { volume: 2, constraints: false } } });
	try {
		expect(local.microphone.volume).toBe(volume);
		expect(audios.map(({ props }) => props.volume)).toEqual([volume, 2]);
		expect(Object.keys(local.microphone)).toEqual(expect.arrayContaining(Object.keys(local.screen.audio)));
	} finally {
		local.close();
	}
});
