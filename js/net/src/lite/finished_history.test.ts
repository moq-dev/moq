// A publisher that caches only its newest group and serves the rest from its history, as an archive
// does: a live join reaching back reads that history over a session as it does beside the publisher,
// rather than starting at the first group cached. Mirrors
// rs/moq-net/tests/integration/finished_history.rs.

import { expect, test } from "bun:test";
import { Duration, sleep, timeout } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import type { Consumer as BroadcastConsumer } from "../broadcast.ts";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import type { FillGroups } from "../fill.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Requests } from "../track.ts";
import { wireOf } from "../wire.ts";
import { ALPN_07 } from "./version.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");
const path = Path.from("vod");
const payload = new TextEncoder().encode("x");
const STALL = Duration.millis(10_000);
/** The stored groups, each ending where the next starts. */
const GROUPS = [0n, 2000n, 4000n, 6000n, 8000n, 10000n, 12000n, 14000n];
const END = 16000n;

const frame = (key: bigint) => ({ payload, timestamp: Timestamp.fromMillis(Number(key)) });

/** Answer the fill of a stored track that lost `lost`, a group at a time and a hole at once. */
async function serve(fill: FillGroups, lost?: bigint, lookup?: Duration) {
	for (let key = await fill.wantedChanged(); key !== undefined; key = await fill.wantedChanged()) {
		if (lookup) await sleep(lookup);
		const at = key;
		const time = at === fill.start && fill.floor < fill.start;
		const stored = GROUPS.findLast((group) => (time ? group <= at : group === at));
		if (stored === undefined || stored === lost) {
			const below = GROUPS.findLast((group) => group < at);
			fill.dropGroups(below === undefined ? 0n : below + 1n, GROUPS.find((group) => group > at) ?? END);
			continue;
		}
		const group = fill.accept(stored);
		group?.writeFrame(frame(stored));
		group?.finishAt(stored + 2000n);
	}
	fill.close();
}

async function serveAll(requests: Requests, lost?: bigint, lookup?: Duration) {
	for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill())
		void serve(fill, lost, lookup);
}

/** A relay's session reading `path` from `origin`, and the origin it serves it from in turn. */
async function relay(origin: OriginProducer) {
	const pair = createMockTransportPair(ALPN_07);
	const [upstream, session] = await Promise.all([
		accept({ transport: pair.server, url, publish: origin.consume() }),
		connect({ url, transport: pair.client }),
	]);
	const copy = wireOf(session).consume(path);
	const next = new OriginProducer();
	const claim = next.claim(path);
	void (async () => {
		for await (const request of claim.requested()) request.serve(copy.clone());
	})();
	return {
		copy,
		origin: next,
		close() {
			claim.close();
			next.close();
			copy.close();
			session.abort();
			upstream.abort();
		},
	};
}

interface Publish {
	/** How many sessions the reader is from the publisher. */
	sessions: number;
	finished: boolean;
	/** A stored group the publisher can't serve. */
	lost?: bigint;
	/** How many of the newest groups the publisher caches. */
	cached?: number;
	/** How long the publisher takes to look a group up. */
	lookup?: Duration;
}

/** Publish the stored track, with the broadcast as read over a chain of sessions. */
async function publish({ sessions, finished, lost, cached = 1, lookup }: Publish) {
	const source = new OriginProducer();
	const broadcast = source.route(path).broadcast;
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const requests = track.requests();
	void serveAll(requests, lost, lookup);
	for (const key of GROUPS.slice(-cached)) requests.createGroup(frame(key)).finishAt(key + 2000n);
	const finish = (group: bigint) => {
		track.finishAt({ group, frame: 0 });
		track.close();
	};
	if (finished) finish(END);
	const relays: Awaited<ReturnType<typeof relay>>[] = [];
	for (let hop = 0; hop < sessions; hop++) relays.push(await relay(relays.at(-1)?.origin ?? source));
	const local = sessions === 0 ? broadcast.consume() : undefined;
	return {
		remote: (relays.at(-1)?.copy ?? local) as BroadcastConsumer,
		/** Go live with another group. */
		produce: (key: bigint) => requests.createGroup(frame(key)).finishAt(key + 2000n),
		finish,
		close() {
			local?.close();
			for (const hop of relays.reverse()) hop.close();
			requests.close();
			broadcast.close();
			source.close();
		},
	};
}

/** The groups a live join gets: to a finished track's end, or until a live one has no more. */
async function read(clock: Manual, { max, ...options }: Publish & { max: Duration | null }): Promise<bigint[]> {
	const { remote, close } = await publish(options);
	const reader = remote
		.track("video")
		.subscribe({ ranges: [{ start: { live: { min: null, max } }, order: "ascending" }] })
		.ordered();
	const groups: bigint[] = [];
	try {
		for (;;) {
			const next = timeout(STALL, reader.nextGroup());
			const group = await clock.drive(options.finished ? next : next.catch(() => undefined));
			if (!group) return groups;
			while (await clock.drive(timeout(STALL, group.readFrame())));
			groups.push(group.start);
			group.close();
		}
	} finally {
		reader.close();
		close();
	}
}

