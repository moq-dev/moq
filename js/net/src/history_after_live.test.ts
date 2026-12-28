// An independent history read after a finished live-edge read gets every retained group, whatever wire
// each hop speaks: the feed that served the live edge has ended, so only a fill brings what it left out.
// Mirrors rs/moq-net/tests/integration/history_after_live.rs.

import { expect, spyOn, test } from "bun:test";
import { Duration, sleep, timeout, yieldNow } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import type { Consumer as BroadcastConsumer } from "./broadcast.ts";
import { useManualClock } from "./clock.test-util.ts";
import { accept, connect } from "./connection/index.ts";
import type { Session } from "./connection/session.ts";
import { defined } from "./defined.test-util.ts";
import { NotFound } from "./error.ts";
import * as Ietf from "./ietf/index.ts";
import { Publisher } from "./ietf/publisher.ts";
import { RangeFetch } from "./ietf/range.ts";
import { Subscriber } from "./ietf/subscriber.ts";
import { hooks } from "./internal.ts";
import * as Lite from "./lite/index.ts";
import { createMockTransportPair, type MockTransport } from "./mock.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { Reader } from "./stream.ts";
import { Timescale, Timestamp } from "./time.ts";
import type { Ordered, Subscription } from "./track.ts";
import { wireOf } from "./wire.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");
const path = Path.from("vod");
const payload = new TextEncoder().encode("x");
const STALL = Duration.millis(10_000);

const L6 = Lite.ALPN_06;
const L7 = Lite.ALPN_07;
const D18 = Ietf.ALPN.DRAFT_18;
const D22 = Ietf.ALPN.DRAFT_22;
type Alpn = typeof L6 | typeof L7 | typeof D18 | typeof D22;

/** The default subscription: from the latest group. */
const LATEST: Subscription = {};
const ALL: Subscription = { ranges: [{ order: "ascending" }] };

/** Groups of 5 frames, one group every 200 ms, keyed by the microsecond each starts at. */
const FIRST = 60_000_000;
const STEP = 200_000;
const FRAMES = 5;

interface Options {
	/** Each hop's wire, publisher first. */
	hops: Alpn[];
	groups: number;
	/** Bare keys with no media time. */
	passthrough?: boolean;
	maxAge?: Duration | null;
	/** Leave the track empty and unfinished until `publish` is called. */
	empty?: boolean;
}

/** A finished track read over `hops`, its catalog still open. */
async function chain({ hops, groups, passthrough = false, maxAge = null, empty = false }: Options) {
	const source = new OriginProducer();
	const route = source.route(path);
	const catalog = defined(route.broadcast.createTrack("catalog", { timescale: Timescale.MILLI }));
	const track = defined(
		route.broadcast.createTrack("video", { ...(passthrough ? {} : { timescale: Timescale.MICRO }), maxAge }),
	);
	const at = (micros: number) =>
		passthrough ? Timestamp.unscaled(BigInt(micros)) : new Timestamp(micros, Timescale.MICRO);
	const publish = (finish = true, start = 0, end = groups) => {
		for (let i = start; i < end; i++) {
			const key = FIRST + i * STEP;
			const group = track.appendGroup({ payload, timestamp: at(key) });
			for (let frame = 1; frame < FRAMES; frame++)
				group.writeFrame({ payload, timestamp: at(passthrough ? key : key + (frame * STEP) / FRAMES) });
			group.finish();
		}
		if (finish) track.finish();
	};
	if (!empty) publish();
	const closers = [() => source.close(), () => route.broadcast.close(), () => track.close(), () => catalog.close()];
	const remotes: BroadcastConsumer[] = [];
	const viewers: Session[] = [];
	const publishers: Session[] = [];
	const transports: MockTransport[] = [];
	let origin = source;
	for (const alpn of hops) {
		const pair = createMockTransportPair(alpn);
		const [viewer, publisher] = await Promise.all([
			connect({ url, transport: pair.client }),
			accept({ transport: pair.server, url, publish: origin.consume() }),
		]);
		const remote = wireOf(viewer).consume(path);
		remotes.push(remote);
		transports.push(pair.server);
		viewers.push(viewer);
		publishers.push(publisher);
		const next = new OriginProducer();
		const claim = next.claim(path);
		void (async () => {
			for await (const request of claim.requested()) request.serve(remote.clone());
		})();
		closers.push(
			() => publisher.abort(),
			() => viewer.abort(),
			() => remote.close(),
			() => next.close(),
			() => claim.close(),
		);
		origin = next;
	}
	return {
		track,
		publish,
		/** The broadcast as the session of each hop reads it, publisher first. */
		remotes,
		/** The broadcast as the last hop's origin routes it. */
		routed: () => origin.consume().request(path).broadcast(),
		/** The transport each hop publishes over. */
		transports,
		/** Each hop's sessions. */
		viewers,
		publishers,
		close() {
			for (const close of closers.reverse()) close();
		},
	};
}

