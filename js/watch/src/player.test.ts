import { expect, mock, test } from "bun:test";
import * as Catalog from "@moq/hang/catalog";
import { Bandwidth, Origin, Path } from "@moq/net";
import { Signal } from "@moq/signals";
import { stubSupport } from "./webcodecs.test-util.ts";

// Bun does not run Vite's worklet loader; these tests never create an AudioContext.
mock.module("./audio/render-worklet.ts?worklet", () => ({ default: async () => "blob:fake-render" }));

const { Player } = await import("./player.ts");

async function flush() {
	for (let i = 0; i < 10; i++) await Promise.resolve();
}

test("Player refuses the renamed reload, announced, and buffer inputs", () => {
	expect(() => new Player({ reload: true } as never)).toThrow("`reload` was renamed to `follow`");
	expect(() => new Player({ announced: true } as never)).toThrow("`announced` was renamed to `follow`");
	expect(() => new Player({ buffer: 1000 } as never)).toThrow("`buffer` was renamed to `lookahead`");
});

test("Player links to a shared sync through its catalog clock, and plays alone without one", async () => {
	const { Sync } = await import("./sync.ts");
	const group = new Sync();
	const clock = { wall: Catalog.u53(1_000_000), timescale: 1_000_000 };
	const timed = new Player({ catalogFormat: "manual", catalog: { sync: { clock } }, sync: group });
	const untimed = new Player({ catalogFormat: "manual", catalog: {}, sync: group });
	const alone = new Player({ catalogFormat: "manual", catalog: { sync: { clock } } });
	try {
		await flush();
		expect(timed.sync.in.clock.peek()).toEqual(clock);
		expect(timed.sync.out.outOfSync.peek()).toBe(false);
		// A catalog without a clock plays apart at once, before it subscribes at the group's delay.
		expect(untimed.sync.in.clock.peek()).toBeNull();
		expect(untimed.sync.out.outOfSync.peek()).toBe(true);
		expect(alone.sync.in.sync.peek()).toBeUndefined();
		expect(alone.sync.out.outOfSync.peek()).toBe(false);
	} finally {
		for (const player of [timed, untimed, alone]) player.close();
		group.close();
	}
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
		await flush();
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
		await flush();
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
		await flush();
		expect(player.audio.in.enabled.peek()).toBe(false);
		expect(player.video.in.enabled.peek()).toBe(true);

		paused.set(true);
		await flush();
		expect(player.textRenderer.in.enabled.peek()).toBe(false);
		// A paused player keeps one video frame as a poster.
		expect(player.video.in.enabled.peek()).toBe(true);

		enabled.set(false);
		await flush();
		expect(player.broadcast.in.enabled.peek()).toBe(false);
		expect(player.video.in.enabled.peek()).toBe(false);
		expect(player.audio.in.enabled.peek()).toBe(false);
		expect(player.textRenderer.in.enabled.peek()).toBe(false);
	} finally {
		player.close();
	}
});

test("Player claims its viewer only while it downloads, and an override replaces the catalog's ceiling", async () => {
	const viewers = new Bandwidth.Viewers();
	const enabled = new Signal(true);
	const muted = new Signal(false);
	const max = new Signal<number | undefined>(1_500_000);
	const player = new Player({ enabled, audio: { muted }, video: { visible: "never" }, viewer: { viewers, max } });
	try {
		await flush();
		expect(viewers.target.peek()).toBe(1_500_000);

		// The override, too, claims only while something downloads.
		muted.set(true);
		await flush();
		expect(viewers.target.peek()).toBe(0);
		muted.set(false);
		await flush();
		expect(viewers.target.peek()).toBe(1_500_000);

		enabled.set(false);
		await flush();
		expect(viewers.target.peek()).toBe(0);

		enabled.set(true);
		max.set(0);
		await flush();
		expect(viewers.target.peek()).toBe(0);

		// Without an override, a player with no catalog yet claims nothing.
		max.set(undefined);
		await flush();
		expect(viewers.target.peek()).toBe(0);

		max.set(2_000_000);
		await flush();
		expect(viewers.target.peek()).toBe(2_000_000);
	} finally {
		player.close();
	}
	await flush();
	expect(viewers.target.peek()).toBe(0);
	viewers.close();
});

