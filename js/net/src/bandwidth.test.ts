import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { Allocator, allocate, audience, cut, Plan, Viewers, type Want } from "./bandwidth.ts";
import type { Newest, Progress } from "./egress.ts";
import { hooks } from "./internal.ts";
import { Timestamp } from "./time.ts";
import { type Demand, Producer as TrackProducer } from "./track.ts";
import { Observed } from "./util/observed.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

/** Priorities matching hang's, which is what the allocator sees in practice. */
const AUDIO = 80;
const VIDEO = 60;

function want(id: number, priority: number, max: number): Want {
	return { id, priority, max };
}

function track(priority: number): TrackProducer {
	return new TrackProducer("t", { priority });
}

test("strict priority fills the top tier first", () => {
	const wants = [want(0, AUDIO, 128_000), want(1, VIDEO, 4_000_000)];

	// Audio takes its reservation off the top; video gets what's left. This is
	// the job `rate::Policy::headroom` used to approximate with a flat 10%.
	expect(allocate(2_000_000, wants, 0)).toBe(128_000);
	expect(allocate(2_000_000, wants, 1)).toBe(1_872_000);
});

test("a starved tier gets nothing", () => {
	const wants = [want(0, AUDIO, 2_000_000), want(1, VIDEO, 4_000_000)];

	expect(allocate(1_000_000, wants, 0)).toBe(1_000_000);
	// Strict, not weighted: the lower tier is not owed a floor.
	expect(allocate(1_000_000, wants, 1)).toBe(0);
});

test("one tier still serves audio before video", () => {
	const flat = [want(0, 0, 128_000), want(1, 0, 4_000_000)];
	const tiered = [want(0, AUDIO, 128_000), want(1, VIDEO, 4_000_000)];

	for (const wants of [flat, tiered]) {
		expect(allocate(2_000_000, wants, 0)).toBe(128_000);
		expect(allocate(2_000_000, wants, 1)).toBe(1_872_000);
	}
});

test("an even tier splits evenly", () => {
	const wants = [want(0, VIDEO, 4_000_000), want(1, VIDEO, 4_000_000)];

	expect(allocate(6_000_000, wants, 0)).toBe(3_000_000);
	expect(allocate(6_000_000, wants, 1)).toBe(3_000_000);
});

test("a small share frees what it does not want", () => {
	const wants = [want(0, VIDEO, 1_000_000), want(1, VIDEO, 8_000_000)];

	expect(allocate(6_000_000, wants, 0)).toBe(1_000_000);
	expect(allocate(6_000_000, wants, 1)).toBe(5_000_000);
});

test("surplus is left unclaimed", () => {
	expect(allocate(10_000_000, [want(0, VIDEO, 4_000_000)], 0)).toBe(4_000_000);
});

test("an unregistered share has no grant", () => {
	expect(allocate(1_000_000, [], 0)).toBeUndefined();
	expect(allocate(1_000_000, [want(0, VIDEO, 1_000)], 7)).toBeUndefined();
});

/** One share's slice, dividing every tier again for it alone: the reference a shared division is checked against. */
function sequential(estimate: number, wants: readonly Want[], id: number): number | undefined {
	let budget = estimate;
	let tier: number | undefined = Math.max(...wants.map((want) => want.priority));
	while (tier !== undefined && Number.isFinite(tier)) {
		const members = wants.filter((want) => want.priority === tier).sort((a, b) => a.max - b.max);
		let remaining = members.length;
		for (const want of members) {
			const grant = Math.min(want.max, Math.floor(budget / remaining));
			if (want.id === id) return grant;
			budget -= grant;
			remaining -= 1;
		}
		const lower = wants.filter((want) => want.priority < (tier as number)).map((want) => want.priority);
		tier = lower.length ? Math.max(...lower) : undefined;
	}
	return undefined;
}

