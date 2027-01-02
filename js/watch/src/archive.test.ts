import { afterEach, expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration, type Wall } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Origin, Path, Time } from "@moq/net";
import { Signal } from "@moq/signals";
import { accept, connect } from "../../net/src/connection/index.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { createMockTransportPair, manual } from "../../net/src/mock.ts";
import { defined } from "./defined.test-util.ts";
import { browser, DECODE, PACKET, QUANTUM_MS } from "./playback.test-util.ts";
import { Player } from "./player.ts";
import { FRAME, frames, GOP, NAME, type RecordOptions, record } from "./recording.test-util.ts";
import type * as Video from "./video/index.ts";

const ARCHIVE = Path.from("archive/recording");
// The live broadcast keeps 2 s behind its edge at 6 s, whose newest group starts at 5 s.
const MAX_AGE = Duration.secs(2);
const EDGE = 6 * GOP;
const OTHER = Path.from("archive/other");
const LIVE = 0;
const RECORDED = 7;
const REMADE = 9;
// PTS zero of the live broadcast, in microseconds since the MoQ epoch.
const EPOCH = 200_000_000_000_000;
const clockAt = (shift: number) => Catalog.ClockSchema.parse({ wall: EPOCH - shift * 1000 });
const wallAt = (pts: number): Wall => Catalog.wallClockTime(clockAt(0), pts, 1000);

// Clean up any active rewind fixture even when a test fails or hits Bun's timeout before `finally` runs.
let activeCleanup: (() => Promise<void>) | undefined;
afterEach(async () => {
	await activeCleanup?.();
});

type Options = {
	/** How far the archive's own timeline runs ahead of the live one, in ms: shared unless set. */
	shift?: number;
	/** Publish no clock on either broadcast. */
	unclocked?: boolean;
	/** Publish no clock on the archive alone. */
	bare?: boolean;
	/** The spans the archive recorded, in live ms: everything up to a second behind the edge unless set. */
	recorded?: [number, number][];
	/** End the archive after what it recorded. */
	ended?: boolean;
	/** An initial catalog update before the recorded spans. */
	firstCatalog?: { at: number; catalog: Catalog.Root };
	/** A final catalog update at the end of the recorded media. */
	lastCatalog?: Catalog.Root;
	/** Publish no live broadcast. */
	offline?: boolean;
	/** Publish no archive, though the player names one. */
	missing?: boolean;
	/** Name no archive. */
	unnamed?: boolean;
	mode?: "live" | "dvr";
	/** Start disabled. */
	disabled?: boolean;
	/** List an audio track in the live catalog that never publishes. */
	silent?: boolean;
	/** Publish live video without audio. */
	videoOnly?: boolean;
	/** Publish a second archive, at `OTHER`, this far ahead of the live timeline in ms. */
	other?: number;
	live?: RecordOptions;
};

type Picture = { at: number; timestamp: number; publisher: number };