const LONG = Duration.millis(30_000);

for (const sessions of [0, 1, 2]) {
	for (const finished of [true, false]) {
		for (const [max, expected] of [
			[LONG, GROUPS],
			[null, GROUPS],
			// 5 s behind the newest group lies in the one starting at 8 s.
			[Duration.millis(5_000), GROUPS.slice(4)],
			[Duration.ZERO, GROUPS.slice(7)],
		] as const) {
			const name = `max ${max?.asMillis() ?? "any"}`;
			test(`a live join over ${sessions} sessions reads a ${finished ? "finished" : "live"} track's history: ${name}`, async () => {
				expect(await read(manual(), { sessions, finished, max })).toEqual([...expected]);
			});
		}
	}

	// A viewer joining live leaves while the publisher still looks its history up: the relay serves
	// the others' fetches rather than waiting on what that viewer's subscription was promised.
	if (sessions > 0) {
		for (const max of [Duration.ZERO, Duration.millis(1), Duration.millis(5_000), LONG]) {
			for (const cached of [1, 3]) {
				test(`a fetch over ${sessions} sessions outlives a live join: max ${max.asMillis()}, ${cached} cached`, async () => {
					const clock = manual();
					const lookup = Duration.millis(500);
					const { remote, close } = await publish({ sessions, finished: false, cached, lookup });
					const joined = remote
						.track("video")
						.subscribe({ ranges: [{ start: { live: { min: null, max } } }] });
					try {
						const newest = defined(await clock.drive(timeout(STALL, joined.recvGroup())));
						expect(newest.start).toBe(GROUPS[GROUPS.length - 1]);
						const fetching = remote.track("video").fetchGroup(GROUPS[2]);
						fetching.catch(() => {});
						await clock.advance(Duration.millis(200));
						joined.close();
						await clock.advance(Duration.millis(100));
						const other = await clock.drive(timeout(STALL, remote.track("video").fetchGroup(GROUPS[1])));
						expect(other.start).toBe(GROUPS[1]);
						expect((await clock.drive(timeout(STALL, fetching))).start).toBe(GROUPS[2]);
					} finally {
						joined.close();
						close();
					}
				});
			}
		}
	}

	// A viewer reaching further back than one already reading gets the history that one left out: the
	// relay places both on one subscription. So it does when the track finishes just after it joined:
	// see https://github.com/moq-dev/moq/issues/13620.
	if (sessions === 1) {
		for (const first of [Duration.ZERO, Duration.millis(5_000), LONG]) {
			for (const [live, finished, cached] of [
				[0, "never", 1],
				[1, "never", 1],
				[4, "never", 1],
				[0, "before", 1],
				[4, "before", 1],
				[0, "after", 1],
				[4, "after", 1],
				[0, "after", GROUPS.length],
			] as const) {
				test(`a later join reads the history of a track finished ${finished}: max ${first.asMillis()} first, ${live} produced, ${cached} cached`, async () => {
					const clock = manual();
					const { remote, produce, finish, close } = await publish({ sessions, finished: false, cached });
					const join = (max: Duration) =>
						remote.track("video").subscribe({ ranges: [{ start: { live: { min: null, max } } }] });
					const early = join(first);
					try {
						expect(defined(await clock.drive(timeout(STALL, early.recvGroup()))).start).toBe(14000n);
						const produced = Array.from({ length: live }, (_, index) => END + BigInt(index) * 2000n);
						for (const key of produced) {
							produce(key);
							await clock.advance(Duration.millis(100));
						}
						const end = () => finish(END + BigInt(live) * 2000n);
						if (finished === "before") {
							end();
							// The relay learns the end before the join.
							await clock.advance(Duration.millis(50));
						}
						const late = join(LONG);
						const groups: bigint[] = [];
						if (finished === "after") void sleep(Duration.millis(50)).then(end);
						for (;;) {
							const next = timeout(STALL, late.recvGroup());
							const group = await clock.drive(finished === "never" ? next.catch(() => undefined) : next);
							if (!group) break;
							groups.push(group.start);
						}
						late.close();
						expect(groups.sort((a, b) => Number(a - b))).toEqual([...GROUPS, ...produced]);
					} finally {
						early.close();
						close();
					}
				});
			}
		}
	}

	// A group the publisher lost is passed over, not waited for.
	for (const lost of [GROUPS[0], GROUPS[3]]) {
		test(`a live join over ${sessions} sessions ends past lost group ${lost}`, async () => {
			const groups = await read(manual(), { sessions, finished: true, lost, max: LONG });
			expect(groups).toEqual(GROUPS.filter((group) => group !== lost));
		});
	}
}