test("one division matches each share dividing alone", () => {
	let seed = 42;
	const next = (bound: number) => {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		return seed % bound;
	};
	for (let round = 0; round < 2_000; round++) {
		const count = next(12) + 1;
		const tiers = next(4) + 1;
		const entries = Array.from({ length: count }, (_, id) => ({
			want: want(id, next(tiers) - 1, next(5) * 300 + next(3)),
			active: next(3) > 0,
		}));
		const estimate = next(count * 1_600);
		const active = entries.filter((entry) => entry.active).map((entry) => entry.want);
		const plan = new Plan(estimate, active);

		for (const { want, active: demanded } of entries) {
			// An idle reservation reads what it would get were it demanded again, in registration order.
			const expected = demanded
				? sequential(estimate, active, want.id)
				: sequential(
						estimate,
						[...active, want].sort((a, b) => a.id - b.id),
						want.id,
					);
			const actual = demanded ? plan.grant(want.id) : plan.rejoin(want);
			expect({ want, actual }).toEqual({ want, actual: expected });
		}
	}
});

test("concurrent tracks split the estimate", () => {
	const estimate = new Signal<number | undefined>(undefined);
	const allocator = new Allocator(estimate);

	const firstTrack = track(VIDEO);
	firstTrack.subscribe();
	const first = allocator.reserve(firstTrack.demand(), 4_000_000);

	estimate.set(2_000_000);
	// Alone, it gets everything it asked for that the link can carry.
	expect(first.peek()).toBe(2_000_000);

	const secondTrack = track(VIDEO);
	secondTrack.subscribe();
	const second = allocator.reserve(secondTrack.demand(), 4_000_000);

	expect(first.peek()).toBe(1_000_000);
	expect(second.peek()).toBe(1_000_000);

	allocator.close();
});

test("an idle track claims nothing", async () => {
	const estimate = new Signal<number | undefined>(2_000_000);
	const allocator = new Allocator(estimate);

	const watchedTrack = track(VIDEO);
	watchedTrack.subscribe();
	const watched = allocator.reserve(watchedTrack.demand(), 4_000_000);

	const idleTrack = track(VIDEO);
	const idle = allocator.reserve(idleTrack.demand(), 4_000_000);

	expect(watched.peek()).toBe(2_000_000);
	// What it would get if a viewer joined, so a rendition stopped for lack of
	// bandwidth can resume after its viewers left.
	expect(idle.peek()).toBe(1_000_000);
	expect(idle.rate.peek()).toBe(1_000_000);

	// The idle share keeps following the estimate.
	const next = idle.rate.changed();
	estimate.set(4_000_000);
	expect(await next).toBe(2_000_000);
	expect(watched.peek()).toBe(4_000_000);

	estimate.set(2_000_000);
	idleTrack.subscribe();
	expect(watched.peek()).toBe(1_000_000);
	expect(idle.peek()).toBe(1_000_000);

	allocator.close();
});

test("a share wakes when a sibling goes idle", async () => {
	const estimate = new Signal<number | undefined>(2_000_000);
	const allocator = new Allocator(estimate);

	const mineTrack = track(VIDEO);
	mineTrack.subscribe();
	const mine = allocator.reserve(mineTrack.demand(), 4_000_000);

	const siblingTrack = track(VIDEO);
	const siblingSub = siblingTrack.subscribe();
	const sibling = allocator.reserve(siblingTrack.demand(), 4_000_000);

	expect(mine.peek()).toBe(1_000_000);
	expect(sibling.peek()).toBe(1_000_000);

	const next = mine.rate.changed();
	siblingSub.close();
	expect(await next).toBe(2_000_000);
	expect(mine.peek()).toBe(2_000_000);

	allocator.close();
});

