import { expect, mock, test } from "bun:test";
import { Duration, Wall, yieldNow } from "@moq/clock";
import { Echo } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import { Bandwidth, Origin, Path } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { waitFor } from "./wait-for.test-util.ts";
import { stubSupport } from "./webcodecs.test-util.ts";

// Bun does not run Vite's worklet loader; these tests never create an AudioContext.
mock.module("./audio/render-worklet.ts?worklet", () => ({ default: async () => "blob:fake-render" }));

const { Player } = await import("./player.ts");

test.each(["table", "consumer", "structural"] as const)("Player borrows a %s origin", async (role) => {
	const producer = new Origin.Producer();
	const consumer = producer.consume();
	const table: Origin.Table = producer;
	const origins = {
		table,
		consumer,
		structural: {
			closed: consumer.closed,
			discovery: consumer.discovery,
			request: consumer.request.bind(consumer),
			follow: consumer.follow.bind(consumer),
			announced: consumer.announced.bind(consumer),
		},
	};
	const name = Path.from("live.hang");
	const player = new Player({ origin: origins[role], name, catalogFormat: "manual", catalog: {} });
	try {
		const active = player.broadcast.out.active.changed();
		const publication = producer.route(name);
		expect((await active)?.path).toBe(name);
		expect(player.in.origin.peek()).toBe(origins[role]);
		expect(player.broadcast.in.origin.peek()).toBe(origins[role]);

		player.close();
		// Closing a player should leave its borrowed origin and publication open.
		await yieldNow();
		expect(producer.closed.peek()).toBeUndefined();
		expect(publication.broadcast.closed.peek()).toBeUndefined();
	} finally {
		player.close();
		producer.close();
	}
});

test("Player owns the shared pipeline and feeds output policy into decoders", async () => {
	const enabled = new Signal(true);
	const paused = new Signal(false);
	const muted = new Signal(false);
	const player = new Player({ enabled, paused, audio: { muted }, video: { visible: "always" } });
	try {
		await waitFor(player.text.in.broadcast, (value) => value === player.broadcast);
		expect(player.video.source.in.broadcast.peek()).toBe(player.broadcast);
		expect(player.audio.source.in.broadcast.peek()).toBe(player.broadcast);
		expect(player.text.in.broadcast.peek()).toBe(player.broadcast);
		expect(player.video.sync).toBe(player.sync);
		expect(player.audio.sync).toBe(player.sync);
		expect(player.renderer.decoder).toBe(player.video);
		expect(player.emitter.decoder).toBe(player.audio);
		expect(player.video.in.enabled.peek()).toBe(true);
		expect(player.audio.in.enabled.peek()).toBe(true);
		expect(player.textRenderer.in.enabled.peek()).toBe(true);

		muted.set(true);
		await waitFor(player.audio.in.enabled, (value) => value === false);
		expect(player.audio.in.enabled.peek()).toBe(false);
		expect(player.video.in.enabled.peek()).toBe(true);

		paused.set(true);
		await waitFor(player.textRenderer.in.enabled, (value) => value === false);
		expect(player.textRenderer.in.enabled.peek()).toBe(false);
		// A paused player keeps one video frame as a poster.
		expect(player.video.in.enabled.peek()).toBe(true);

		enabled.set(false);
		await waitFor(player.video.in.enabled, (value) => value === false);
		expect(player.broadcast.in.enabled.peek()).toBe(false);
		expect(player.video.in.enabled.peek()).toBe(false);
		expect(player.audio.in.enabled.peek()).toBe(false);
		expect(player.textRenderer.in.enabled.peek()).toBe(false);
	} finally {
		player.close();
	}
});