/** What an ordered `subscription` reads to its end: how many frames, of which consecutive groups. */
function read(clock: Manual, remote: BroadcastConsumer, subscription: Subscription) {
	return drain(clock, remote.track("video").subscribe(subscription).ordered());
}

/** The live edge, read as a client probing the track does: its first group and end known, then dropped. */
async function probe(clock: Manual, remote: BroadcastConsumer) {
	const subscriber = remote.track("video").subscribe(LATEST);
	await clock.drive(timeout(STALL, subscriber.info()));
	const reader = subscriber.ordered();
	await clock.drive(timeout(STALL, reader.finished()));
	return drain(clock, reader);
}

/** Read `reader` to its end, then `close` it. */
async function drain(clock: Manual, reader: Ordered, close = true) {
	const got = { first: undefined as number | undefined, groups: 0, frames: 0 };
	try {
		for (;;) {
			const group = await clock.drive(timeout(STALL, reader.nextGroup()));
			if (!group) return got;
			const index = (Number(group.start) - FIRST) / STEP;
			got.first ??= index;
			expect(index).toBe(got.first + got.groups);
			got.groups++;
			while (await clock.drive(timeout(STALL, group.readFrame()))) got.frames++;
			group.close();
		}
	} finally {
		if (close) reader.close();
	}
}

/** Every frame of the groups from the `first` through the last of `groups`. */
const whole = (groups: number, first = 0) => ({ first, groups: groups - first, frames: (groups - first) * FRAMES });

for (const [name, hops, prewarmed] of [
	["lite-06 directly", [L6], false],
	["lite-07 directly", [L7], false],
	["draft-18 directly", [D18], false],
	["draft-22 directly", [D22], false],
	["lite-07 through a cold relay", [L7, L7], false],
	["lite-07 through a prewarmed relay", [L7, L7], true],
	["lite-06 through a cold relay", [L6, L6], false],
	["lite-06 through a prewarmed relay", [L6, L6], true],
	["lite-06 to a lite-07 viewer", [L6, L7], false],
	["lite-06 to a lite-07 viewer, prewarmed", [L6, L7], true],
	["lite-07 to a lite-06 viewer", [L7, L6], false],
	["lite-07 to a draft-22 viewer", [L7, D22], false],
	["draft-22 through a prewarmed relay", [D22, D22], true],
] as [string, Alpn[], boolean][]) {
	for (const passthrough of [false, true]) {
		test(`history after a finished live-edge read, ${name}, passthrough=${passthrough}`, async () => {
			const clock = manual();
			const { remotes, transports, close } = await chain({ hops, groups: 200, passthrough });
			let warm: Ordered | undefined;
			try {
				if (prewarmed) {
					// Held open, so the relay keeps the copy it filled.
					warm = remotes[0].track("video").subscribe(ALL).ordered();
					expect(await drain(clock, warm, false)).toEqual(whole(200));
				}
				const filled = transports[0].sendStreams.uni.length;
				const viewer = defined(remotes.at(-1));
				expect(await probe(clock, viewer)).toEqual(whole(200, 199));
				expect(await read(clock, viewer, ALL)).toEqual(whole(200));
				// Lite-07 lets an ended copy go once its feed closed, so its relay asks again.
				if (prewarmed && hops[0] !== L7) expect(transports[0].sendStreams.uni.length).toBe(filled);
			} finally {
				warm?.close();
				close();
			}
		});
	}
}