test("an unchanged slice still follows the estimate past the cap", async () => {
	const estimate = new Signal<number | undefined>(undefined);
	const allocator = new Allocator(estimate);

	const producer = track(VIDEO);
	producer.subscribe();
	const reserved = allocator.reserve(producer.demand(), 4_000_000);

	estimate.set(10_000_000);
	expect(reserved.peek()).toBe(4_000_000);

	const next = reserved.rate.changed();
	// Still miles above the reservation, so the slice holds at 4 Mbps.
	estimate.set(9_000_000);
	expect(reserved.peek()).toBe(4_000_000);

	// The estimate finally drops past the reservation: this has to reach it.
	estimate.set(1_000_000);
	expect(await next).toBe(1_000_000);
	expect(reserved.peek()).toBe(1_000_000);

	allocator.close();
});

test("a parked share is woken by sibling demand", async () => {
	const estimate = new Signal<number | undefined>(2_000_000);
	const allocator = new Allocator(estimate);

	const mineTrack = track(VIDEO);
	mineTrack.subscribe();
	const reserved = allocator.reserve(mineTrack.demand(), 4_000_000);

	const siblingTrack = track(VIDEO);
	const siblingSub = siblingTrack.subscribe();
	const sibling = allocator.reserve(siblingTrack.demand(), 4_000_000);

	expect(reserved.peek()).toBe(1_000_000);
	expect(sibling.peek()).toBe(1_000_000);

	const next = reserved.rate.changed();
	siblingSub.close();
	expect(await next).toBe(2_000_000);

	allocator.close();
});

test("a closed track is pruned", () => {
	const estimate = new Signal<number | undefined>(2_000_000);
	const allocator = new Allocator(estimate);

	const first = track(VIDEO);
	first.subscribe();
	const firstShare = allocator.reserve(first.demand(), 4_000_000);
	first.finish();
	first.close();

	const second = track(VIDEO);
	second.subscribe();
	const secondShare = allocator.reserve(second.demand(), 4_000_000);

	expect(firstShare.peek()).toBeUndefined();
	expect(secondShare.peek()).toBe(2_000_000);

	allocator.close();
});

test("closing a reservation releases it", async () => {
	const estimate = new Signal<number | undefined>(2_000_000);
	const allocator = new Allocator(estimate);

	const firstTrack = track(VIDEO);
	firstTrack.subscribe();
	const first = allocator.reserve(firstTrack.demand(), 4_000_000);

	const secondTrack = track(VIDEO);
	secondTrack.subscribe();
	const second = allocator.reserve(secondTrack.demand(), 4_000_000);
	expect(second.peek()).toBe(1_000_000);

	const orphan = first.rate;
	expect(orphan.peek()).toBe(1_000_000);

	const next = orphan.changed();
	first.close();
	expect(second.peek()).toBe(2_000_000);
	expect(await next).toBeUndefined();
	expect(orphan.peek()).toBeUndefined();
	expect(first.peek()).toBeUndefined();

	allocator.close();
});

test("update changes the claim in place", () => {
	const estimate = new Signal<number | undefined>(6_000_000);
	const allocator = new Allocator(estimate);

	const smallTrack = track(VIDEO);
	smallTrack.subscribe();
	const small = allocator.reserve(smallTrack.demand(), 1_000_000);

	const largeTrack = track(VIDEO);
	largeTrack.subscribe();
	const large = allocator.reserve(largeTrack.demand(), 8_000_000);

	expect(small.peek()).toBe(1_000_000);
	expect(large.peek()).toBe(5_000_000);

	small.update(4_000_000);
	expect(small.peek()).toBe(3_000_000);
	expect(large.peek()).toBe(3_000_000);

	small.update(1_000_000);
	expect(large.peek()).toBe(5_000_000);

	allocator.close();
});

test("update wakes a parked reader", async () => {
	const estimate = new Signal<number | undefined>(6_000_000);
	const allocator = new Allocator(estimate);

	const producer = track(VIDEO);
	producer.subscribe();
	const reserved = allocator.reserve(producer.demand(), 1_000_000);
	expect(reserved.peek()).toBe(1_000_000);

	const next = reserved.rate.changed();
	reserved.update(4_000_000);
	expect(await next).toBe(4_000_000);

	allocator.close();
});

