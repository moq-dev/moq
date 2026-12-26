import { afterEach, expect, test } from "bun:test";
import { Duration, Instant, yieldNow } from "@moq/clock";
import { Producer as BroadcastProducer } from "./broadcast.ts";
import { useManualClock } from "./clock.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { StreamCode, StreamError } from "./error.ts";
import type { Producer as GroupProducer } from "./group.ts";
import { WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import { hooks, NO_MAX_DELAY, staleHole } from "./internal.ts";
import { Producer } from "./origin.ts";
import * as Path from "./path.ts";
import { budget, DEFAULT_BUDGET, live, Standby, type Verdict } from "./standby.ts";
import { Timestamp } from "./time.ts";
import type * as track from "./track.ts";
import { wireOf } from "./wire.ts";

const BUDGET = Duration.secs(2);
const IDENTITY = Identity.parse("01900000-0000-7000-8000-000000000001");
const path = Path.from("live");
const enc = new TextEncoder();
const dec = new TextDecoder();

const cleanups: (() => void)[] = [];
afterEach(() => {
	for (const cleanup of cleanups.splice(0).reverse()) cleanup();
});

const manual = useManualClock();

/** Run `standby` against `copy`, reporting quiet no sooner than `settle`, reading its verdict so far. */
function judge(
	standby: Standby,
	copy: () => track.Producer | undefined,
	settle?: Instant,
): () => Verdict | undefined | "pending" {
	let verdict: Verdict | undefined | "pending" = "pending";
	void standby
		.verdict(
			copy,
			() => BUDGET,
			() => settle,
		)
		.then((v) => {
			verdict = v;
		});
	return () => verdict;
}

/** One route's copy of the track and the groups it is writing. */
class Copy {
	readonly broadcast = new BroadcastProducer();
	readonly track: track.Producer;
	#groups = new Map<bigint, GroupProducer>();

	constructor() {
		this.track = defined(this.broadcast.createTrack("video", { maxAge: null }));
		cleanups.push(() => this.broadcast.close());
	}

	/** Open the group starting at `start`, if it is not yet, leaving it only a header. */
	open(start: bigint): GroupProducer {
		let group = this.#groups.get(start);
		if (!group) {
			group = hooks.createEmpty(this.track, start);
			this.#groups.set(start, group);
		}
		return group;
	}

	/** Write the next frame of the group starting at `start`. */
	write(start: bigint): void {
		this.open(start).writeFrame({ payload: enc.encode(`${start}`), timestamp: Timestamp.unscaled(start) });
	}

	finish(start: bigint): void {
		this.#groups.get(start)?.finish();
		this.#groups.delete(start);
	}
}

/** A standby on `alternate`'s copy, judging `copy`'s, with time under the test's hand. */
function fixture(patience: number) {
	const clock = manual();
	const alternate = new Copy();
	const copy = new Copy();
	const feed = alternate.broadcast.consume().meta("video").subscribe(live(BUDGET));
	const standby = new Standby(feed, BUDGET, patience);
	cleanups.push(() => standby.close());
	const verdict = judge(standby, () => copy.track);
	return {
		clock,
		alternate,
		copy,
		/** Move time to `millis` and report the verdict so far. */
		at: async (millis: number) => {
			await clock.advance(Duration.millis(millis).saturatingSub(clock.now().since(Instant.ZERO)));
			await yieldNow();
			return verdict();
		},
	};
}

test("an owed frame lags after the budget, however quiet the track goes", async () => {
	const { alternate, at } = fixture(4);
	alternate.write(0n);
	expect(await at(0)).toBe("pending");
	expect(await at(1_999)).toBe("pending");
	expect(await at(2_000)).toBe("lagged");
});

test("a copy keeping up never lags", async () => {
	const { alternate, copy, at } = fixture(4);
	for (let tick = 0n; tick < 60n; tick++) {
		const start = (tick / 10n) * 1_000n;
		if (tick % 2n === 0n) {
			alternate.write(start);
			expect(await at(Number(tick) * 100)).toBe("pending");
			copy.write(start);
		} else {
			copy.write(start);
			alternate.write(start);
		}
		expect(await at(Number(tick) * 100 + 50)).toBe("pending");
	}
});

test("an older group's frame ends the stall while the newest group is only a header", async () => {
	const { alternate, copy, at } = fixture(4);
	alternate.write(1n);
	copy.open(1n);
	copy.open(2n);
	expect(await at(1_950)).toBe("pending");
	copy.write(1n);
	alternate.write(2n);
	expect(await at(3_949)).toBe("pending");
	expect(await at(3_950)).toBe("lagged");
});

test("a frame given up after it was delivered ends the stall", async () => {
	const { alternate, copy, at } = fixture(4);
	alternate.write(1n);
	expect(await at(1_950)).toBe("pending");
	copy.write(1n);
	copy.open(2n);
	hooks.dropTrackGroups(copy.track, 1n, 2n, staleHole(0));
	alternate.write(2n);
	expect(await at(3_949)).toBe("pending");
	expect(await at(3_950)).toBe("lagged");
});

test("a frame delivered before its report ends the carried stall", async () => {
	const { alternate, copy, at } = fixture(4);
	alternate.write(0n);
	expect(await at(1_000)).toBe("pending");
	hooks.dropTrackGroups(copy.track, 0n, 1n, staleHole(0));
	copy.write(1n);
	copy.open(2n);
	expect(await at(1_500)).toBe("pending");
	alternate.write(1n);
	alternate.write(2n);
	expect(await at(3_499)).toBe("pending");
	expect(await at(3_500)).toBe("lagged");
});

test("a delivery past an owed group ends the stall carried from a dropped one", async () => {
	const { alternate, copy, at } = fixture(4);
	alternate.write(0n);
	expect(await at(500)).toBe("pending");
	hooks.dropTrackGroups(copy.track, 0n, 1n, staleHole(0));
	alternate.write(1n);
	alternate.write(2n);
	copy.open(1n);
	copy.open(2n);
	copy.open(3n);
	expect(await at(1_000)).toBe("pending");
	copy.write(2n);
	expect(await at(2_499)).toBe("pending");
	expect(await at(2_500)).toBe("lagged");
});

test("a brief gap between a stale drop and the next report keeps the stall", async () => {
	const { alternate, copy, at } = fixture(4);
	alternate.write(0n);
	expect(await at(1_000)).toBe("pending");
	hooks.dropTrackGroups(copy.track, 0n, 1n, staleHole(0));
	expect(await at(1_040)).toBe("pending");
	alternate.write(1n);
	expect(await at(1_999)).toBe("pending");
	expect(await at(2_000)).toBe("lagged");
});

test.each(["given up", "ended empty"])("a debt-free budget runs from when the owed group was %s", async (how) => {
	const { alternate, copy, at } = fixture(4);
	alternate.write(0n);
	if (how === "ended empty") {
		copy.open(0n);
		copy.open(1n);
	}
	expect(await at(500)).toBe("pending");
	if (how === "ended empty") copy.finish(0n);
	else hooks.dropTrackGroups(copy.track, 0n, 1n, staleHole(0));
	expect(await at(3_000)).toBe("pending");
	alternate.write(1n);
	expect(await at(4_999)).toBe("pending");
	expect(await at(5_000)).toBe("lagged");
});

test("single-frame groups reported after their header never lag", async () => {
	const { alternate, copy, at } = fixture(4);
	for (let group = 0n; group < 250n; group++) {
		const start = Number(group) * 20;
		copy.open(group);
		expect(await at(start + 1)).toBe("pending");
		alternate.write(group);
		alternate.finish(group);
		expect(await at(start + 3)).toBe("pending");
		copy.write(group);
		copy.finish(group);
		expect(await at(start + 20)).toBe("pending");
	}
});

test("a group the copy finished owes nothing", async () => {
	const { alternate, copy, at } = fixture(4);
	alternate.write(0n);
	copy.write(0n);
	alternate.write(0n);
	expect(await at(0)).toBe("pending");
	copy.finish(0n);
	// Quiet, not lagged: neither route moves after the first second.
	expect(await at(5_000)).toBe("pending");
});

test("silence on both routes reports quiet after its doubled patience", async () => {
	const { at } = fixture(1);
	expect(await at(3_999)).toBe("pending");
	expect(await at(4_000)).toBe("quiet");
});

test("a standby without a feed reports quiet however the copy progresses", async () => {
	const clock = manual();
	const copy = new Copy();
	const verdict = judge(new Standby(undefined, BUDGET, 0), () => copy.track);
	for (let tick = 0n; tick < 19n; tick++) {
		copy.write((tick / 10n) * 1_000n);
		await clock.advance(Duration.millis(100));
		expect(verdict()).toBe("pending");
	}
	await clock.advance(Duration.millis(100));
	expect(verdict()).toBe("quiet");
});

test("a standby a sweep waits on reports quiet no sooner than its setup allows", async () => {
	const clock = manual();
	const copy = new Copy();
	const verdict = judge(
		new Standby(undefined, BUDGET, 0),
		() => copy.track,
		Instant.ZERO.saturatingAdd(Duration.secs(3)),
	);
	await clock.advance(Duration.millis(2_999));
	expect(verdict()).toBe("pending");
	await clock.advance(Duration.millis(1));
	expect(verdict()).toBe("quiet");
});

test("before the track has a copy, every report is owed", async () => {
	const clock = manual();
	const alternate = new Copy();
	const feed = alternate.broadcast.consume().meta("video").subscribe(live(BUDGET));
	const standby = new Standby(feed, BUDGET, 4);
	cleanups.push(() => standby.close());
	const verdict = judge(standby, () => undefined);
	alternate.write(0n);
	await clock.advance(Duration.millis(1_999));
	expect(verdict()).toBe("pending");
	await clock.advance(Duration.millis(1));
	expect(verdict()).toBe("lagged");
});

test("closing a standby resolves its verdict undefined", async () => {
	manual();
	const standby = new Standby(undefined, BUDGET, 0);
	const verdict = standby.verdict(
		() => undefined,
		() => BUDGET,
	);
	standby.close();
	expect(await verdict).toBeUndefined();
});

test("the budget is the widest max age, or the default", () => {
	expect(budget(NO_MAX_DELAY)).toEqual(DEFAULT_BUDGET);
	expect(budget(0)).toEqual(DEFAULT_BUDGET);
	expect(budget(5_000).eq(Duration.secs(5))).toBe(true);
});

/** A stand-in session announcing `path` under the shared identity at `cost`, serving `source`. */
function serve(origin: Producer, source: BroadcastProducer, cost: bigint): () => void {
	const handle = wireOf(origin).receive(path, WireRoute.normalize({ identity: IDENTITY, cost }));
	void (async () => {
		for await (const request of handle.requested()) request.serve(source.consume());
	})();
	return () => handle.close();
}

/** Two routes of one identity, the cheaper serving, each with its copy of the track. */
async function routes(
	standby: boolean,
	prefs: track.Subscription = { ranges: [{ start: { live: { min: null, max: null } } }] },
) {
	const clock = manual();
	const origin = new Producer({ standby });
	cleanups.push(() => origin.close());
	const cheap = new Copy();
	const pricey = new Copy();
	const closers = { cheap: serve(origin, cheap.broadcast, 1n), pricey: serve(origin, pricey.broadcast, 5n) };
	cleanups.push(closers.cheap, closers.pricey);
	const request = origin.consume().request(path);
	cleanups.push(() => request.close());
	await clock.advance(Duration.ZERO);
	const active = defined(request.active.peek());
	const sub = active.track("video").subscribe(prefs);
	cleanups.push(() => sub.close());
	await clock.advance(Duration.ZERO);
	/** Every frame readable now, as `group.frame` payloads. */
	const read = async (): Promise<string[]> => {
		await clock.advance(Duration.ZERO);
		const frames: string[] = [];
		for (let group = sub.tryRecvGroup(); group; group = sub.tryRecvGroup()) {
			for (let frame = group.tryReadFrame(); frame; frame = group.tryReadFrame()) {
				frames.push(`${group.start}:${dec.decode(frame.payload)}`);
			}
		}
		return frames;
	};
	return { clock, origin, cheap, pricey, sub, read, routes: closers };
}

test("a stalled route yields the track to its standby once a reported frame is owed past the budget", async () => {
	const { clock, cheap, pricey, read } = await routes(true);
	// Both routes deliver the first group.
	cheap.write(0n);
	pricey.write(0n);
	cheap.finish(0n);
	pricey.finish(0n);
	await clock.advance(Duration.millis(100));
	expect(await read()).toEqual(["0:0"]);

	// The serving route stalls while the standby's keeps reporting.
	pricey.write(1n);
	await clock.advance(Duration.millis(1_900));
	expect(await read()).toEqual([]);
	await clock.advance(Duration.millis(200));
	// The track moved to the standby's route, which delivers the group the stalled one owes.
	expect(await read()).toEqual(["1:1"]);
	pricey.write(2n);
	expect(await read()).toEqual(["2:2"]);
});

test("a default reader moves after two seconds even as stalled groups go stale", async () => {
	const { clock, cheap, pricey, read } = await routes(true, {});
	cheap.write(0n);
	pricey.write(0n);
	cheap.finish(0n);
	pricey.finish(0n);
	expect(await read()).toEqual(["0:0"]);

	pricey.write(1n);
	await clock.advance(Duration.secs(1));
	hooks.dropTrackGroups(cheap.track, 1n, 2n, staleHole(0));
	// The last metadata report arrives after the faster route dropped the group.
	pricey.write(1n);
	await clock.advance(Duration.millis(40));
	pricey.finish(1n);
	pricey.write(2n);
	await clock.advance(Duration.millis(959));
	expect(await read()).toEqual([]);
	await clock.advance(Duration.millis(1));
	// The standby's route holds group 1 whole, both frames.
	expect(await read()).toEqual(["2:2", "1:1", "1:1"]);
	pricey.write(3n);
	expect(await read()).toEqual(["3:3"]);
});

test("a route that keeps up keeps the track", async () => {
	const { clock, cheap, pricey, read } = await routes(true);
	const seen: string[] = [];
	for (let key = 0n; key < 10n; key++) {
		pricey.write(key);
		cheap.write(key);
		await clock.advance(Duration.millis(500));
		seen.push(...(await read()));
	}
	expect(seen).toEqual(Array.from({ length: 10 }, (_, key) => `${key}:${key}`));
	// The standby's route never served it: a frame only it has never reaches the reader.
	pricey.write(10n);
	await clock.advance(Duration.millis(500));
	expect(await read()).toEqual([]);
	expect(cheap.track.demand().wanted.peek()).toBe(true);
});

test("without the opt-in a stalled route keeps the track", async () => {
	const { clock, cheap, pricey, read } = await routes(false);
	cheap.write(0n);
	pricey.write(0n);
	await clock.advance(Duration.millis(100));
	expect(await read()).toEqual(["0:0"]);
	pricey.write(1n);
	await clock.advance(Duration.secs(10));
	expect(await read()).toEqual([]);
	// Nobody asked the standby's route for the track.
	expect(pricey.track.demand().wanted.peek()).toBe(false);
});

test("a moved track stays while its new route delivers, and returns once that route ends", async () => {
	const { clock, cheap, pricey, read, routes: closers } = await routes(true);
	cheap.write(0n);
	pricey.write(0n);
	await clock.advance(Duration.millis(100));
	expect(await read()).toEqual(["0:0"]);
	pricey.write(1n);
	await clock.advance(Duration.millis(2_100));
	expect(await read()).toEqual(["1:1"]);

	// The route it left recovers and keeps up, but never takes the track back while the new one
	// delivers.
	cheap.write(1n);
	for (let key = 2n; key < 6n; key++) {
		cheap.write(key);
		await clock.advance(Duration.millis(400));
		pricey.write(key);
		await clock.advance(Duration.millis(100));
		expect(await read()).toEqual([`${key}:${key}`]);
	}
	cheap.write(6n);
	await clock.advance(Duration.millis(100));
	expect(await read()).toEqual([]);

	// The route it moved to ends: the track returns to the serving route.
	closers.pricey();
	await clock.advance(Duration.millis(100));
	expect(await read()).toEqual(["6:6"]);
});

/**
 * {@link routes} with the track moved off its stalled route onto the standby's, then a cheaper
 * third route taking over, which answers the first request for the track with `err`.
 */
async function beaten(err: Error) {
	const moved = await routes(true);
	const { clock, origin, cheap, pricey, read } = moved;
	cheap.write(0n);
	pricey.write(0n);
	await clock.advance(Duration.millis(100));
	expect(await read()).toEqual(["0:0"]);
	pricey.write(1n);
	await clock.advance(Duration.millis(2_100));
	expect(await read()).toEqual(["1:1"]);

	const better = new BroadcastProducer();
	cleanups.push(() => better.close());
	const asked = wireOf(better).requested();
	cleanups.push(serve(origin, better, 0n));
	await clock.advance(Duration.ZERO);
	defined(await asked).reject(err);
	await clock.advance(Duration.millis(100));
	// The copy it moved to keeps feeding it.
	pricey.write(2n);
	expect(await read()).toEqual(["2:2"]);
	return { ...moved, better };
}

// Mirrors the Rust front's `a_refused_takeover_reports_once_its_alternate_refuses`.
test("a refused takeover reports the refusal once the standby's route it left fails", async () => {
	const refusal = new StreamError(StreamCode.NotSupported);
	const { clock, pricey, sub } = await beaten(refusal);
	expect(sub.closed.peek()).toBeUndefined();
	hooks.abortTrack(pricey.track, new StreamError(StreamCode.Internal));
	const ended = sub.recvGroup().then(
		() => undefined,
		(err: unknown) => err,
	);
	await clock.advance(Duration.secs(20));
	expect(sub.closed.peek()).toBe(refusal);
	expect(await ended).toBe(refusal);
});

// Mirrors the Rust front's `a_takeover_serving_on_retry_keeps_a_standby`.
test("a takeover that lost the track once, then serves it, still yields to a standby", async () => {
	const { clock, origin, better, pricey, read } = await beaten(new StreamError(StreamCode.Unroutable));
	const track = defined(better.createTrack("video", { maxAge: null }));
	// The table moves with the same route winning: it is asked again, and serves.
	cleanups.push(serve(origin, new BroadcastProducer(), 50n));
	await clock.advance(Duration.millis(100));
	hooks.createEmpty(track, 3n).writeFrame({ payload: enc.encode("better"), timestamp: Timestamp.unscaled(3n) });
	expect(await read()).toEqual(["3:better"]);

	// It stalls while the standby's route delivers, which takes the track again once the standby
	// gives up on the first stalled route.
	pricey.write(3n);
	pricey.write(4n);
	await clock.advance(Duration.secs(20));
	expect(await read()).toEqual(["4:4"]);
});

test("a stalled route still yields to its standby once the publisher's epoch moves", async () => {
	const { clock, origin, cheap, pricey, read, routes: closers } = await routes(true);
	cheap.write(0n);
	pricey.write(0n);
	await clock.advance(Duration.millis(100));
	expect(await read()).toEqual(["0:0"]);

	// The publisher restarts under the same identity: both routes announce its next epoch, and the
	// front keeps serving its readers.
	const announce = (source: BroadcastProducer, cost: bigint) => {
		const handle = wireOf(origin).receive(path, WireRoute.normalize({ identity: IDENTITY, epoch: 1n, cost }));
		void (async () => {
			for await (const request of handle.requested()) request.serve(source.consume());
		})();
		cleanups.push(() => handle.close());
	};
	announce(cheap.broadcast, 1n);
	announce(pricey.broadcast, 5n);
	closers.cheap();
	closers.pricey();
	await clock.advance(Duration.millis(100));
	cheap.write(1n);
	pricey.write(1n);
	await clock.advance(Duration.millis(100));
	expect(await read()).toEqual(["1:1"]);

	// The serving route stalls: the new epoch's other route takes the track.
	pricey.write(2n);
	await clock.advance(Duration.millis(2_100));
	expect(await read()).toEqual(["2:2"]);
});

// A standby asks a claim filed at nested exact paths through one filing; the claim's other filing
// shares its server, so a route coming and going there leaves the standby's request standing.
test.each(["", "room"])(
	"a standby's request through an exact claim on %p outlives a route coming and going at its other filing",
	async (at) => {
		const clock = manual();
		const origin = new Producer({ standby: true });
		cleanups.push(() => origin.close());
		const nested = Path.from("room/a/b");
		const primary = new Copy();
		const handle = wireOf(origin).receive(nested, WireRoute.normalize({ identity: IDENTITY, cost: 1n }));
		cleanups.push(() => handle.close());
		void (async () => {
			for await (const request of handle.requested()) request.serve(primary.broadcast.consume());
		})();
		const claim = origin
			.scopeExact(Path.empty(), [Path.from("room"), nested])
			.claim(Path.from(at), { identity: { id: IDENTITY, epoch: 0n }, cost: 5n });
		cleanups.push(() => claim.close());
		const asked: { unwanted: boolean }[] = [];
		void (async () => {
			// Held unanswered, so the request stays pending on the claim.
			for await (const request of claim.requested()) {
				const seen = { unwanted: false };
				asked.push(seen);
				void request.unwanted().then(() => {
					seen.unwanted = true;
				});
			}
		})();
		const request = origin.consume().request(nested);
		cleanups.push(() => request.close());
		await clock.advance(Duration.ZERO);
		const sub = defined(request.active.peek())
			.track("video")
			.subscribe({ ranges: [{ start: { live: { min: null, max: null } } }] });
		cleanups.push(() => sub.close());
		await clock.advance(Duration.millis(10));
		expect({ at, asked: asked.length }).toEqual({ at, asked: 1 });

		// Another identity's route at the claim's filing at `room` comes and goes.
		const other = wireOf(origin).receive(
			Path.from("room"),
			WireRoute.normalize({ identity: Identity.random(), cost: 9n }),
		);
		await clock.advance(Duration.millis(10));
		other.close();
		await clock.advance(Duration.millis(10));
		expect({ at, asked: asked.length, unwanted: asked[0]?.unwanted }).toEqual({ at, asked: 1, unwanted: false });
	},
);