// A reader may take its time between subscribing and its first read, by which point the track ended: the
// copy still serves the history below where its feed started.
for (const [name, alpn] of [
	["lite-06", L6],
	["lite-07", L7],
	["draft-18", D18],
	["draft-22", D22],
] as [string, Alpn][]) {
	for (const routed of [false, true]) {
		test(`a first read after the track ended gets its history, ${name}, routed=${routed}`, async () => {
			const clock = manual();
			const chained = await chain({ hops: [alpn], groups: 25 });
			try {
				const remote = routed ? await chained.routed() : chained.remotes[0];
				const reader = remote.track("video").subscribe(ALL).ordered();
				await clock.drive(timeout(STALL, reader.finished()));
				await clock.drive(sleep(Duration.secs(5)));
				// The clean end says the track is over, not that this reader has it all.
				expect(await clock.drive(timeout(STALL, reader.closed))).toBeNull();
				expect(await drain(clock, reader)).toEqual(whole(25));
				if (routed) remote.close();
			} finally {
				chained.close();
			}
		});

		// As groups arrive the live edge comes first, leaving nothing unread while its history is fetched.
		for (const late of [false, true]) {
			test(`an arrival read gets the history of an ended track, ${name}, routed=${routed}, late=${late}`, async () => {
				const clock = manual();
				const chained = await chain({ hops: [alpn], groups: 25 });
				try {
					const remote = routed ? await chained.routed() : chained.remotes[0];
					const reader = remote.track("video").subscribe({ ranges: [{}] });
					if (late) {
						await clock.drive(timeout(STALL, reader.finished()));
						await clock.drive(sleep(Duration.secs(5)));
					}
					const got = new Set<number>();
					for (;;) {
						const group = await clock.drive(timeout(STALL, reader.recvGroup()));
						if (!group) break;
						got.add((Number(group.start) - FIRST) / STEP);
						group.close();
					}
					expect(got.size).toBe(25);
					reader.close();
					if (routed) remote.close();
				} finally {
					chained.close();
				}
			});
		}
	}
}

// A range an update narrowed below every group ends as one asked that way does.
for (const [name, alpn] of [
	["lite-06", L6],
	["lite-07", L7],
	["draft-22", D22],
] as [string, Alpn][]) {
	test(`a range narrowed below a track's groups ends with it, ${name}`, async () => {
		const clock = manual();
		const { publish, remotes, close } = await chain({ hops: [alpn], groups: 4, empty: true });
		try {
			const reader = remotes[0].track("video").subscribe(ALL).ordered();
			await clock.drive(sleep(Duration.secs(1)));
			reader.update({ ranges: [{ start: 0n, end: BigInt(FIRST - 1), order: "ascending" }] });
			await clock.drive(sleep(Duration.secs(1)));
			publish();
			expect(await clock.drive(timeout(STALL, reader.nextGroup()))).toBeUndefined();
			reader.close();
		} finally {
			close();
		}
	});
}

// A subscription bounded below every group ends having served none, which says nothing of the rest of the
// track to a wider reader sharing its copy, whenever that one arrives.
for (const [name, hops] of [
	["lite-06 directly", [L6]],
	["lite-07 directly", [L7]],
	["draft-18 directly", [D18]],
	["draft-22 directly", [D22]],
	["lite-06 to a lite-07 viewer", [L6, L7]],
] as [string, Alpn[]][]) {
	test(`a wider reader beside an empty bounded one gets the track, ${name}`, async () => {
		const clock = manual();
		const { remotes, close } = await chain({ hops, groups: 4 });
		try {
			const viewer = defined(remotes.at(-1));
			const below: Subscription = { ranges: [{ start: 0n, end: BigInt(FIRST - 1), order: "ascending" }] };
			const bounded = viewer.track("video").subscribe(below).ordered();
			expect(await clock.drive(timeout(STALL, bounded.nextGroup()))).toBeUndefined();
			expect(await read(clock, viewer, LATEST)).toEqual(whole(4, 3));
			expect(await read(clock, viewer, ALL)).toEqual(whole(4));
			bounded.close();
		} finally {
			close();
		}
	});
}