test("Player selects video from its viewer grant less audio, moving up as the grant rises", async () => {
	// Bun has no WebCodecs or Web Audio: accept every rendition so selection runs, and park the
	// audio graph, which builds for any selected rendition, before it needs a worklet.
	using _decoders = stubSupport({ video: () => true, audio: () => true });
	const context = Object.getOwnPropertyDescriptor(globalThis, "AudioContext");
	globalThis.AudioContext = class extends EventTarget {
		state = "running";
		audioWorklet = { addModule: () => new Promise<void>(() => {}) };
		suspend = async () => {};
		resume = async () => {};
		close = async () => {};
	} as unknown as typeof AudioContext;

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
		// The support probes answer through several promise hops, then wake selection.
		while (player.video.source.out.track.peek() === undefined) await flush();
		await flush();
		// The 1080p rendition over the selection margin, plus audio.
		expect(viewers.target.peek()).toBe(5_100_000);

		// An app-limited estimate funds only the small rendition.
		estimate.set(1_200_000);
		await flush();
		expect(player.video.source.out.track.peek()).toBe("360p");

		// Short of the target by one bit, the audio's share leaves too little for 1080p.
		estimate.set(5_099_999);
		await flush();
		expect(player.video.source.out.track.peek()).toBe("360p");

		// A probe that reaches the target moves the viewer up.
		estimate.set(5_100_000);
		await flush();
		expect(player.video.source.out.track.peek()).toBe("1080p");

		// Hidden video claims only audio, which says nothing about video: the selection holds.
		visible.set("never");
		await flush();
		expect(viewers.target.peek()).toBe(100_000);
		expect(player.video.source.out.track.peek()).toBe("1080p");
	} finally {
		player.close();
		viewers.close();
		if (context) Object.defineProperty(globalThis, "AudioContext", context);
		else delete (globalThis as { AudioContext?: unknown }).AudioContext;
	}
});

// The decoder latching a failure is covered in video/decoder.test.ts; the player reads `failed`.
test("Player keeps placing its group's playhead through an outgoing rendition's error", async () => {
	using _decoders = stubSupport({ video: () => true, audio: () => true });
	const catalog = {
		video: {
			renditions: {
				"360p": Catalog.VideoConfigSchema.parse({
					codec: "avc1.640028",
					container: { kind: "legacy" },
					codedWidth: 640,
					codedHeight: 360,
				}),
			},
		},
	};
	const player = new Player({
		name: Path.from("live"),
		catalogFormat: "manual",
		catalog,
		video: { visible: "always" },
	});
	try {
		// Waits on the config itself, not on any clock: the test runner's timeout bounds it.
		const config = player.video.source.out.config;
		while (config.peek() === undefined) await config.changed();
		expect(player.video.source.out.config.peek()).toBeDefined();
		await flush();
		expect(player.sync.in.video.peek()).toBe(true);

		// An outgoing rendition's error, which the selected one playing clears: video still shows.
		(player.video.out.error as Signal<Error | undefined>).set(new DOMException("invalid", "EncodingError"));
		await flush();
		expect(player.sync.in.video.peek()).toBe(true);
	} finally {
		player.close();
	}
});

test("Player keeps placing its group's playhead while its catalog is gone, and lets go when it has no video", async () => {
	using _decoders = stubSupport({ video: () => true, audio: () => true });
	const video = Catalog.VideoConfigSchema.parse({
		codec: "avc1.640028",
		container: { kind: "legacy" },
		codedWidth: 640,
		codedHeight: 360,
	});
	const catalog = new Signal<Catalog.Root | undefined>({ video: { renditions: { "360p": video } } } as Catalog.Root);
	const player = new Player({
		name: Path.from("live"),
		catalogFormat: "manual",
		catalog,
		video: { visible: "always" },
	});
	try {
		const config = player.video.source.out.config;
		while (config.peek() === undefined) await config.changed();
		await flush();
		expect(player.sync.in.video.peek()).toBe(true);

		// A publisher restart withdraws the catalog until the new one arrives: the tile still shows
		// video, so the member keeps its place on the group's timeline.
		catalog.set(undefined);
		await flush();
		expect(player.sync.in.video.peek()).toBe(true);

		// A catalog without video: nothing to show, so it only follows the playhead.
		catalog.set({} as Catalog.Root);
		await flush();
		expect(player.sync.in.video.peek()).toBe(false);
	} finally {
		player.close();
	}
});

test("Player keeps placing its group's playhead while a returning catalog's video is still being probed", async () => {
	let release: (supported: boolean) => void = () => {};
	let held = false;
	using _decoders = stubSupport({
		video: () => (held ? new Promise<boolean>((resolve) => (release = resolve)) : true),
		audio: () => true,
	});
	const rendition = (codec: string) =>
		Catalog.VideoConfigSchema.parse({ codec, container: { kind: "legacy" }, codedWidth: 640, codedHeight: 360 });
	const catalog = new Signal<Catalog.Root | undefined>({
		video: { renditions: { a: rendition("avc1.640028") } },
	} as Catalog.Root);
	const player = new Player({
		name: Path.from("live"),
		catalogFormat: "manual",
		catalog,
		video: { visible: "always" },
	});
	try {
		const config = player.video.source.out.config;
		while (config.peek() === undefined) await config.changed();
		await flush();
		expect(player.sync.in.video.peek()).toBe(true);

		// The publisher restarts: its catalog goes, then returns with a rendition still to be probed.
		held = true;
		catalog.set(undefined);
		await flush();
		catalog.set({ video: { renditions: { b: rendition("avc1.64002a") } } } as Catalog.Root);
		await flush();
		expect(player.video.source.pending.peek()).toBe(true);
		expect(player.sync.in.video.peek()).toBe(true);

		release(true);
		while (config.peek() === undefined) await config.changed();
		await flush();
		expect(player.sync.in.video.peek()).toBe(true);
	} finally {
		player.close();
	}
});