test("a paused player without a canvas stops downloading after its first paced frame", async () => {
	const original = Object.getOwnPropertyDescriptor(globalThis, "VideoDecoder");
	const ready = Promise.withResolvers<VideoDecoderInit>();
	Object.defineProperty(globalThis, "VideoDecoder", {
		configurable: true,
		value: class {
			static async isConfigSupported() {
				return { supported: true };
			}
			constructor(callbacks: VideoDecoderInit) {
				ready.resolve(callbacks);
			}
			configure() {}
			close() {}
		},
	});
	const origin = new Origin.Producer();
	const name = Path.from("paused");
	const publication = origin.route(name);
	publication.broadcast.createTrack("video");
	const video = Catalog.VideoConfigSchema.parse({ codec: "vp8", container: { kind: "legacy" } });
	const paused = new Signal(true);
	const player = new Player({
		origin,
		name,
		paused,
		delay: "instant",
		catalogFormat: "manual",
		catalog: { video: { renditions: { video } } },
		video: { visible: "always" },
	});
	const scope = new Effect();
	try {
		const reader = player.video.frames.subscribe(scope).getReader();
		const codec = await ready.promise;
		const clock = player.sync.track({ target: new Signal<Duration | undefined>(undefined) });
		scope.cleanup(() => clock.close());
		clock.received(Duration.ZERO);
		const picture = {
			timestamp: 0,
			clone() {
				return { ...this };
			},
			close() {},
		};
		codec.output(picture as unknown as VideoFrame);
		const frame = (await reader.read()).value;
		expect(frame?.timestamp).toBe(0);
		frame?.close();
		await yieldNow();
		expect(player.video.in.enabled.peek()).toBe(false);
		paused.set(false);
		await yieldNow();
		expect(player.video.in.enabled.peek()).toBe(true);
	} finally {
		scope.close();
		player.close();
		publication.broadcast.close();
		origin.close();
		if (original) Object.defineProperty(globalThis, "VideoDecoder", original);
		else Reflect.deleteProperty(globalThis, "VideoDecoder");
	}
});

test("Player claims its viewer only while it downloads, and an override replaces the catalog's ceiling", async () => {
	const viewers = new Bandwidth.Viewers();
	const enabled = new Signal(true);
	const muted = new Signal(false);
	const max = new Signal<number | undefined>(1_500_000);
	const player = new Player({ enabled, audio: { muted }, video: { visible: "never" }, viewer: { viewers, max } });
	try {
		await waitFor(viewers.target, (value) => value === 1_500_000);
		expect(viewers.target.peek()).toBe(1_500_000);

		// The override, too, claims only while something downloads.
		muted.set(true);
		await waitFor(viewers.target, (value) => value === 0);
		expect(viewers.target.peek()).toBe(0);
		muted.set(false);
		await waitFor(viewers.target, (value) => value === 1_500_000);
		expect(viewers.target.peek()).toBe(1_500_000);

		enabled.set(false);
		await waitFor(viewers.target, (value) => value === 0);
		expect(viewers.target.peek()).toBe(0);

		enabled.set(true);
		max.set(0);
		// A zero override should leave the registry empty after re-enabling.
		await yieldNow();
		expect(viewers.target.peek()).toBe(0);

		// Without an override, a player with no catalog yet claims nothing.
		max.set(undefined);
		// An unset override with no catalog should still claim nothing.
		await yieldNow();
		expect(viewers.target.peek()).toBe(0);

		max.set(2_000_000);
		await waitFor(viewers.target, (value) => value === 2_000_000);
		expect(viewers.target.peek()).toBe(2_000_000);
	} finally {
		player.close();
	}
	await waitFor(viewers.target, (value) => value === 0);
	expect(viewers.target.peek()).toBe(0);
	viewers.close();
});

// Bun has no Web Audio. Park the graph for selected audio before it needs a worklet.
function stubAudioContext(): Disposable {
	const context = Object.getOwnPropertyDescriptor(globalThis, "AudioContext");
	globalThis.AudioContext = class extends EventTarget {
		state = "running";
		audioWorklet = { addModule: () => new Promise<void>(() => {}) };
		suspend = async () => {};
		resume = async () => {};
		close = async () => {};
	} as unknown as typeof AudioContext;
	return {
		[Symbol.dispose]() {
			if (context) Object.defineProperty(globalThis, "AudioContext", context);
			else Reflect.deleteProperty(globalThis, "AudioContext");
		},
	};
}