for (const [name, hops, retainedCases] of [
	["direct lite-06", [L6], [false, true]],
	["single draft-22", [D22], [false, true]],
	["draft-22 to lite-06", [D22, L6], [false, true]],
	// IETF copies deliberately do not use the legacy-feed proof from this fix.
	["lite-06 to draft-22", [L6, D22], [false]],
] as [string, Alpn[], boolean[]][]) {
	for (const retained of retainedCases) {
		test(`a latest reader beside a nonempty bounded copy gets only the latest group, ${name}, retained=${retained}`, async () => {
			const clock = manual();
			const { remotes, close } = await chain({ hops, groups: 4 });
			try {
				const viewer = defined(remotes.at(-1));
				let held: Ordered | undefined;
				if (retained) {
					const bounded: Subscription = {
						ranges: [{ start: 0n, end: BigInt(FIRST + STEP), order: "ascending" }],
					};
					held = viewer.track("video").subscribe(bounded).ordered();
					expect(await drain(clock, held, false)).toEqual(whole(2));
				}
				expect(await read(clock, viewer, LATEST)).toEqual(whole(4, 3));
				if (retained) expect(await read(clock, viewer, ALL)).toEqual(whole(4));
				held?.close();
			} finally {
				close();
			}
		});
	}
}

test("a latest reader beside a nonempty bounded lite-06 copy gets a group before an open track ends", async () => {
	const clock = manual();
	const { publish, track, remotes, close } = await chain({ hops: [L6], groups: 4, empty: true });
	try {
		const viewer = defined(remotes.at(-1));
		const bounded: Subscription = { ranges: [{ start: 0n, end: BigInt(FIRST + STEP), order: "ascending" }] };
		const held = viewer.track("video").subscribe(bounded).ordered();
		await clock.drive(timeout(STALL, held.info()));
		await clock.drive(sleep(Duration.millis(1)));
		publish(false, 0, 2);
		await clock.drive(yieldNow());
		for (let index = 0; index < 2; index++) {
			const group = defined(await clock.drive(timeout(STALL, held.nextGroup())));
			expect(Number(group.start)).toBe(FIRST + index * STEP);
			group.close();
		}
		const latest = viewer.track("video").subscribe(LATEST).ordered();
		await clock.drive(yieldNow());
		publish(false, 2, 3);
		await clock.drive(yieldNow());
		const group = defined(await clock.drive(timeout(STALL, latest.nextGroup())));
		expect(Number(group.start)).toBe(FIRST + 2 * STEP);
		group?.close();
		publish(false, 3, 4);
		const final = defined(await clock.drive(timeout(STALL, latest.nextGroup())));
		expect(Number(final.start)).toBe(FIRST + 3 * STEP);
		final.close();
		track.finish();
		expect(await clock.drive(timeout(STALL, latest.nextGroup()))).toBeUndefined();
		held.close();
		latest.close();
	} finally {
		close();
	}
});

test("a finite live join follows the lite-06 live edge through its end", async () => {
	const clock = manual();
	const { publish, track, remotes, close } = await chain({ hops: [L6], groups: 4, empty: true });
	try {
		const viewer = defined(remotes.at(-1));
		const live: Subscription = {
			ranges: [{ start: { live: { min: Duration.ZERO, max: Duration.ZERO } }, end: BigInt(FIRST + 4 * STEP) }],
		};
		const reader = viewer.track("video").subscribe(live).ordered();
		await clock.drive(timeout(STALL, reader.info()));
		await clock.drive(sleep(Duration.millis(1)));
		publish(false);
		track.finish();
		expect(await drain(clock, reader)).toEqual(whole(4, 3));
	} finally {
		close();
	}
});