test("unlimited reservations never claim", () => {
	const allocator = Allocator.unlimited();
	const producer = track(VIDEO);
	producer.subscribe();
	const reserved = allocator.reserve(producer.demand(), 4_000_000);
	expect(reserved.peek()).toBeUndefined();
	allocator.close();
});

test("a closed allocator reports no grant", () => {
	const estimate = new Signal<number | undefined>(2_000_000);
	const allocator = new Allocator(estimate);
	const producer = track(VIDEO);
	producer.subscribe();
	const reserved = allocator.reserve(producer.demand(), 4_000_000);
	expect(reserved.peek()).toBe(2_000_000);

	allocator.close();
	expect(reserved.peek()).toBeUndefined();
	expect(reserved.rate.peek()).toBeUndefined();
});

test("reserve and update reject a non-finite or negative ceiling", () => {
	const allocator = new Allocator(new Signal<number | undefined>(2_000_000));
	const producer = track(VIDEO);
	producer.subscribe();

	for (const max of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, -1]) {
		expect(() => allocator.reserve(producer.demand(), max)).toThrow(/finite non-negative/);
	}

	const reserved = allocator.reserve(producer.demand(), 1_000_000);
	for (const max of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, -1]) {
		expect(() => reserved.update(max)).toThrow(/finite non-negative/);
	}
	expect(reserved.peek()).toBe(1_000_000);

	allocator.close();
});

// Several players on one connection must not each select against the whole downlink:
// the receive estimate splits max-min fair by each viewer's ceiling, and never sums above it.
test("viewers split the receive estimate max-min fair", () => {
	const estimate = new Signal<number | undefined>(6_000_000);
	const viewers = new Viewers(estimate);

	const small = viewers.watch(1_000_000);
	const large = viewers.watch(8_000_000);
	expect(small.peek()).toBe(1_000_000);
	expect(large.peek()).toBe(5_000_000);

	// Three even claims on a link too small for any of them: an even cut each, never above it.
	estimate.set(2_000_000);
	small.update(4_000_000);
	large.update(4_000_000);
	const third = viewers.watch(4_000_000);
	const grants = [small.peek() ?? 0, large.peek() ?? 0, third.peek() ?? 0];
	for (const grant of grants) expect(Math.abs(grant - 666_666)).toBeLessThanOrEqual(1);
	expect(grants.reduce((sum, grant) => sum + grant, 0)).toBe(2_000_000);

	// No estimate is "hold your selection", not zero.
	estimate.set(undefined);
	expect(small.peek()).toBeUndefined();

	viewers.close();
});

// The PROBE stream encodes at most MAX_TARGET, so a viewer, update, or override past it is
// refused and leaves the target as it was.
test("viewer targets stay encodable", () => {
	const viewers = new Viewers();
	const max = Viewers.MAX_TARGET;

	expect(() => viewers.watch(max + 1)).toThrow(RangeError);
	const first = viewers.watch(max - 1);
	expect(() => viewers.watch(2)).toThrow(RangeError);
	const second = viewers.watch(1);
	expect(viewers.target.peek()).toBe(max);

	expect(() => second.update(2)).toThrow(RangeError);
	expect(viewers.target.peek()).toBe(max);
	first.update(1);
	second.update(max - 1);
	expect(viewers.target.peek()).toBe(max);

	viewers.setTarget(1_000_000);
	expect(() => viewers.setTarget(max + 1)).toThrow(RangeError);
	expect(viewers.target.peek()).toBe(1_000_000);

	first.close();
	second.close();
	viewers.close();
});