// Play a live broadcast that keeps publishing in real time, beside an archive of its past.
async function rewind(
	options: Options,
	run: (ctx: {
		player: InstanceType<typeof Player>;
		device: ReturnType<typeof browser>;
		mode: Signal<"live" | "dvr">;
		paused: Signal<boolean>;
		name: Signal<Path.Valid>;
		enabled: Signal<boolean>;
		archive: Signal<Path.Valid | undefined>;
		muted: Signal<boolean>;
		visible: Signal<Video.Visible>;
		/** Take the live broadcast away. */
		leave: () => void;
		/** The newest media the live broadcast published, in ms. */
		edge: () => number;
		/** Let `duration` ms pass, collecting each painted picture and when audio sounded. */
		watch: (duration: number) => Promise<{ pictures: Picture[]; audible: number[] }>;
	}) => Promise<void>,
) {
	const scope = new DisposableStack();
	const clock = manual();
	let pending: Promise<unknown> | undefined;
	let cleaned = false;
	const cleanup = async () => {
		if (cleaned) return;
		cleaned = true;
		if (activeCleanup === cleanup) activeCleanup = undefined;
		using _installed = clock;
		scope.dispose();
		await pending;
		await clock.advance(Duration.ZERO);
	};
	activeCleanup = cleanup;
	const during = async <T>(work: Promise<T>): Promise<T> => {
		pending = Promise.allSettled([work]);
		await pending;
		if (scope.disposed) await new Promise<never>(() => {});
		return work;
	};
	try {
		clock.jump(Duration.secs(1));
		const device = scope.use(browser(undefined));
		const shift = options.shift ?? 0;
		const sync = (shift: number) => (options.unclocked ? undefined : { clock: clockAt(shift) });
		const relay = new Origin.Producer();
		scope.defer(() => relay.close());
		const live = options.offline ? undefined : record(relay, { maxAge: MAX_AGE, sync: sync(0), ...options.live });
		scope.defer(() => live?.close());
		live?.session(LIVE, 0, { video: true, audio: !options.videoOnly, silent: options.silent });
		live?.write(0, EDGE);
		const archive = options.missing
			? undefined
			: record(relay, { name: ARCHIVE, maxAge: null, sync: options.bare ? undefined : sync(shift) });
		scope.defer(() => archive?.close());
		const spans = options.recorded ?? [[0, EDGE - GOP]];
		if (options.firstCatalog)
			archive?.catalog.update(
				options.firstCatalog.catalog,
				Time.Timestamp.fromMillis(options.firstCatalog.at + shift),
			);
		archive?.session(RECORDED, spans[0][0] + shift);
		for (const [i, [from, to]] of spans.entries()) {
			archive?.write(from + shift, to + shift);
			if (i < spans.length - 1) archive?.pause(to + shift);
		}
		if (options.lastCatalog)
			archive?.catalog.update(options.lastCatalog, Time.Timestamp.fromMillis(defined(spans.at(-1))[1] + shift));
		if (options.ended) archive?.finish();
		const other =
			options.other === undefined
				? undefined
				: record(relay, { name: OTHER, maxAge: null, sync: sync(options.other) });
		scope.defer(() => other?.close());
		other?.session(REMADE, options.other ?? 0);
		other?.write(options.other ?? 0, (options.other ?? 0) + EDGE - GOP);
		// A real session, whose discovery tells a broadcast that isn't there.
		const origin = new Origin.Producer();
		scope.defer(() => origin.close());
		const url = new URL("https://relay.example/room");
		const pair = createMockTransportPair(Lite.ALPN_07);
		scope.defer(() => pair.server.close());
		const sessions = await during(
			Promise.all([
				connect({ url, transport: pair.client, consume: origin }),
				accept({ transport: pair.server, url, publish: relay.consume() }),
			]),
		);
		scope.defer(() => {
			for (const session of sessions) session.abort();
		});
		const mode = new Signal<"live" | "dvr">(options.mode ?? "dvr");
		const paused = new Signal(false);
		const name = new Signal<Path.Valid>(NAME);
		const enabled = new Signal(!options.disabled);
		const path = new Signal<Path.Valid | undefined>(options.unnamed ? undefined : ARCHIVE);
		const muted = new Signal(options.silent ?? false);
		const visible = new Signal<Video.Visible>("always");
		const player = new Player({
			origin,
			name,
			archive: path,
			mode,
			paused,
			enabled,
			video: { canvas: device.canvas, visible, backend: "2d" },
			audio: { muted },
		});
		scope.defer(() => player.close());
		let edge = EDGE;
		let elapsed = 0;
		let left = false;
		const leave = () => {
			left = true;
			live?.close();
		};
		const watch = async (duration: number) => {
			const pictures: Picture[] = [];
			const audible: number[] = [];
			for (let i = 0; i * QUANTUM_MS < duration; i++) {
				if (scope.disposed) await new Promise<never>(() => {});
				const at = i * QUANTUM_MS;
				for (; edge < EDGE + elapsed; edge += PACKET) if (!left) live?.write(edge, edge + PACKET);
				if (device.quantum()?.some((sample) => sample !== 0)) audible.push(at);
				const picture = device.refresh();
				const last = pictures.at(-1);
				if (picture && (last?.timestamp !== picture.timestamp / 1000 || last?.publisher !== picture.publisher))
					pictures.push({ at, timestamp: picture.timestamp / 1000, publisher: picture.publisher });
				await during(clock.advance(Duration.millis(QUANTUM_MS)));
				elapsed += QUANTUM_MS;
			}
			return { pictures, audible };
		};
		await watch(DECODE);
		await run({
			player,
			device,
			mode,
			paused,
			name,
			enabled,
			archive: path,
			muted,
			visible,
			leave,
			edge: () => edge,
			watch,
		});
	} finally {
		await cleanup();
	}
}