test("Player selects video from its viewer grant less audio, moving up as the grant rises", async () => {
	using _decoders = stubSupport({ video: () => true, audio: () => true });
	using _context = stubAudioContext();
	const estimate = new Signal<number | undefined>(undefined);
	const viewers = new Bandwidth.Viewers(estimate);
	const visible = new Signal<"always" | "never">("always");
	const video = (width: number, height: number, bitrate: number) =>
		Catalog.VideoConfigSchema.parse({
			codec: "avc1.640028",
			container: { kind: "legacy" },
			codedWidth: width,
			codedHeight: height,
			bitrate,
		});
	const catalog = {
		video: {
			renditions: {
				"360p": video(640, 360, 800_000),
				"1080p": video(1920, 1080, 4_000_000),
			},
		},
		audio: {
			renditions: {
				audio: Catalog.AudioConfigSchema.parse({
					codec: "opus",
					sampleRate: 48000,
					numberOfChannels: 2,
					container: { kind: "legacy" },
					bitrate: 100_000,
				}),
			},
		},
	};
	const player = new Player({
		name: Path.from("live"),
		catalogFormat: "manual",
		catalog,
		video: { visible },
		viewer: { viewers },
	});
	try {
		await waitFor(viewers.target, (value) => value === 5_100_000);
		// The 1080p rendition over the selection margin, plus audio.
		expect(viewers.target.peek()).toBe(5_100_000);
		// No estimate yet, so the claim has no grant.
		expect(player.out.grant.peek()).toBeUndefined();

		// An app-limited estimate funds only the small rendition.
		estimate.set(1_200_000);
		await waitFor(player.video.source.out.track, (value) => value === "360p");
		expect(player.video.source.out.track.peek()).toBe("360p");
		expect(player.out.grant.peek()).toBe(1_200_000);

		// Short of the target by one bit, the audio's share leaves too little for 1080p.
		estimate.set(5_099_999);
		// The estimate below the threshold should leave selection unchanged.
		await yieldNow();
		expect(player.video.source.out.track.peek()).toBe("360p");

		// A probe that reaches the target moves the viewer up.
		estimate.set(5_100_000);
		await waitFor(player.video.source.out.track, (value) => value === "1080p");
		expect(player.video.source.out.track.peek()).toBe("1080p");

		// Hidden video claims only audio, which says nothing about video: the selection holds.
		visible.set("never");
		await waitFor(viewers.target, (value) => value === 100_000);
		expect(viewers.target.peek()).toBe(100_000);
		expect(player.video.source.out.track.peek()).toBe("1080p");
	} finally {
		player.close();
		viewers.close();
	}
	// Closing releases the claim and its grant.
	expect(player.out.grant.peek()).toBeUndefined();
});

test("Player feedback merges each decoder's counters for the watched catalog", () => {
	const name = Path.from("room/live");
	const player = new Player({ name });
	try {
		const paths: Path.Valid[] = [];
		player.video.feedback = (path) => {
			paths.push(path);
			return { "video/hd": { frames: 3, decoded: 2 } };
		};
		player.audio.feedback = (path) => {
			paths.push(path);
			return { audio: { frames: 5, stalled: 250, arrival: { timestamp: 40, wall: 7 } } };
		};
		const feedback = player.feedback();
		expect(feedback).toEqual({
			"video/hd": { frames: 3, decoded: 2 },
			audio: { frames: 5, stalled: 250, arrival: { timestamp: 40, wall: 7 } },
		});
		expect(paths).toEqual([name, name]);

		// The counters parse as a feedback snapshot, ready to grade.
		const snapshot = Echo.SnapshotSchema.parse({ renditions: feedback });
		expect(snapshot.renditions?.audio?.stalled).toEqual(Duration.millis(250));
		expect(snapshot.renditions?.audio?.arrival?.timestamp).toEqual(Duration.millis(40));
		expect(snapshot.renditions?.audio?.arrival?.wall).toEqual(Wall.unixMillis(Catalog.MOQ_EPOCH_UNIX_MILLIS + 7));
	} finally {
		player.close();
	}
});