test("the viewers' target sums their ceilings until overridden", () => {
	const viewers = new Viewers(new Signal<number | undefined>(1_000_000));
	expect(viewers.target.peek()).toBe(0);

	const first = viewers.watch(1_000_000);
	const second = viewers.watch(2_000_000);
	expect(viewers.target.peek()).toBe(3_000_000);

	second.update(4_000_000);
	expect(viewers.target.peek()).toBe(5_000_000);

	// Zero sends no target; clearing the override follows the viewers again.
	viewers.setTarget(0);
	expect(viewers.target.peek()).toBe(0);
	viewers.setTarget(10_000_000);
	expect(viewers.target.peek()).toBe(10_000_000);
	viewers.setTarget(undefined);
	expect(viewers.target.peek()).toBe(5_000_000);

	first.close();
	expect(viewers.target.peek()).toBe(4_000_000);
	second.close();
	expect(viewers.target.peek()).toBe(0);

	viewers.close();
});

test("a closed viewers registry claims nothing", () => {
	const viewers = new Viewers(new Signal<number | undefined>(1_000_000));
	// Closing retracts an override too, and a later one is ignored.
	viewers.setTarget(1_000_000);
	viewers.close();
	expect(viewers.target.peek()).toBe(0);
	viewers.setTarget(1_000_000);
	expect(viewers.target.peek()).toBe(0);

	const viewer = viewers.watch(2_000_000);
	expect(viewers.target.peek()).toBe(0);
	expect(viewer.peek()).toBeUndefined();
	viewer.close();
});

// Observing a connection's receive estimate is what requests PROBE, so a registry with
// nobody watching must not hold that demand.
test("an idle viewers registry does not observe the estimate", async () => {
	const estimate = new Observed<number | undefined>(1_000_000);
	const viewers = new Viewers(estimate);
	expect(estimate.wanted.peek()).toBe(false);

	const viewer = viewers.watch(1_000_000);
	await settled();
	expect(estimate.wanted.peek()).toBe(true);

	viewer.close();
	await settled();
	expect(estimate.wanted.peek()).toBe(false);

	viewers.close();
});

// Let queued signal reactions run without relying on host timers.
function settled(): Promise<void> {
	return new Promise((resolve) => {
		const channel = new MessageChannel();
		channel.port1.onmessage = () => {
			channel.port1.close();
			channel.port2.close();
			resolve();
		};
		channel.port2.postMessage(null);
	});
}

/** A session allocator dividing `rate`, its audience adopted the way a connection's is. */
function connection(rate: number | undefined) {
	const estimate = new Signal<number | undefined>(rate);
	const allocator = new Allocator(estimate);
	return { estimate, allocator, audience: audience(allocator) };
}

test("a connection counts only its own readers", () => {
	const mine = connection(6_000_000);
	const theirs = connection(6_000_000);

	const watchedTrack = track(VIDEO);
	hooks.subscribeIn(watchedTrack, undefined, mine.audience);
	const watched = mine.allocator.reserve(watchedTrack.demand(), 6_000_000);

	// Read through the other connection only, so it claims nothing from this one.
	const elsewhereTrack = track(VIDEO);
	hooks.subscribeIn(elsewhereTrack, undefined, theirs.audience);
	const elsewhere = mine.allocator.reserve(elsewhereTrack.demand(), 6_000_000);

	expect(watched.peek()).toBe(6_000_000);
	expect(watched.rate.peek()).toBe(6_000_000);
	// What it would get back were it read here too.
	expect(elsewhere.peek()).toBe(3_000_000);

	// A local reader belongs to no connection.
	elsewhereTrack.subscribe();
	expect(watched.peek()).toBe(6_000_000);

	hooks.subscribeIn(elsewhereTrack, undefined, mine.audience);
	expect(watched.peek()).toBe(3_000_000);
	expect(elsewhere.peek()).toBe(3_000_000);

	mine.allocator.close();
	theirs.allocator.close();
});