const times = (pictures: Picture[]) => pictures.map(({ timestamp }) => timestamp);
const publishers = (pictures: Picture[]) => [...new Set(pictures.map(({ publisher }) => publisher))];
// What was painted once a seek's own media replaced the held picture.
const since = (pictures: Picture[], publisher: number, from: number) => {
	const index = pictures.findIndex((picture) => picture.publisher === publisher && picture.timestamp >= from);
	return index < 0 ? [] : pictures.slice(index);
};

const SETTLE = GOP / 4;
const SAMPLE = 17 * FRAME;

test("a seek within the live broadcast's max age plays from its cache", async () => {
	await rewind({}, async ({ player, watch }) => {
		player.seek(Duration.millis(5 * GOP));
		const { pictures, audible } = await watch(22 * FRAME);
		const played = since(pictures, LIVE, 5 * GOP);
		expect(times(played).slice(0, 20)).toEqual(frames(5 * GOP, 5 * GOP + 20 * FRAME));
		expect(publishers(pictures)).toEqual([LIVE]);
		expect(audible.length).toBeGreaterThan(0);
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);
	});
});

test("a seek past the max age plays from the archive", async () => {
	await rewind({}, async ({ player, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		const { pictures, audible } = await watch(2 * GOP);
		const played = since(pictures, RECORDED, 0);
		expect(times(played).slice(0, 40)).toEqual(frames(2 * GOP, 2 * GOP + 40 * FRAME));
		expect(publishers(played)).toEqual([RECORDED]);
		expect(audible.at(-1)).toBeGreaterThan(2 * GOP - FRAME);
		expect(player.out.broadcast?.peek()).not.toBe(player.broadcast);
		expect(player.broadcast.out.status.peek()).toBe("live");

		// Relative to the playhead, still on the archive's timeline.
		const now = defined(player.sync.now()).asMillis();
		expect(now).toBeGreaterThan(3 * GOP);
		player.seek(Duration.millis(GOP));
		const back = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(back.filter(({ timestamp }) => timestamp < 3 * GOP)).slice(0, 15)).toEqual(
			frames(GOP, GOP + 15 * FRAME),
		);

		// Forward into what the live broadcast still holds, on the live timeline again.
		player.seek(Duration.millis(8 * GOP));
		const forward = since((await watch(SAMPLE)).pictures, LIVE, 0);
		expect(times(forward).slice(0, 15)).toEqual(frames(8 * GOP, 8 * GOP + 15 * FRAME));
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);
	});
});

test("a wall-clock seek lands on the same moment of either broadcast", async () => {
	await rewind({}, async ({ player, watch }) => {
		player.seek(wallAt(2 * GOP));
		const old = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(old).slice(0, 15)).toEqual(frames(2 * GOP, 2 * GOP + 15 * FRAME));
		player.seek(wallAt(6 * GOP));
		const recent = since((await watch(SAMPLE)).pictures, LIVE, 0);
		expect(times(recent).slice(0, 15)).toEqual(frames(6 * GOP, 6 * GOP + 15 * FRAME));
	});
});

test("returning to live from the archive joins the live edge once", async () => {
	await rewind({}, async ({ player, mode, edge, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		await watch(SETTLE);
		mode.set("live");
		const from = edge();
		const { pictures, audible } = await watch(GOP + GOP / 2);
		const played = since(pictures, LIVE, 0);
		// The archive's picture holds until the live one replaces it, for good.
		expect(publishers(pictures)).toEqual([RECORDED, LIVE]);
		expect(played[0].timestamp).toBeGreaterThan(from - GOP);
		expect(times(played)).toEqual([...new Set(times(played))].sort((a, b) => a - b));
		expect(defined(played.at(-1)).timestamp).toBeGreaterThan(edge() - GOP / 2);
		expect(audible.length).toBeGreaterThan(GOP / QUANTUM_MS);
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);

		// Rewinding once more finds the archive again.
		mode.set("dvr");
		player.seek(Duration.millis(GOP));
		const again = (await watch(SAMPLE)).pictures;
		// Nothing of the live history shows while the seek settles.
		expect(again.filter(({ publisher, timestamp }) => publisher === LIVE && timestamp < from - GOP)).toEqual([]);
		expect(times(since(again, RECORDED, 0)).slice(0, 15)).toEqual(frames(GOP, GOP + 15 * FRAME));
	});
});

