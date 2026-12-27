import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed, Wall, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Echo } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import { Bandwidth, Origin, Path } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { Player } from "./player.ts";
import { waitFor } from "./wait-for.test-util.ts";
import { stubSupport } from "./webcodecs.test-util.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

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

test("attaching the first canvas keeps an always-visible decoder running", async () => {
	const canvas = new Signal<HTMLCanvasElement | undefined>(undefined);
	const player = new Player({ video: { canvas, visible: "always", backend: "2d" } });
	const enabled = player.video.in.enabled;
	try {
		await waitFor(enabled, Boolean);
		const changes: boolean[] = [];
		const stop = enabled.subscribe((value) => changes.push(value));
		// A context request proves the lazy renderer started, without reading player.renderer.
		const requested = new Signal(false);
		canvas.set({
			getContext() {
				requested.set(true);
				return null;
			},
		} as unknown as HTMLCanvasElement);
		await waitFor(requested, Boolean);
		stop();
		expect(changes).not.toContain(false);
		expect(enabled.peek()).toBe(true);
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

test("audio-only playback and feedback skip video probes until a compositor starts", async () => {
	const probed = new Signal(false);
	using _support = stubSupport({
		video: () => {
			probed.set(true);
			return true;
		},
	});
	const visible = new Signal<"always" | "never">("never");
	const video = Catalog.VideoConfigSchema.parse({ codec: "vp8", container: { kind: "legacy" } });
	const player = new Player({
		catalogFormat: "manual",
		catalog: { video: { renditions: { hd: video } } },
		video: { visible },
	});
	try {
		await waitFor(player.broadcast.out.catalog, (catalog) => !!catalog?.video);
		expect(player.feedback()).toEqual({});
		await yieldNow();
		expect(probed.peek()).toBe(false);

		visible.set("always");
		await waitFor(probed, Boolean);
		const decoder = player.video;
		await waitFor(decoder.source.out.track, (track) => track === "hd");
		expect(decoder.in.enabled.peek()).toBe(true);
		visible.set("never");
		await waitFor(decoder.in.enabled, (enabled) => !enabled);
		expect(player.video).toBe(decoder);
		expect(player.renderer.decoder).toBe(decoder);
	} finally {
		player.close();
	}
});

test("selecting captions after startup attaches the overlay to the same source and clock", async () => {
	const target = new Signal<string | undefined>(undefined);
	const container = new Signal<HTMLElement | undefined>(undefined);
	const overlay = {} as HTMLElement;
	const player = new Player({
		text: { target, container },
		catalogFormat: "manual",
		catalog: {
			text: {
				renditions: {
					en: {
						format: "vtt",
						role: "caption",
						container: { kind: "loc" },
						delay: Catalog.u53(300),
					},
				},
			},
		},
	});
	try {
		const source = player.text;
		await yieldNow();
		target.set("en");
		await waitFor(source.out.track, (track) => track === "en");
		expect(player.sync.out.delay.peek()).toEqual(Duration.ZERO);
		container.set(overlay);
		await waitFor(player.sync.out.delay, (delay) => delay.eq(Duration.millis(300)));
		expect(player.textRenderer.source).toBe(source);
		expect(player.textRenderer.sync).toBe(player.sync);
		expect(player.textRenderer.in.container.peek()).toBe(overlay);
		expect(player.textRenderer.source.in.target.peek()).toBe("en");
	} finally {
		player.close();
	}
});

test("a local duration seek supersedes a wall-clock lookup before the archive loads", async () => {
	const player = new Player({ mode: "dvr" });
	try {
		player.seek(Wall.unixMillis(Catalog.MOQ_EPOCH_UNIX_MILLIS));
		expect(player.sync.origin.peek().pending).toBe(true);
		player.seek(Duration.secs(3));
		await yieldNow();
		expect(player.sync.origin.peek().pending).toBeUndefined();
		expect(player.sync.origin.peek().start).toEqual(Duration.secs(3));
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);
	} finally {
		player.close();
	}
});