test("a connection's reader leaving wakes its siblings", async () => {
	const mine = connection(4_000_000);

	const firstTrack = track(VIDEO);
	hooks.subscribeIn(firstTrack, undefined, mine.audience);
	const first = mine.allocator.reserve(firstTrack.demand(), 4_000_000);

	const secondTrack = track(VIDEO);
	const reader = hooks.subscribeIn(secondTrack, undefined, mine.audience);
	// A local reader keeps the track wanted after the connection's leaves.
	secondTrack.subscribe();
	mine.allocator.reserve(secondTrack.demand(), 4_000_000);
	expect(first.peek()).toBe(2_000_000);

	const next = first.rate.changed();
	reader.close();
	expect(await next).toBe(4_000_000);

	mine.allocator.close();
});

test("lowest follows the lowest reading connection", async () => {
	const primary = connection(2_000_000);
	const backup = connection(5_000_000);
	const lowest = Allocator.lowest([primary.allocator, backup.allocator]);

	const producer = track(VIDEO);
	const reservation = lowest.reserve(producer.demand(), 10_000_000);
	// Read nowhere, it reports the lowest slice it would get back.
	expect(reservation.peek()).toBe(2_000_000);

	const fromPrimary = hooks.subscribeIn(producer, undefined, primary.audience);
	hooks.subscribeIn(producer, undefined, backup.audience);
	expect(reservation.peek()).toBe(2_000_000);
	expect(reservation.rate.peek()).toBe(2_000_000);

	// The primary's readers left: its slice no longer caps the sender.
	let next = reservation.rate.changed();
	fromPrimary.close();
	expect(await next).toBe(5_000_000);
	expect(reservation.peek()).toBe(5_000_000);

	next = reservation.rate.changed();
	hooks.subscribeIn(producer, undefined, primary.audience);
	expect(await next).toBe(2_000_000);

	// Losing the primary hands the sender the backup's slice rather than stranding it.
	next = reservation.rate.changed();
	primary.allocator.close();
	expect(await next).toBe(5_000_000);
	expect(reservation.peek()).toBe(5_000_000);

	reservation.close();
	expect(reservation.peek()).toBeUndefined();
	expect(backup.allocator.reserve(track(VIDEO).demand(), 1).peek()).toBe(1);
	backup.allocator.close();
});

/** A track whose newest group owes `outstanding`, by default with its first frame across. */
function behind(track: Demand, newest: Partial<Newest> = {}) {
	return new Map([
		[
			track,
			{
				group: 1n,
				outstanding: 20_000,
				headAcked: true,
				afterHead: 20_000,
				waiting: false,
				progress: {},
				...newest,
			},
		],
	]);
}

test("a cut counts for a track behind on a connection that reads it, alone or through lowest", () => {
	const primary = connection(2_000_000);
	const backup = connection(5_000_000);
	const producer = track(VIDEO);
	const sibling = track(VIDEO);
	hooks.subscribeIn(sibling, undefined, primary.audience);
	const single = primary.allocator.reserve(producer.demand(), 10_000_000);
	using both = Allocator.lowest([primary.allocator, backup.allocator]).reserve(producer.demand(), 10_000_000);
	using other = primary.allocator.reserve(sibling.demand(), 10_000_000);
	const cutOn = ({ allocator }: typeof primary) =>
		cut(allocator, { limit: 10_000, tracks: behind(producer.demand()) });

	// Nobody reads it, so it queued nothing.
	cutOn(primary);
	expect([single.cuts.peek(), both.cuts.peek()]).toEqual([0, 0]);

	hooks.subscribeIn(producer, undefined, primary.audience);
	cutOn(primary);
	cutOn(backup);
	expect([single.cuts.peek(), both.cuts.peek()]).toEqual([1, 1]);

	hooks.subscribeIn(producer, undefined, backup.audience);
	cutOn(backup);
	expect([single.cuts.peek(), both.cuts.peek()]).toEqual([1, 2]);
	expect(other.cuts.peek()).toBe(0);

	primary.allocator.close();
	backup.allocator.close();
});