test("a seek into an entirely skipped final archive catalog continues on live", async () => {
	const next = { version: 6, ...Catalog.VideoConfigSchema.parse({ codec: "vp8" }) };
	const lastCatalog = { video: { renditions: { next } } };
	await rewind({ recorded: [[0, GOP]], lastCatalog, ended: true }, async ({ player, watch }) => {
		const visits: [Path.Valid, string][] = [];
		onTestFinished(
			player.out.broadcast.subscribe((broadcast) => {
				visits.push([broadcast.path.peek(), broadcast.out.status.peek()]);
			}),
		);
		player.seek(Duration.millis(2 * GOP));
		const { pictures } = await watch(SETTLE);
		expect(visits).toEqual([
			[ARCHIVE, "unsupported"],
			[NAME, "live"],
		]);
		expect(pictures.at(-1)?.publisher).toBe(LIVE);
	});
});

test("a seek into an unfinished entirely skipped archive catalog falls back to live", async () => {
	const next = { version: 6, ...Catalog.VideoConfigSchema.parse({ codec: "vp8" }) };
	const lastCatalog = { video: { renditions: { next } } };
	await rewind({ recorded: [[0, GOP]], lastCatalog, ended: false }, async ({ player, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		const { pictures } = await watch(SETTLE);
		expect(player.out.broadcast.peek()).toBe(player.broadcast);
		expect(pictures.at(-1)?.publisher).toBe(LIVE);
	});
});

test("a seek into earlier readable history plays from an archive whose latest catalog is skipped", async () => {
	const next = { version: 6, ...Catalog.VideoConfigSchema.parse({ codec: "vp8" }) };
	const lastCatalog = { video: { renditions: { next } } };
	await rewind({ recorded: [[0, GOP]], lastCatalog, ended: false }, async ({ player, watch }) => {
		player.seek(Duration.millis(0));
		const { pictures } = await watch(SAMPLE);
		expect(publishers(since(pictures, RECORDED, 0))).toEqual([RECORDED]);
	});
});

test("a seek into an unreadable stretch before later readable history still plays the archive", async () => {
	const next = { version: 6, ...Catalog.VideoConfigSchema.parse({ codec: "vp8" }) };
	const skipped = { video: { renditions: { next } } };
	await rewind(
		{
			firstCatalog: { at: 0, catalog: skipped },
			recorded: [[3 * GOP, 5 * GOP]],
			ended: false,
		},
		async ({ player, watch }) => {
			player.seek(Duration.millis(GOP));
			const { pictures } = await watch(GOP);
			expect(publishers(since(pictures, RECORDED, 3 * GOP))).toEqual([RECORDED]);
		},
	);
});

test("the end of the archive splices onto the live broadcast", async () => {
	const shift = 100 * GOP;
	await rewind({ shift, recorded: [[0, 4 * GOP]], ended: true }, async ({ player, watch }) => {
		player.seek(Duration.millis(3 * GOP));
		const { pictures } = await watch(GOP + GOP / 2);
		const played = since(pictures, RECORDED, 0);
		expect(publishers(played)).toEqual([RECORDED, LIVE]);
		// On one timeline, nothing repeats or steps back.
		const spliced = played.map(({ publisher, timestamp }) => (publisher === LIVE ? timestamp : timestamp - shift));
		for (let i = 1; i < spliced.length; i++) expect(spliced[i]).toBeGreaterThan(spliced[i - 1]);
		const first = defined(played.find(({ publisher }) => publisher === LIVE)).timestamp;
		// The playhead trails live by more than its cache holds, so what neither kept is a gap.
		expect(first).toBe(EDGE + GOP - MAX_AGE.asMillis());
	});
});

test.each([2, 8])("fast playback at %dx crosses from the archive to live, then keeps to its edge", async (speed) => {
	const shift = 100 * GOP;
	await rewind({ shift, recorded: [[0, 5 * GOP]], ended: true }, async ({ player, edge, watch }) => {
		player.controls.speed.set(speed);
		player.seek(Duration.millis(GOP));
		const { pictures } = await watch(8 * GOP);
		const played = since(pictures, RECORDED, 0);
		expect(publishers(played)).toEqual([RECORDED, LIVE]);
		expect(player.out.broadcast.peek()).toBe(player.broadcast);
		// Caught up, so it plays at normal speed just behind the edge, with sound.
		expect(player.controls.speed.peek()).toBe(speed);
		expect(player.sync.speed.peek()).toBe(1);
		expect(edge() - defined(player.sync.now()).asMillis()).toBeLessThan(GOP);
		expect((await watch(GOP)).audible.length).toBeGreaterThan(GOP / 2 / QUANTUM_MS);
	});
});

test("a seek past the max age finds the archive while skimming", async () => {
	await rewind({}, async ({ player, watch }) => {
		player.seek(Duration.millis(5 * GOP));
		await watch(SETTLE);
		player.controls.speed.set(8);
		player.seek(Duration.millis(0));
		const { pictures } = await watch(GOP / 2);
		expect(publishers(since(pictures, RECORDED, 0))).toEqual([RECORDED]);
		expect(player.out.broadcast.peek()).not.toBe(player.broadcast);
	});
});

test("a shifted archive timeline stays aligned across seeks, archive switches, and live returns", async () => {
	const shift = 100 * GOP;
	await rewind({ shift, other: 300 * GOP }, async ({ player, mode, archive, edge, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		const archived = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(archived).slice(0, 15)).toEqual(frames(shift + 2 * GOP, shift + 2 * GOP + 15 * FRAME));
		expect(player.out.broadcast?.peek()).not.toBe(player.broadcast);

		// Wall-clock seek lands on the archive's shifted timeline.
		player.seek(wallAt(GOP));
		const walled = since((await watch(SAMPLE)).pictures, RECORDED, 0).filter(
			({ timestamp }) => timestamp < shift + 2 * GOP,
		);
		expect(times(walled).slice(0, 15)).toEqual(frames(shift + GOP, shift + GOP + 15 * FRAME));

		// Switching to another shifted archive keeps the moment being played.
		const at = defined(player.sync.now()).asMillis() - shift;
		archive.set(OTHER);
		const switched = since((await watch(SETTLE)).pictures, REMADE, 0);
		expect(Math.abs(switched[0].timestamp - 300 * GOP - at)).toBeLessThan(FRAME);

		// Returning to live joins the live edge once, and rewinding lands on the shifted archive again.
		mode.set("live");
		const from = edge();
		const { pictures } = await watch(GOP / 2);
		const live = since(pictures, LIVE, 0);
		expect(publishers(pictures)).toEqual([REMADE, LIVE]);
		expect(live[0].timestamp).toBeGreaterThan(from - GOP);
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);

		mode.set("dvr");
		archive.set(ARCHIVE);
		player.seek(Duration.millis(2 * GOP));
		const rewound = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(rewound).slice(0, 15)).toEqual(frames(shift + 2 * GOP, shift + 2 * GOP + 15 * FRAME));

		// Seeking forward from the shifted archive onto the live cache returns to the live timeline.
		const target = Math.floor(edge() / GOP) * GOP - GOP;
		player.seek(Duration.millis(shift + target));
		const forward = since((await watch(SAMPLE)).pictures, LIVE, 0);
		expect(times(forward).slice(0, 15)).toEqual(frames(target, target + 15 * FRAME));
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);
	});
});

