// An independent history read after a finished live-edge read gets every retained group, whatever wire
// each hop speaks: the feed that served the live edge has ended, so only a fill brings what it left out.
// Mirrors rs/moq-net/tests/integration/history_after_live.rs.

import { expect, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import type { Consumer as BroadcastConsumer } from "./broadcast.ts";
import { accept, connect } from "./connection/index.ts";
import type { Session } from "./connection/session.ts";
import { defined } from "./defined.test-util.ts";
import { NotFound } from "./error.ts";
import { fixture } from "./fixture.test-util.ts";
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

const url = new URL("https://localhost:4443/test");
const path = Path.from("vod");
const payload = new TextEncoder().encode("x");
const STALL = Duration.millis(10_000);

const L5 = Lite.ALPN_05;
const L6 = Lite.ALPN_06;
const L7 = Lite.ALPN_07;
const D18 = Ietf.ALPN.DRAFT_18;
const D22 = Ietf.ALPN.DRAFT_22;
type Alpn = typeof L5 | typeof L6 | typeof L7 | typeof D18 | typeof D22;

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
	const { scope, during, advance, drive: driveFor } = fixture();
	function hold<T extends { close(): void }>(resource: T) {
		return scope.adopt(resource, (value) => value.close());
	}
	function drive<T>(work: PromiseLike<T>) {
		return driveFor(STALL, work);
	}

	const source = hold(new OriginProducer());
	const broadcast = hold(source.route(path).broadcast);
	hold(defined(broadcast.createTrack("catalog", { timescale: Timescale.MILLI })));
	const track = hold(
		defined(broadcast.createTrack("video", { ...(passthrough ? {} : { timescale: Timescale.MICRO }), maxAge })),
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
	const remotes: BroadcastConsumer[] = [];
	const viewers: Session[] = [];
	const publishers: Session[] = [];
	const transports: MockTransport[] = [];
	let origin = source;
	for (const alpn of hops) {
		const pair = createMockTransportPair(alpn);
		// A test can time out before either session is ready.
		hold(pair.client);
		hold(pair.server);
		const [viewer, publisher] = await during(
			Promise.all([
				connect({ url, transport: pair.client }),
				accept({ transport: pair.server, url, publish: origin.consume() }),
			]),
		);
		scope.defer(() => publisher.abort());
		scope.defer(() => viewer.abort());
		const remote = hold(wireOf(viewer).consume(path));
		remotes.push(remote);
		transports.push(pair.server);
		viewers.push(viewer);
		publishers.push(publisher);
		const next = hold(new OriginProducer());
		const claim = scope.use(next.claim(path));
		void (async () => {
			for await (const request of claim.requested()) request.serve(remote.clone());
		})();
		origin = next;
	}
	return {
		advance,
		drive,
		hold,
		scope,
		track,
		publish,
		/** The broadcast as the session of each hop reads it, publisher first. */
		remotes,
		/** The broadcast as the last hop's origin routes it. */
		routed: async () => hold(await during(origin.consume().request(path).broadcast())),
		/** The transport each hop publishes over. */
		transports,
		/** Each hop's sessions. */
		viewers,
		publishers,
		/** An independent read must release its copy before the next subscription. */
		async read(remote: BroadcastConsumer, subscription: Subscription) {
			const reader = hold(remote.track("video").subscribe(subscription).ordered());
			const got = await drive(drain(reader));
			reader.close();
			return got;
		},
	};
}

/** The caller drives the entire drain once, avoiding a timer and host task per frame. */
async function drain(reader: Ordered) {
	const got = { first: undefined as number | undefined, groups: 0, frames: 0 };
	for (;;) {
		const group = await reader.nextGroup();
		if (!group) return got;
		try {
			const index = (Number(group.start) - FIRST) / STEP;
			got.first ??= index;
			expect(index).toBe(got.first + got.groups);
			got.groups++;
			while (await group.readFrame()) got.frames++;
		} finally {
			group.close();
		}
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
			// A lite-07 viewer over lite-06 opens a recovery per run. Even 100 groups before the
			// live edge span multiple FILL_WORK batches in #driveFills on both cold and warm relays.
			const groups = hops[0] === L6 && hops[1] === L7 ? 101 : 200;
			const { remotes, transports, hold, drive, read } = await chain({ hops, groups, passthrough });
			if (prewarmed) {
				// Held open, so the relay keeps the copy it filled.
				const warm = hold(remotes[0].track("video").subscribe(ALL).ordered());
				expect(await drive(drain(warm))).toEqual(whole(groups));
			}
			const filled = transports[0].sendStreams.uni.length;
			const viewer = defined(remotes.at(-1));
			// Probe the live edge, waiting for its start and end, then drop it before asking for history.
			const probe = hold(viewer.track("video").subscribe(LATEST));
			await drive(probe.info());
			const reader = probe.ordered();
			await drive(reader.finished());
			expect(await drive(drain(reader))).toEqual(whole(groups, groups - 1));
			reader.close();
			expect(await read(viewer, ALL)).toEqual(whole(groups));
			// Lite-07 lets an ended copy go once its feed closed, so its relay asks again.
			if (prewarmed && hops[0] !== L7) expect(transports[0].sendStreams.uni.length).toBe(filled);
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
			const { remotes, routed: route, hold, drive, advance } = await chain({ hops: [alpn], groups: 25 });
			const remote = routed ? await route() : remotes[0];
			const reader = hold(remote.track("video").subscribe(ALL).ordered());
			await drive(reader.finished());
			await advance(Duration.secs(5));
			// The clean end says the track is over, not that this reader has it all.
			expect(await drive(reader.closed)).toBeNull();
			expect(await drive(drain(reader))).toEqual(whole(25));
		});

		// As groups arrive the live edge comes first, leaving nothing unread while its history is fetched.
		for (const late of [false, true]) {
			test(`an arrival read gets the history of an ended track, ${name}, routed=${routed}, late=${late}`, async () => {
				const { remotes, routed: route, hold, drive, advance } = await chain({ hops: [alpn], groups: 25 });
				const remote = routed ? await route() : remotes[0];
				const reader = hold(remote.track("video").subscribe({ ranges: [{}] }));
				if (late) {
					await drive(reader.finished());
					await advance(Duration.secs(5));
				}
				const arrivals = async () => {
					const got = new Set<number>();
					for (;;) {
						const group = await reader.recvGroup();
						if (!group) return got.size;
						got.add((Number(group.start) - FIRST) / STEP);
						group.close();
					}
				};
				expect(await drive(arrivals())).toBe(25);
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
		const { publish, remotes, hold, drive, advance } = await chain({ hops: [alpn], groups: 4, empty: true });
		const reader = hold(remotes[0].track("video").subscribe(ALL).ordered());
		await advance(Duration.secs(1));
		reader.update({ ranges: [{ start: 0n, end: BigInt(FIRST - 1), order: "ascending" }] });
		await advance(Duration.secs(1));
		publish();
		expect(await drive(reader.nextGroup())).toBeUndefined();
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
		const { remotes, hold, drive, read } = await chain({ hops, groups: 4 });
		const viewer = defined(remotes.at(-1));
		const below: Subscription = { ranges: [{ start: 0n, end: BigInt(FIRST - 1), order: "ascending" }] };
		const bounded = hold(viewer.track("video").subscribe(below).ordered());
		expect(await drive(bounded.nextGroup())).toBeUndefined();
		expect(await read(viewer, LATEST)).toEqual(whole(4, 3));
		expect(await read(viewer, ALL)).toEqual(whole(4));
	});
}

const prefix: Subscription = { ranges: [{ start: 0n, end: BigInt(FIRST + STEP), order: "ascending" }] };

for (const hops of [[L6], [D22], [D22, L6], [L6, D22]] as Alpn[][]) {
	for (const retained of [false, true]) {
		test(`latest then history, ${hops.join(" to ")}, retained bounded reader=${retained}`, async () => {
			const { remotes, hold, drive, read } = await chain({ hops, groups: 4 });
			const viewer = defined(remotes.at(-1));
			if (retained) {
				const bounded = hold(viewer.track("video").subscribe(prefix).ordered());
				expect(await drive(drain(bounded))).toEqual(whole(2));
			}
			expect(await read(viewer, LATEST)).toEqual(whole(4, 3));
			expect(await read(viewer, ALL)).toEqual(whole(4));
		});
	}
}

for (const alpn of [L5, L6] as const) {
	test(`a capped latest join reads the first group before track end, ${alpn}`, async () => {
		const { remotes, hold, drive, publish } = await chain({ hops: [alpn], groups: 1, empty: true });
		const range = { start: { live: { min: Duration.ZERO, max: Duration.ZERO } }, end: BigInt(FIRST + STEP) };
		const reader = hold(
			remotes[0]
				.track("video")
				.subscribe({ ranges: [range] })
				.ordered(),
		);
		await drive(reader.info());
		publish(false);
		const group = hold(defined(await drive(reader.nextGroup())));
		expect(group.start).toBe(BigInt(FIRST));
	});

	for (const groups of [2, 4]) {
		test(`a latest join after a drained prefix on a quiet track of ${groups} groups, ${alpn}`, async () => {
			const { remotes, hold, drive, publish, track } = await chain({ hops: [alpn], groups, empty: true });
			const viewer = remotes[0];
			const bounded = hold(viewer.track("video").subscribe(prefix).ordered());
			const latest = hold(viewer.track("video").subscribe(LATEST).ordered());
			await drive(bounded.info());
			publish(false);
			expect(await drive(drain(bounded))).toEqual(whole(2));
			const group = hold(defined(await drive(latest.nextGroup())));
			expect(group.start).toBe(BigInt(FIRST + (groups - 1) * STEP));
			publish(false, groups, groups + 1);
			const next = hold(defined(await drive(latest.nextGroup())));
			expect(next.start).toBe(BigInt(FIRST + groups * STEP));
			track.finish();
			expect(await drive(latest.nextGroup())).toBeUndefined();
		});
	}
}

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
		const age = Duration.secs(10);
		const { remotes, read } = await chain({ hops: [alpn], groups: 25, maxAge: age });
		expect(await read(remotes[0], LATEST)).toEqual(whole(25, 24));
		const finite: Subscription = { ranges: [{ start: { live: { min: null, max: age } }, order: "ascending" }] };
		expect(await read(remotes[0], finite)).toEqual(whole(25, first));
		expect(await read(remotes[0], ALL)).toEqual(whole(25));
	});

	// A bounded history read below every group a finished track holds ends rather than waiting.
	test(`a bounded read below a finished track's groups ends, ${name}`, async () => {
		const { remotes, read } = await chain({ hops: [alpn], groups: 4 });
		const below: Subscription = { ranges: [{ start: 0n, end: BigInt(FIRST - 1), order: "ascending" }] };
		expect(await read(remotes[0], below)).toEqual({ first: undefined, groups: 0, frames: 0 });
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
			const { remotes, hold, drive, read } = await chain({ hops: [alpn, L7], groups: 25, passthrough });
			expect(await read(remotes[1], LATEST)).toEqual(whole(25, 24));
			const finite: Subscription = { ranges: [{ start: { live: { min: null, max: Duration.secs(1) } } }] };
			const reader = hold(remotes[1].track("video").subscribe(finite).ordered());
			const got: number[] = [];
			const missing: number[] = [];
			const items = async () => {
				for (;;) {
					const item = await reader.nextItem();
					if (!item) return;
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
			};
			await drive(items());
			reader.close();
			expect(missing).toEqual([]);
			expect(got.at(-1)).toBe(24);
			expect(await read(remotes[1], ALL)).toEqual(whole(25));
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
				const { remotes, scope, read } = await chain({ hops: [D22, L7], groups: 25, passthrough });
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
				scope.defer(() => {
					for (const gate of [taken, end, done.range, done.fill, tailed]) gate.resolve();
					for (const spy of spies) spy.mockRestore();
				});
				expect(await read(remotes[1], LATEST)).toEqual(whole(25, 24));
				for (const spy of spies) expect(spy).toHaveBeenCalled();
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
			const { track, remotes, hold, scope, advance, drive } = await chain({
				hops: [alpn],
				groups: 0,
				empty: true,
			});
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
			scope.defer(() => {
				start.resolve();
				end.resolve();
				tail.resolve();
				fetched.mockRestore();
				tailed.mockRestore();
			});
			const at = (millis: number) => new Timestamp(FIRST + millis * 1000, Timescale.MICRO);
			const group = track.appendGroup({ payload, timestamp: at(0) });
			group.writeFrame({ payload, timestamp: at(1) });
			const reader = hold(remotes[0].track("video").subscribe(LATEST).ordered());
			await drive(reader.info());
			const next = reader.nextGroup();
			if (head !== "pending") {
				start.resolve();
				// Held from before the tail lands, so a copy fetched again could not stand in for it.
				await drive(next);
			}
			if (head === "ready") {
				end.resolve();
				await drive(landed.promise);
			}
			tail.resolve();
			// The rest of the group is all its live stream carries.
			group.writeFrame({ payload, timestamp: at(2) });
			group.finish();
			track.finish();
			await advance(Duration.millis(10));
			start.resolve();
			end.resolve();
			const got = hold(defined(await drive(next)));
			const frames = async () => {
				for (let frame = 0; frame < 3; frame++) expect(await got.readFrame()).toBeDefined();
				expect(await got.readFrame()).toBeUndefined();
				expect(await reader.nextGroup()).toBeUndefined();
			};
			await drive(frames());
			expect(fetched).toHaveBeenCalledTimes(1);
			expect(tailed).toHaveBeenCalled();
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
		const { remotes, viewers, publishers, hold, drive } = await chain({ hops: [alpn], groups: 200 });
		const reader = hold(remotes[0].track("video").subscribe(ALL).ordered());
		expect(await drive(reader.nextGroup())).toBeDefined();
		publishers[0].abort();
		const rest = (async () => {
			while (await reader.nextGroup());
		})().catch(() => {});
		await drive(rest);
		// The viewer's session is torn down whole, with nothing left waiting.
		await drive(viewers[0].closed);
	});

	// Nor on a FETCH the peer answered whose objects never came before it left.
	for (const [routed, arrival] of [
		[false, false],
		[false, true],
		[true, false],
		[true, true],
	]) {
		test(`a session closing before a FETCH's objects ends the read, ${name}, routed=${routed}, arrival=${arrival}`, async () => {
			const {
				remotes,
				routed: route,
				transports,
				viewers,
				publishers,
				hold,
				advance,
				drive,
			} = await chain({
				hops: [alpn],
				groups: 25,
			});
			const remote = routed ? await route() : remotes[0];
			const track = remote.track("video");
			const reader = hold(arrival ? track.subscribe({ ranges: [{}] }) : track.subscribe(ALL).ordered());
			await drive(reader.finished());
			await advance(Duration.secs(5));
			transports[0].holdUnis();
			const rest = (async () => {
				for (;;) {
					const group = await ("recvGroup" in reader ? reader.recvGroup() : reader.nextGroup());
					if (!group) return;
					group.close();
				}
			})().catch((err: unknown) => err);
			await advance(Duration.millis(100));
			expect(transports[0].heldUnis()).toBeGreaterThan(0);
			publishers[0].abort();
			// The history was refused, not absent, so the read never passes it for the whole track.
			expect(await drive(rest)).toBeInstanceOf(Error);
			await drive(viewers[0].closed);
		});
	}

	// Nothing then says where the track ends, so the copy goes once the history already asked lands.
	test(`a track ending without END_OF_TRACK delivers its history, ${name}`, async () => {
		const { remotes, transports, hold, scope, advance, drive } = await chain({ hops: [alpn], groups: 25 });
		const unmarked = spyOn(hooks, "endTrack").mockImplementation(() => {});
		scope.defer(() => unmarked.mockRestore());
		transports[0].holdUnis();
		const reader = hold(remotes[0].track("video").subscribe(ALL).ordered());
		const rest = (async () => {
			let groups = 0;
			while (await reader.nextGroup()) groups++;
			return groups;
		})();
		// The live edge lands, then the subscription ends with only the FETCH outstanding.
		await advance(Duration.millis(100));
		while (transports[0].heldUnis() > 1) transports[0].releaseOldestUni();
		await advance(Duration.secs(5));
		expect(transports[0].heldUnis()).toBeGreaterThan(0);
		transports[0].release();
		expect(await drive(rest)).toBe(25);
	});
}