test("a cut counts even where a higher priority leaves the track no share", () => {
	const { allocator, audience } = connection(64_000);
	const audio = track(AUDIO);
	const video = track(VIDEO);
	hooks.subscribeIn(audio, undefined, audience);
	hooks.subscribeIn(video, undefined, audience);
	using _voice = allocator.reserve(audio.demand(), 64_000);
	using share = allocator.reserve(video.demand(), 1_000_000);
	expect(share.peek()).toBe(0);
	cut(allocator, { limit: 10_000, tracks: behind(video.demand()) });
	expect(share.cuts.peek()).toBe(1);
	allocator.close();
});

test("a cut spares a group within the limit, and a keyframe with less than the limit behind it", () => {
	const { allocator, audience } = connection(2_000_000);
	const producer = track(VIDEO);
	hooks.subscribeIn(producer, undefined, audience);
	using share = allocator.reserve(producer.demand(), 10_000_000);
	const counts = (newest: Partial<Newest>) => {
		const before = share.cuts.peek();
		cut(allocator, { limit: 10_000, tracks: behind(producer.demand(), newest) });
		return share.cuts.peek() > before;
	};
	expect(counts({ outstanding: 10_000 })).toBe(false);
	expect(counts({ outstanding: 10_001 })).toBe(true);
	// A 30 KB keyframe crossing by itself.
	expect(counts({ outstanding: 30_000, headAcked: false, afterHead: 0 })).toBe(false);
	expect(counts({ outstanding: 40_000, headAcked: false, afterHead: 10_000 })).toBe(false);
	expect(counts({ outstanding: 40_001, headAcked: false, afterHead: 10_001 })).toBe(true);
	allocator.close();
});

test("a cut spares the live group for a connection still reading older ones", () => {
	const { allocator, audience } = connection(2_000_000);
	const producer = track(VIDEO);
	hooks.subscribeIn(producer, undefined, audience);
	using share = allocator.reserve(producer.demand(), 10_000_000);
	const cuts = (newest: Partial<Newest>) => {
		cut(allocator, { limit: 10_000, tracks: behind(producer.demand(), newest) });
		return share.cuts.peek();
	};
	producer.appendGroup({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(0n) }).finish();
	producer.appendGroup({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(1n) });
	const live = producer.largest()?.group ?? 0n;
	// The live group queues behind a backfill sent ahead of it.
	expect(cuts({ group: live, waiting: true })).toBe(0);
	// Only the past is read, so giving up the live group would free nothing.
	expect(cuts({ group: live - 1n })).toBe(0);
	expect(cuts({ group: live })).toBe(1);
	allocator.close();
});

test("once a group is given up, the next is spared until the peer has a later keyframe", () => {
	const { allocator, audience } = connection(2_000_000);
	const producer = track(VIDEO);
	hooks.subscribeIn(producer, undefined, audience);
	using share = allocator.reserve(producer.demand(), 10_000_000);
	const cuts = (newest: Partial<Newest>) => {
		cut(allocator, { limit: 10_000, tracks: behind(producer.demand(), newest) });
		return share.cuts.peek();
	};
	const progress: Progress = { acked: 5n };
	expect(cuts({ group: 5n, progress })).toBe(1);
	// Its own keyframe landing late says nothing of the replacement, however much waits behind that.
	expect(cuts({ group: 6n, headAcked: false, afterHead: 50_000, progress })).toBe(1);
	// Nor does a third group take the replacement's place in line.
	expect(cuts({ group: 7n, headAcked: false, afterHead: 50_000, progress })).toBe(1);
	progress.acked = 6n;
	expect(cuts({ group: 7n, headAcked: false, afterHead: 50_000, progress })).toBe(2);
	expect(cuts({ group: 8n, progress })).toBe(2);
	// Another session starts over.
	expect(cuts({ group: 8n, progress: {} })).toBe(3);
	allocator.close();
});