test("a seek before the archive's pruned start plays from its oldest group", async () => {
	await rewind({ recorded: [[2 * GOP, 5 * GOP]] }, async ({ player, watch }) => {
		player.seek(Duration.millis(GOP));
		const played = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(played).slice(0, 15)).toEqual(frames(2 * GOP, 2 * GOP + 15 * FRAME));
	});
});

test("a seek into groups the archive misses plays the next one", async () => {
	const recorded: [number, number][] = [
		[0, GOP],
		[3 * GOP, 5 * GOP],
	];
	await rewind({ recorded }, async ({ player, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		const played = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(played).slice(0, 15)).toEqual(frames(3 * GOP, 3 * GOP + 15 * FRAME));

		// Playing across them stays on the archive, which follows its own gaps.
		player.seek(Duration.millis(GOP - GOP / 4));
		const across = since((await watch(2 * GOP + GOP / 2)).pictures, RECORDED, 0).filter(
			({ timestamp }) => timestamp >= 3 * GOP,
		);
		expect(publishers(across)).toEqual([RECORDED]);
		expect(across.length).toBeGreaterThan(0);
	});
});

test("a seek in the same turn as the switch to DVR never plays the live history it skips", async () => {
	await rewind({ mode: "live" }, async ({ player, mode, watch }) => {
		mode.set("dvr");
		player.seek(Duration.millis(2 * GOP));
		const { pictures } = await watch(SAMPLE);
		expect(pictures.filter(({ publisher, timestamp }) => publisher === LIVE && timestamp < 5 * GOP)).toEqual([]);
		expect(times(since(pictures, RECORDED, 0)).slice(0, 15)).toEqual(frames(2 * GOP, 2 * GOP + 15 * FRAME));
	});
});

