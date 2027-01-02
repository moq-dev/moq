import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import * as Moq from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { defined } from "./defined.test-util.ts";
import { Sync } from "./sync.ts";
import { waitFor } from "./wait-for.test-util.ts";
import { keep, Openings, type Playhead, select, Tracker } from "./window.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

const ms = Duration.millis;
const micros = (value: number) => ms(value).asMicros();

const turns = {
	first: { start: 0, end: 1_000 },
	second: { start: 2_000, end: 3_000 },
	low: { start: 2_000, end: 3_000 },
	third: { start: 3_000 },
};

function ids(playhead: Playhead, begun: number[] = [], renditions: Record<string, object> = turns): string[] {
	return Object.keys(select(renditions, playhead, new Set(begun.map(micros))));
}

test("the window covering the playhead plays, or the next to open", () => {
	const at = (value: number) => ids({ now: ms(value) });
	expect(at(0)).toEqual(["first"]);
	expect(at(999)).toEqual(["first"]);
	// Silence waits on the next turn, whose first frame lands a whole delay before it is due.
	expect(at(1_000)).toEqual(["second", "low"]);
	expect(at(2_999)).toEqual(["second", "low"]);
	expect(at(3_000)).toEqual(["third"]);
	expect(ids({ now: ms(5_000) }, [], { first: turns.first })).toEqual([]);
});

test("a join takes the newest opening known to carry media, else the newest", () => {
	expect(ids({})).toEqual(["third"]);
	expect(ids({}, [0, 2_000])).toEqual(["second", "low"]);
	expect(ids({}, [0, 2_000, 3_000])).toEqual(["third"]);
	// An open rendition outlasts a window beside it.
	expect(ids({}, [], { always: {}, brief: { start: 500, end: 600 } })).toEqual(["always"]);
});

test("a turn already played stays over while the clock is released", () => {
	expect(ids({ played: ms(1_000) }, [], { first: turns.first })).toEqual([]);
	expect(ids({ played: ms(1_000) }, [0, 2_000])).toEqual(["second", "low"]);
	// Released inside a turn, playback may return to it.
	expect(ids({ played: ms(500) }, [], { first: turns.first })).toEqual(["first"]);
});

test("the last rendition stays once every window closed behind it, until a seek", () => {
	const { first, second, third } = turns;
	const last = { id: "second", timeline: ["live", 1] };
	const kept = (playhead: Playhead, renditions: Record<string, object>, timeline: unknown[] = ["live", 1]) =>
		Object.keys(keep(renditions, playhead, new Set(), last, timeline));
	expect(kept({ now: ms(3_000) }, { first, second })).toEqual(["second"]);
	expect(kept({ played: ms(3_000) }, { first, second })).toEqual(["second"]);
	// The next turn takes over.
	expect(kept({ now: ms(3_000) }, { first, second, third })).toEqual(["third"]);
	// Evicted from the catalog, or left behind by a seek.
	expect(kept({ now: ms(3_000) }, { first })).toEqual([]);
	expect(kept({ now: ms(3_000) }, { first, second }, ["live", 2])).toEqual([]);
});

test("renditions without windows are never filtered", () => {
	const renditions = { a: {}, b: {} };
	expect(select(renditions, { now: ms(5) }, new Set())).toBe(renditions);
});

test("openings follow which tracks carry media, until they finish", async () => {
	const producer = new Moq.Broadcast.Producer();
	const track = (name: string) => defined(producer.createTrack(name, { timescale: Moq.Time.Timescale.MILLI }));
	const write = (target: Moq.Track.Producer, at: number) =>
		target.appendGroup({ payload: new Uint8Array([1]), timestamp: Moq.Time.Timestamp.fromMillis(at) }).finish();
	const tracks = { first: track("first"), second: track("second"), third: track("third") };
	write(tracks.first, 0);
	const consumer = producer.consume();
	const asked: unknown[] = [];
	const broadcast = {
		out: { active: new Signal(consumer) },
		relativeBroadcast: (_: Effect, rel: unknown) => {
			asked.push(rel);
			return consumer;
		},
	};
	const ranked = Object.entries(turns).map(([id, window]): [string, Catalog.AudioConfig] => [
		id,
		Catalog.AudioConfigSchema.parse({
			codec: "opus",
			container: { kind: "legacy" },
			sampleRate: 48_000,
			numberOfChannels: 1,
			...window,
		}),
	]);
	const playhead = new Signal<Playhead>({});
	const openings = new Openings();
	const effect = new Effect();
	effect.run((inner) => openings.run(inner, broadcast, ranked, inner.get(playhead)));
	const begun = (...starts: number[]) =>
		waitFor(openings.begun, (value) => [...value].sort().join() === starts.map(micros).sort().join());
	try {
		await begun(0);
		// One rendition of each opening, not every rung of its ladder.
		expect(asked).toHaveLength(3);
		write(tracks.second, 2_000);
		await begun(0, 2_000);
		tracks.first.finish();
		await begun(2_000);

		// A placed clock has nothing left to learn.
		playhead.set({ now: ms(2_100) });
		await yieldNow();
		asked.length = 0;
		write(tracks.third, 3_000);
		await yieldNow();
		expect([...openings.begun.peek()]).toEqual([micros(2_000)]);
		expect(asked).toHaveLength(0);
	} finally {
		effect.close();
		producer.close();
	}
});