// A publisher's max age clamps an unlimited reader's budget to the one a finite reader asks, so only
// what each asked tells them apart: the finite one stays behind the live edge's start on a wire whose
// fills cannot carry a budget. The IETF drafts differ from Rust there, whose copy keeps their declared
// start for a finite reader; neither changes once the track ends.
for (const [name, alpn, first] of [
	["lite-06", L6, 24],
	["lite-07", L7, 0],
	["draft-18", D18, 0],
	["draft-22", D22, 0],
] as [string, Alpn, number][]) {
	test(`a publisher's max age leaves history unlimited, ${name}`, async () => {
		const clock = manual();
		const age = Duration.secs(10);
		const { remotes, close } = await chain({ hops: [alpn], groups: 25, maxAge: age });
		try {
			expect(await read(clock, remotes[0], LATEST)).toEqual(whole(25, 24));
			const finite: Subscription = { ranges: [{ start: { live: { min: null, max: age } }, order: "ascending" }] };
			expect(await read(clock, remotes[0], finite)).toEqual(whole(25, first));
			expect(await read(clock, remotes[0], ALL)).toEqual(whole(25));
		} finally {
			close();
		}
	});

	// A bounded history read below every group a finished track holds ends rather than waiting.
	test(`a bounded read below a finished track's groups ends, ${name}`, async () => {
		const clock = manual();
		const { remotes, close } = await chain({ hops: [alpn], groups: 4 });
		try {
			const below: Subscription = { ranges: [{ start: 0n, end: BigInt(FIRST - 1), order: "ascending" }] };
			expect(await read(clock, remotes[0], below)).toEqual({ first: undefined, groups: 0, frames: 0 });
		} finally {
			close();
		}
	});
}

// A finite lite-07 join over an ended IETF copy may find older groups past its budget, but the publisher
// names none of what the copy can still reach missing, so a later read gets it all.
for (const [name, alpn] of [
	["draft-18", D18],
	["draft-22", D22],
] as [string, Alpn][]) {
	for (const passthrough of [false, true]) {
		test(`a finite join over an ended ${name} copy loses no history, passthrough=${passthrough}`, async () => {
			const clock = manual();
			const { remotes, close } = await chain({ hops: [alpn, L7], groups: 25, passthrough });
			try {
				expect(await read(clock, remotes[1], LATEST)).toEqual(whole(25, 24));
				const finite: Subscription = { ranges: [{ start: { live: { min: null, max: Duration.secs(1) } } }] };
				const reader = remotes[1].track("video").subscribe(finite).ordered();
				const got: number[] = [];
				const missing: number[] = [];
				for (;;) {
					const item = await clock.drive(timeout(STALL, reader.nextItem()));
					if (!item) break;
					if (item.kind === "group") {
						got.push((Number(item.group.start) - FIRST) / STEP);
						item.group.close();
					} else if (item.error instanceof NotFound) {
						for (let i = 0; i < 25; i++) {
							const key = BigInt(FIRST + i * STEP);
							if (item.start <= key && key < item.end) missing.push(i);
						}
					}
				}
				reader.close();
				expect(missing).toEqual([]);
				expect(got.at(-1)).toBe(24);
				expect(await read(clock, remotes[1], ALL)).toEqual(whole(25));
			} finally {
				close();
			}
		});
	}
}

/** `stream`'s bytes, with its end held until `end` settles. */
async function heldOpen(stream: Reader, end: Promise<void>) {
	const bytes = await stream.readAll();
	const rest = new ReadableStream<Uint8Array>({
		async start(controller) {
			await end;
			controller.close();
		},
	});
	return new Reader(rest, bytes, stream.version);
}