const alternatives = ["unselected captions", "selected captions", "instant audio"];
test.each(alternatives)("%s cannot hide a direct video refusal", async (other) => {
	using _context = stubAudioContext();
	using _audio = stubSupport({ audio: () => true });
	const instant = other === "instant audio";
	const original = Object.getOwnPropertyDescriptor(globalThis, "VideoDecoder");
	Object.defineProperty(globalThis, "VideoDecoder", {
		configurable: true,
		value: class {
			static async isConfigSupported() {
				return { supported: true };
			}
			configure() {}
			close() {}
		},
	});
	const owner = new Origin.Producer();
	const name = Path.from("replay/a");
	const recording = owner.route(name).broadcast;
	const visible = new Signal<"always" | "never">("always");
	const video = { codec: "vp8", container: { kind: "legacy" } };
	const audio = { codec: "opus", sampleRate: 48000, numberOfChannels: 2, container: { kind: "legacy" } };
	const catalog = new Signal(
		Catalog.RootSchema.parse({
			video: { renditions: { missing: video } },
			audio: instant ? { renditions: { audio } } : undefined,
			text: { renditions: { en: { format: "vtt", container: { kind: "raw" } } } },
		}),
	);
	const player = new Player({
		name,
		direct: { status: new Signal("connected" as const), consumeBroadcast: () => recording.consume() },
		catalogFormat: "manual",
		catalog,
		video: { visible },
		audio: { muted: !instant },
		delay: instant ? "instant" : "auto",
		text: { target: other === "selected captions" ? "en" : undefined },
	});
	try {
		await waitFor(player.broadcast.out.catalog, (value) => !!value?.text && !value.video?.renditions.missing);
		if (instant) await waitFor(player.audio.source.out.track, (value) => value === "audio");
		if (other === "selected captions") await waitFor(player.text.out.track, (value) => value === "en");
		await yieldNow();
		expect(player.broadcast.out.status.peek()).toBe("error");
		expect(player.broadcast.out.error.peek()).toBeInstanceOf(Error);
		recording.createTrack("working");
		catalog.set(Catalog.RootSchema.parse({ video: { renditions: { missing: video, working: video } } }));
		await waitFor(player.video.source.out.track, (value) => value === "working");
		await waitFor(player.broadcast.out.status, (value) => value === "live");
		visible.set("never");
		await waitFor(player.video.in.enabled, (value) => !value);
		await yieldNow();
		expect(player.broadcast.out.error.peek()).toBeUndefined();
		expect(player.broadcast.out.status.peek()).toBe("live");
	} finally {
		player.close();
		owner.close();
		if (original) Object.defineProperty(globalThis, "VideoDecoder", original);
		else Reflect.deleteProperty(globalThis, "VideoDecoder");
	}
});

test("Player can switch between direct and announced broadcasts", async () => {
	const owner = new Origin.Producer();
	const name = Path.from("replay/a");
	const selected = owner.route(Path.from("recording")).broadcast;
	const connection = { status: new Signal("connected" as const), consumeBroadcast: () => selected.consume() };
	const direct = new Signal<typeof connection | undefined>(connection);
	const player = new Player({ origin: owner, name, direct, catalogFormat: "manual", catalog: {} });
	try {
		await waitFor(player.broadcast.out.active, (broadcast) => broadcast?.path === Path.from("recording"));
		direct.set(undefined);
		owner.route(name);
		await waitFor(player.broadcast.out.active, (broadcast) => broadcast?.path === name);
		expect(selected.closed.peek()).toBeUndefined();
	} finally {
		player.close();
		owner.close();
	}
});