test("the last of several seeks wins, whichever broadcast each needed", async () => {
	await rewind({ shift: 100 * GOP }, async ({ player, watch }) => {
		player.seek(Duration.millis(5 * GOP));
		player.seek(Duration.millis(GOP));
		player.seek(Duration.millis(2 * GOP));
		const played = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(played).slice(0, 15)).toEqual(frames(102 * GOP, 102 * GOP + 15 * FRAME));
	});
});

test("returning to live cancels a seek still settling", async () => {
	await rewind({}, async ({ player, mode, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		mode.set("live");
		const { pictures } = await watch(GOP / 2);
		expect(publishers(pictures)).toEqual([LIVE]);
		expect(defined(pictures.at(-1)).timestamp).toBeGreaterThan(5 * GOP);
	});
});

test("playback paused until the live cache let go of it resumes from the archive", async () => {
	await rewind({ shift: 100 * GOP, recorded: [[0, 14 * GOP]] }, async ({ player, paused, watch }) => {
		player.seek(Duration.millis(5 * GOP));
		await watch(SETTLE);
		// A short pause stays where it is.
		paused.set(true);
		await watch(SETTLE);
		paused.set(false);
		expect(publishers((await watch(SETTLE)).pictures)).toEqual([LIVE]);

		paused.set(true);
		await watch(3 * GOP);
		const held = defined(player.sync.now()).asMillis();
		paused.set(false);
		const played = since((await watch(GOP / 2)).pictures, RECORDED, 0);
		expect(played[0].timestamp).toBeGreaterThanOrEqual(100 * GOP + held - FRAME);
		expect(played[0].timestamp).toBeLessThan(100 * GOP + held + GOP / 2);
		expect(played.length).toBeGreaterThan(10);
	});
});

test("broadcasts without a clock share one timeline", async () => {
	await rewind({ unclocked: true }, async ({ player, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		let played = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(played).slice(0, 15)).toEqual(frames(2 * GOP, 2 * GOP + 15 * FRAME));

		// Nothing places a wall time, so playback goes on from where it was.
		const now = defined(player.sync.now()).asMillis();
		const errors = spyOn(console, "error").mockImplementation(() => {});
		onTestFinished(() => errors.mockRestore());
		try {
			player.seek(wallAt(GOP));
			played = since((await watch(SETTLE)).pictures, RECORDED, now);
			expect(errors).toHaveBeenCalledTimes(1);
			expect(played[0].timestamp).toBeLessThan(now + GOP / 2);
		} finally {
			errors.mockRestore();
		}
	});
});

test("the archive plays without a live broadcast", async () => {
	await rewind({ offline: true, shift: 100 * GOP }, async ({ player, watch }) => {
		player.seek(wallAt(2 * GOP));
		const played = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(played).slice(0, 15)).toEqual(frames(102 * GOP, 102 * GOP + 15 * FRAME));
	});
});

for (const patch of [{ missing: true }, { unnamed: true }]) {
	test(`without an archive a seek past the max age plays the oldest live media (${Object.keys(patch)})`, async () => {
		await rewind(patch, async ({ player, watch }) => {
			player.seek(wallAt(GOP));
			const played = since((await watch(SETTLE)).pictures, LIVE, 0);
			expect(played.at(-1)?.timestamp).toBeGreaterThan(3 * GOP);
			expect(player.out.broadcast?.peek()).toBe(player.broadcast);
		});
	});
}

test("a seek made while disabled waits to choose its broadcast", async () => {
	await rewind({ disabled: true }, async ({ player, enabled, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		await watch(SETTLE);
		enabled.set(true);
		const played = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(played).slice(0, 15)).toEqual(frames(2 * GOP, 2 * GOP + 15 * FRAME));
	});
});