// A range FETCH asked before SUBSCRIBE_OK can take the live group's key ahead of the join's fill. The
// fill is then a duplicate, so the live tail has no head to continue, which gives up nothing the range
// FETCH brings: whether its copy finished by then, and whichever of the fill and the tail comes first.
for (const passthrough of [false, true]) {
	for (const finished of [false, true]) {
		for (const first of ["fill", "tail"] as const) {
			test(`a draft-22 range FETCH keeps the group its join lost, passthrough=${passthrough}, finished=${finished}, first=${first}`, async () => {
				const clock = manual();
				const { remotes, close } = await chain({ hops: [D22, L7], groups: 25, passthrough });
				const taken = Promise.withResolvers<void>();
				const end = Promise.withResolvers<void>();
				const done = { range: Promise.withResolvers<void>(), fill: Promise.withResolvers<void>() };
				const tailed = Promise.withResolvers<void>();
				let filling = false;
				const { receive } = RangeFetch.prototype;
				const { runSubscribe } = Publisher.prototype;
				const { handleFetch, handleGroup } = Subscriber.prototype;
				const spies = [
					spyOn(RangeFetch.prototype, "receive").mockImplementation(async function (
						this: RangeFetch,
						stream,
					) {
						const held = await heldOpen(stream, end.promise);
						// Every object is buffered, so the group is written up to the held end here.
						const receiving = receive.call(this, held);
						filling = true;
						taken.resolve();
						await receiving;
						done.range.resolve();
					}),
					spyOn(Publisher.prototype, "runSubscribe").mockImplementation(async function (
						this: Publisher,
						...args
					) {
						await taken.promise;
						return runSubscribe.apply(this, args);
					}),
					spyOn(Subscriber.prototype, "handleFetch").mockImplementation(async function (
						this: Subscriber,
						stream,
					) {
						// Only the join's fill follows the range FETCH.
						if (!filling) return handleFetch.call(this, stream);
						if (first === "tail") await tailed.promise;
						await handleFetch.call(this, stream);
						done.fill.resolve();
					}),
					spyOn(Subscriber.prototype, "handleGroup").mockImplementation(async function (
						this: Subscriber,
						...args
					) {
						if (first === "fill") await done.fill.promise;
						if (finished) {
							end.resolve();
							await done.range.promise;
						}
						const handling = handleGroup.apply(this, args);
						tailed.resolve();
						await handling;
						end.resolve();
					}),
				];
				try {
					expect(await read(clock, remotes[1], LATEST)).toEqual(whole(25, 24));
					for (const spy of spies) expect(spy).toHaveBeenCalled();
				} finally {
					for (const gate of [taken, end, done.range, done.fill, tailed]) gate.resolve();
					close();
					for (const spy of spies) spy.mockRestore();
				}
			});
		}
	}
}

// The head of a live group is the join's own until its tail continues it, wherever the head has got to
// when the tail arrives: not here yet, still being written, or written and waiting.
for (const [name, alpn] of [
	["draft-18", D18],
	["draft-22", D22],
] as [string, Alpn][]) {
	for (const head of ["pending", "writing", "ready"] as const) {
		test(`a live tail continues its joining head, ${name}, head=${head}`, async () => {
			const clock = manual();
			const { track, remotes, close } = await chain({ hops: [alpn], groups: 0, empty: true });
			const start = Promise.withResolvers<void>();
			const end = Promise.withResolvers<void>();
			const landed = Promise.withResolvers<void>();
			const tail = Promise.withResolvers<void>();
			const { handleFetch, handleGroup } = Subscriber.prototype;
			const fetched = spyOn(Subscriber.prototype, "handleFetch").mockImplementation(async function (
				this: Subscriber,
				stream,
			) {
				await start.promise;
				await handleFetch.call(this, await heldOpen(stream, end.promise));
				landed.resolve();
			});
			// The tail's header arrives as soon as the subscription does.
			const tailed = spyOn(Subscriber.prototype, "handleGroup").mockImplementation(async function (
				this: Subscriber,
				...args
			) {
				await tail.promise;
				return handleGroup.apply(this, args);
			});
			const at = (millis: number) => new Timestamp(FIRST + millis * 1000, Timescale.MICRO);
			const group = track.appendGroup({ payload, timestamp: at(0) });
			group.writeFrame({ payload, timestamp: at(1) });
			const reader = remotes[0].track("video").subscribe(LATEST).ordered();
			try {
				await clock.drive(timeout(STALL, reader.info()));
				const next = reader.nextGroup();
				if (head !== "pending") {
					start.resolve();
					// Held from before the tail lands, so a copy fetched again could not stand in for it.
					await clock.drive(timeout(STALL, next));
				}
				if (head === "ready") {
					end.resolve();
					await clock.drive(timeout(STALL, landed.promise));
				}
				tail.resolve();
				// The rest of the group is all its live stream carries.
				group.writeFrame({ payload, timestamp: at(2) });
				group.finish();
				track.finish();
				await clock.drive(sleep(Duration.millis(10)));
				start.resolve();
				end.resolve();
				const got = defined(await clock.drive(timeout(STALL, next)));
				for (let frame = 0; frame < 3; frame++)
					expect(await clock.drive(timeout(STALL, got.readFrame()))).toBeDefined();
				expect(await clock.drive(timeout(STALL, got.readFrame()))).toBeUndefined();
				expect(await clock.drive(timeout(STALL, reader.nextGroup()))).toBeUndefined();
				got.close();
				expect(fetched).toHaveBeenCalledTimes(1);
				expect(tailed).toHaveBeenCalled();
			} finally {
				start.resolve();
				end.resolve();
				tail.resolve();
				reader.close();
				close();
				fetched.mockRestore();
				tailed.mockRestore();
			}
		});
	}
}