test("lowest follows the serving connection as a viewer moves between renditions", async () => {
	const primary = connection(4_000_000);
	const backup = connection(1_000_000);
	const lowest = Allocator.lowest([primary.allocator, backup.allocator]);

	const half = track(VIDEO);
	const halfSub = hooks.subscribeIn(half, undefined, primary.audience);
	using halfReservation = lowest.reserve(half.demand(), 4_000_000);
	const canvas = track(VIDEO);
	using reservation = lowest.reserve(canvas.demand(), 4_000_000);

	// The unread canvas would split the primary with half. The idle backup has no say.
	expect(halfReservation.peek()).toBe(4_000_000);
	expect(reservation.peek()).toBe(2_000_000);
	expect(reservation.rate.peek()).toBe(2_000_000);
	const canvasSub = hooks.subscribeIn(canvas, undefined, primary.audience);
	let next = reservation.rate.changed();
	halfSub.close();
	expect(await next).toBe(4_000_000);

	next = reservation.rate.changed();
	canvasSub.close();
	expect(await next).toBe(1_000_000);
	primary.allocator.close();
	backup.allocator.close();
});

test("another track's first and last reader wake lowest even without an estimate", async () => {
	const primary = connection(undefined);
	const backup = connection(1_000_000);
	const lowest = Allocator.lowest([primary.allocator, backup.allocator]);
	const half = track(VIDEO);
	using halfReservation = lowest.reserve(half.demand(), 4_000_000);
	using canvas = lowest.reserve(track(VIDEO).demand(), 4_000_000);
	expect(canvas.rate.peek()).toBe(1_000_000);

	// The primary's slice stays undefined. Only the connection's demand changes.
	let next = canvas.rate.changed();
	const reader = hooks.subscribeIn(half, undefined, primary.audience);
	expect(halfReservation.peek()).toBeUndefined();
	expect(canvas.peek()).toBeUndefined();
	expect(await next).toBeUndefined();
	next = canvas.rate.changed();
	reader.close();
	expect(await next).toBe(1_000_000);
	primary.allocator.close();
	backup.allocator.close();
});

test("lowest holds while its only reader has no estimate", () => {
	const primary = connection(undefined);
	const backup = connection(5_000_000);
	const lowest = Allocator.lowest([primary.allocator, backup.allocator]);

	const producer = track(VIDEO);
	const reservation = lowest.reserve(producer.demand(), 10_000_000);
	expect(reservation.peek()).toBe(5_000_000);

	// Not the idle backup's would-be slice: the connection carrying the track has no estimate.
	hooks.subscribeIn(producer, undefined, primary.audience);
	expect(reservation.peek()).toBeUndefined();

	reservation.close();
	primary.allocator.close();
	backup.allocator.close();
});

test("lowest claims on every connection and releases them all", () => {
	const left = connection(4_000_000);
	const right = connection(4_000_000);
	// A connection passed twice claims once.
	const lowest = Allocator.lowest([Allocator.lowest([left.allocator]), right.allocator, left.allocator]);

	const sibling = track(VIDEO);
	hooks.subscribeIn(sibling, undefined, left.audience);
	const alone = left.allocator.reserve(sibling.demand(), 4_000_000);

	const producer = track(VIDEO);
	hooks.subscribeIn(producer, undefined, left.audience);
	const reservation = lowest.reserve(producer.demand(), 4_000_000);
	expect(alone.peek()).toBe(2_000_000);
	expect(reservation.peek()).toBe(2_000_000);

	reservation.update(1_000_000);
	expect(alone.peek()).toBe(3_000_000);
	expect(reservation.peek()).toBe(1_000_000);

	reservation.close();
	expect(alone.peek()).toBe(4_000_000);

	expect(() => Allocator.lowest([{ reserve: () => reservation }])).toThrow(TypeError);
	left.allocator.close();
	right.allocator.close();
});