test("returning to live from just behind the edge never steps back", async () => {
	await rewind({}, async ({ player, mode, edge, watch }) => {
		player.seek(Duration.millis(edge() - 2 * FRAME));
		const before = (await watch(GOP / 2)).pictures;
		mode.set("live");
		const { pictures } = await watch(GOP / 2);
		const played = [...since(before, LIVE, 5 * GOP), ...pictures].map(({ timestamp }) => timestamp);
		for (let i = 1; i < played.length; i++) expect(played[i]).toBeGreaterThanOrEqual(played[i - 1]);
	});
});

test("another broadcast leaves the archive of the last one", async () => {
	await rewind({}, async ({ player, name, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		await watch(SETTLE);
		expect(player.out.broadcast?.peek()).not.toBe(player.broadcast);
		name.set(Path.from("other.hang"));
		await watch(FRAME);
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);
	});
});

test("a seek in the same turn as a new name is for that broadcast", async () => {
	await rewind({}, async ({ player, name, watch }) => {
		name.set(Path.from("other.hang"));
		await watch(FRAME);
		name.set(NAME);
		player.seek(Duration.millis(2 * GOP));
		const played = since((await watch(SAMPLE)).pictures, RECORDED, 0);
		expect(times(played).slice(0, 15)).toEqual(frames(2 * GOP, 2 * GOP + 15 * FRAME));
	});
});

test("hiding a muted player keeps its place in a finished archive", async () => {
	await rewind({ ended: true, shift: 100 * GOP }, async ({ player, muted, visible, watch }) => {
		muted.set(true);
		player.seek(Duration.millis(GOP));
		await watch(GOP / 2);
		visible.set("never");
		await watch(GOP / 2);
		expect(player.out.broadcast?.peek()).not.toBe(player.broadcast);
		visible.set("always");
		const { pictures } = await watch(GOP / 2);
		expect(publishers(pictures)).toEqual([RECORDED]);
		expect(defined(pictures.at(-1)).timestamp).toBeLessThan(104 * GOP);
	});
});

test("a muted player seeks without waiting for audio nobody publishes", async () => {
	await rewind({ silent: true }, async ({ player, watch }) => {
		player.seek(Duration.millis(5 * GOP));
		const played = since((await watch(SAMPLE)).pictures, LIVE, 5 * GOP);
		expect(times(played).slice(0, 15)).toEqual(frames(5 * GOP, 5 * GOP + 15 * FRAME));
	});
});

test("changing the archive keeps the moment being played", async () => {
	await rewind({ other: 300 * GOP }, async ({ player, archive, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		await watch(SETTLE);
		const at = defined(player.sync.now()).asMillis();
		archive.set(OTHER);
		const played = since((await watch(SETTLE)).pictures, REMADE, 0);
		expect(Math.abs(played[0].timestamp - 300 * GOP - at)).toBeLessThan(FRAME);

		// Without one, the oldest the live broadcast kept is the closest left.
		archive.set(undefined);
		const live = since((await watch(SETTLE)).pictures, LIVE, 0);
		expect(live[0].timestamp).toBeGreaterThan(3 * GOP);
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);
	});
});

test("feedback covers the archive while it plays", async () => {
	await rewind({}, async ({ player, watch }) => {
		player.seek(Duration.millis(2 * GOP));
		await watch(SETTLE);
		expect(Object.keys(player.feedback()).sort()).toEqual([`${RECORDED}.hd`, `${RECORDED}.mic`]);
	});
});

test("seeks inside an archive without a clock outlive the live broadcast", async () => {
	await rewind({ bare: true }, async ({ player, leave, watch }) => {
		player.seek(Duration.millis(GOP));
		await watch(SETTLE);
		leave();
		await watch(FRAME);
		player.seek(Duration.millis(3 * GOP));
		const played = since((await watch(SAMPLE)).pictures, RECORDED, 2 * GOP);
		expect(times(played).slice(0, 15)).toEqual(frames(3 * GOP, 3 * GOP + 15 * FRAME));
	});
});

test("a hidden broadcast without audio still seeks within its live cache", async () => {
	await rewind({ videoOnly: true }, async ({ player, visible, watch }) => {
		visible.set("never");
		await watch(FRAME);
		player.seek(Duration.millis(5 * GOP));
		await watch(SETTLE);
		expect(player.out.broadcast?.peek()).toBe(player.broadcast);
		visible.set("always");
		expect(publishers((await watch(SETTLE)).pictures)).toEqual([LIVE]);
	});
});