// The history an ended IETF subscription still fetches never outlives its session: closing it midway
// ends the read rather than leaving it waiting on fills nobody serves.
for (const [name, alpn] of [
	["draft-18", D18],
	["draft-22", D22],
] as [string, Alpn][]) {
	test(`a session closing under an ended track's history ends the read, ${name}`, async () => {
		const clock = manual();
		const { remotes, viewers, publishers, close } = await chain({ hops: [alpn], groups: 200 });
		try {
			const reader = remotes[0].track("video").subscribe(ALL).ordered();
			expect(await clock.drive(timeout(STALL, reader.nextGroup()))).toBeDefined();
			publishers[0].abort();
			const rest = (async () => {
				while (await reader.nextGroup());
			})().catch(() => {});
			await clock.drive(timeout(STALL, rest));
			// The viewer's session is torn down whole, with nothing left waiting.
			await clock.drive(timeout(STALL, viewers[0].closed));
			reader.close();
		} finally {
			close();
		}
	});

	// Nor on a FETCH the peer answered whose objects never came before it left.
	for (const [routed, arrival] of [
		[false, false],
		[false, true],
		[true, false],
		[true, true],
	]) {
		test(`a session closing before a FETCH's objects ends the read, ${name}, routed=${routed}, arrival=${arrival}`, async () => {
			const clock = manual();
			const {
				remotes,
				routed: route,
				transports,
				viewers,
				publishers,
				close,
			} = await chain({
				hops: [alpn],
				groups: 25,
			});
			try {
				const remote = routed ? await route() : remotes[0];
				const track = remote.track("video");
				const reader = arrival ? track.subscribe({ ranges: [{}] }) : track.subscribe(ALL).ordered();
				await clock.drive(timeout(STALL, reader.finished()));
				await clock.drive(sleep(Duration.secs(5)));
				transports[0].holdUnis();
				const rest = (async () => {
					for (;;) {
						const group = await ("recvGroup" in reader ? reader.recvGroup() : reader.nextGroup());
						if (!group) return;
						group.close();
					}
				})().catch((err: unknown) => err);
				await clock.drive(sleep(Duration.millis(100)));
				expect(transports[0].heldUnis()).toBeGreaterThan(0);
				publishers[0].abort();
				// The history was refused, not absent, so the read never passes it for the whole track.
				expect(await clock.drive(timeout(STALL, rest))).toBeInstanceOf(Error);
				await clock.drive(timeout(STALL, viewers[0].closed));
				reader.close();
				if (routed) remote.close();
			} finally {
				close();
			}
		});
	}

	// Nothing then says where the track ends, so the copy goes once the history already asked lands.
	test(`a track ending without END_OF_TRACK delivers its history, ${name}`, async () => {
		const clock = manual();
		const unmarked = spyOn(hooks, "endTrack").mockImplementation(() => {});
		const { remotes, transports, close } = await chain({ hops: [alpn], groups: 25 });
		try {
			transports[0].holdUnis();
			const reader = remotes[0].track("video").subscribe(ALL).ordered();
			const rest = (async () => {
				let groups = 0;
				while (await reader.nextGroup()) groups++;
				return groups;
			})();
			// The live edge lands, then the subscription ends with only the FETCH outstanding.
			await clock.drive(sleep(Duration.millis(100)));
			while (transports[0].heldUnis() > 1) transports[0].releaseOldestUni();
			await clock.drive(sleep(Duration.secs(5)));
			expect(transports[0].heldUnis()).toBeGreaterThan(0);
			transports[0].release();
			expect(await clock.drive(timeout(STALL, rest))).toBe(25);
			reader.close();
		} finally {
			unmarked.mockRestore();
			close();
		}
	});
}