test("after a reset the first opening past it is next, whichever answers first", async () => {
	const producer = new Moq.Broadcast.Producer();
	const consumer = producer.consume();
	const tracks = Object.fromEntries(
		["first", "second", "third"].map((name) => [
			name,
			defined(producer.createTrack(name, { timescale: Moq.Time.Timescale.MILLI })),
		]),
	);
	const write = (name: string, at: number) =>
		tracks[name]
			.appendGroup({ payload: new Uint8Array([1]), timestamp: Moq.Time.Timestamp.fromMillis(at) })
			.finish();
	const broadcast = { out: { active: new Signal(consumer) }, relativeBroadcast: () => consumer };
	const ranked = Object.entries(turns)
		.filter(([id]) => id in tracks)
		.map(([id, window]): [string, Catalog.AudioConfig] => [
			id,
			Catalog.AudioConfigSchema.parse({
				codec: "opus",
				container: { kind: "legacy" },
				sampleRate: 48_000,
				numberOfChannels: 1,
				...window,
			}),
		]);
	const playhead = new Signal<Playhead>({ played: ms(500), interrupted: ms(500) });
	const catalog = new Signal(ranked);
	const openings = new Openings();
	const effect = new Effect();
	const joined = new Signal<number[]>([]);
	effect.run((inner) => {
		openings.run(inner, broadcast, inner.get(catalog), inner.get(playhead));
	});
	effect.run((inner) =>
		joined.set([...openings.following(inner, Object.fromEntries(inner.get(catalog)), inner.get(playhead))]),
	);
	const next = (...starts: number[]) =>
		waitFor(joined, (value) => [...value].sort().join() === starts.map(micros).sort().join());
	try {
		write("first", 0);
		write("third", 3_000);
		await next(3_000);
		// Another catalog asks again, and the turn before it still counts.
		catalog.set([...ranked]);
		await yieldNow();
		write("second", 2_000);
		tracks.second.finish();
		await next(2_000);
		// One that left the catalog meanwhile is no longer next.
		catalog.set(ranked.filter(([id]) => id !== "second"));
		await next(3_000);
		catalog.set(ranked);
		await next(2_000);
		// Cut off in turn, and then placed: a turn that finished is no longer one to join.
		playhead.set({ played: ms(500), interrupted: ms(2_000) });
		await next(3_000);
		tracks.third.finish();
		await waitFor(openings.begun, (begun) => !begun.has(micros(3_000)));
		await next(3_000);
		playhead.set({ now: ms(3_000), played: ms(3_000) });
		await next(0);
		playhead.set({ played: ms(500) });
		await yieldNow();
		await next(0);
	} finally {
		effect.close();
		producer.close();
	}
});

function track(renditions: Signal<Record<string, object>>, props: ConstructorParameters<typeof Sync>[0] = {}) {
	const sync = new Sync({ delay: ms(100), ...props });
	const identity = new Signal<unknown>("one");
	const tracker = new Tracker();
	const effect = new Effect();
	const seen: number[] = [];
	effect.run((inner) => tracker.run(inner, sync, inner.get(identity), [inner.get(renditions)]));
	effect.cleanup(
		tracker.playhead.subscribe(({ now }) => {
			if (now) seen.push(now.asMillis());
		}),
	);
	return {
		sync,
		identity,
		tracker,
		seen,
		[Symbol.dispose]() {
			effect.close();
			sync.close();
		},
	};
}

test("the playhead moves at each boundary though no media arrives, and never back", async () => {
	const renditions = new Signal<Record<string, object>>(turns);
	using state = track(renditions);
	const { sync, tracker } = state;
	const media = sync.track({ target: new Signal(ms(100)) });
	media.received(ms(500));
	await waitFor(tracker.playhead, ({ now }) => now !== undefined);
	expect(ids(tracker.playhead.peek())).toEqual(["first"]);
	await clock.advance(ms(700));
	await waitFor(tracker.playhead, (value) => ids(value).join() === "second,low");
	await clock.advance(ms(2_100));
	await waitFor(tracker.playhead, (value) => ids(value).join() === "third");
	// Boundaries alone, not every frame, move what selection reads.
	expect(state.seen).toEqual([400, 1_000, 2_000, 3_000]);

	// The clock is released in the silence, and a turn that played stays over.
	media.reset();
	await waitFor(tracker.playhead, ({ now }) => now === undefined);
	expect(ids(tracker.playhead.peek(), [], { first: turns.first, second: turns.second })).toEqual([]);

	// Another broadcast starts its own timeline.
	state.identity.set("two");
	await waitFor(tracker.playhead, ({ played }) => played === undefined);
});

test("an end tightened behind the playhead closes the window at once", async () => {
	const renditions = new Signal<Record<string, object>>({ cut: { start: 0 } });
	using state = track(renditions);
	const media = state.sync.track({ target: new Signal(ms(100)) });
	media.received(ms(1_000));
	await waitFor(state.tracker.playhead, ({ now }) => now !== undefined);
	const next = { cut: { start: 0, end: 700 }, next: { start: 700 } };
	renditions.set(next);
	await waitFor(state.tracker.playhead, (value) => ids(value, [], next).join() === "next");
});

test("history starts in the window its seek lands in, going back included", async () => {
	const renditions = new Signal<Record<string, object>>(turns);
	using state = track(renditions, { mode: "dvr" });
	const { sync, tracker } = state;
	sync.seek(ms(3_500));
	await waitFor(tracker.playhead, (value) => ids(value).join() === "third");
	sync.seek(ms(500));
	await waitFor(tracker.playhead, (value) => ids(value).join() === "first");
});
