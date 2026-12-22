// A publisher accounts for every group start, and a reader learns the same groups and gaps
// whether it reads the publisher directly, through a cold relay copy, or through a copy a
// latest-group reader warmed first. Mirrors the Rust
// `rs/moq-net/tests/integration/publisher_accounting.rs`, case for case, except that the JS cache
// evicts only by idle time: its expiry cases stand in for the Rust byte-budget ones.
//
// Each case runs a publisher script and reads the track from the oldest key with an ordered and
// an arrival reader, at zero, one, and two relay hops, warmed or not, and every read must match
// the case's expected items.
import { expect, test } from "bun:test";
import { Duration, Elapsed, timeout } from "@moq/clock";
import type { Consumer as BroadcastConsumer } from "./broadcast.ts";
import * as cache from "./cache.ts";
import { useManualClock } from "./clock.test-util.ts";
import { accept as acceptSession, connect as connectSession } from "./connection/index.ts";
import { defined } from "./defined.test-util.ts";
import { NotFound, StreamCode, StreamError } from "./error.ts";
import { hooks } from "./internal.ts";
import * as Lite from "./lite/index.ts";
import { createMockTransportPair } from "./mock.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { everyRange, withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import type { Finished, Item, Producer, Requests, Subscription } from "./track.ts";
import { wireOf } from "./wire.ts";

const manual = useManualClock();

const TIMEOUT = Duration.millis(10_000);
// Long enough for every reader to park on whatever it still waits for, past a relay's arrival
// grace (one second), so a pending key is not merely still within it.
const SETTLE = Duration.millis(3_000);
const HOUR = Duration.millis(3_600_000);

const url = new URL("https://localhost:4443/test");
const path = Path.from("agent");

// What a publisher does: before any reader looks, then once the readers parked.
type Step =
	// Create a group through the publisher's held `Requests` handle, below the head or not.
	| { create: number }
	| { append: number }
	// Drop `[start, end)` as not found through the publisher's held `Requests` handle.
	| { dropGroups: [number, number] }
	// Close the `Requests` handle `create` holds, the last one in cases with no handler.
	| "release"
	| "finish"
	// Close the finished producer, so the track closes cleanly.
	| "close"
	// Keep a `Requests` handle that names every fill's groups dropped.
	| "drop"
	// Keep a `Requests` handle that refuses every fill for now, recording nothing.
	| "refuse"
	// Keep a `Requests` handle that lets every fill go unanswered.
	| "ignore"
	// Wait out the pool's idle window and the sweep trailing it, so the cache keeps only the live edge.
	| "expire"
	// Have a reader ask for `[start, end)` alone and learn that it is not found.
	| { ask: [number, number] };

type Case = {
	name: string;
	// The publisher's pool idle window, so a short one evicts once an `expire` step passes it.
	expiry?: Duration;
	// The time both readers start from, or the oldest key.
	time?: number;
	until?: number;
	before: Step[];
	after: Step[];
	// Everything the ordered reader reads before `after` runs.
	early: string[];
	// Everything the ordered reader reads, ending with `end`.
	ordered: string[];
	// A live join with its own budget instead of reading every group, widened before `after`.
	join?: Join;
};

// A live join from the oldest group whose readers widen its budget once `early` is read.
type Join = {
	max: Duration;
	widened: Duration;
	// Everything the arrival reader reads: the groups the widened budget still reaches, which the
	// ordered reader already passed as old.
	arrived: string[];
};

function joining(max: Duration): Subscription {
	return everyRange({ ranges: [{ start: { live: { min: null, max } } }] }, { order: "ascending" });
}

class Publisher {
	producer?: Producer;
	finished?: Finished;
	writer?: Requests;
	handlers: Requests[] = [];

	#clock: ReturnType<typeof manual>;
	#expiry: Duration;

	constructor(producer: Producer, clock: ReturnType<typeof manual>, expiry: Duration) {
		this.producer = producer;
		this.#clock = clock;
		this.#expiry = expiry;
	}

	async #ask(start: number, end: number): Promise<void> {
		const range = { start: BigInt(start), end: BigInt(end - 1) };
		const reader = defined(this.producer)
			.subscribe(everyRange(withMax({ ranges: [range], delay: { max: HOUR } }), { order: "ascending" }))
			.ordered();
		try {
			const item = await this.#clock.drive(timeout(TIMEOUT, reader.nextItem()));
			expect(item ? describe(item) : "end").toBe(`gap ${start}..${end} not found`);
		} finally {
			reader.close();
		}
	}

	async run(steps: Step[]): Promise<void> {
		for (const step of steps) {
			if (step === "expire") await this.#clock.advance(this.#expiry.mul(2).add(Duration.millis(2_000)));
			else if (typeof step === "object" && "ask" in step) await this.#ask(...step.ask);
			else if (typeof step === "object" && "create" in step) {
				this.writer ??= (this.producer ?? defined(this.finished)).requests();
				this.writer.createGroup(frame(step.create)).finish();
			} else if (typeof step === "object" && "dropGroups" in step) {
				this.writer ??= (this.producer ?? defined(this.finished)).requests();
				const [start, end] = step.dropGroups;
				this.writer.dropGroups(BigInt(start), BigInt(end));
			} else if (typeof step === "object") {
				defined(this.producer).appendGroup(frame(step.append)).finish();
			} else if (step === "release") {
				this.writer?.close();
				this.writer = undefined;
			} else if (step === "finish") {
				this.finished = defined(this.producer).finish();
				this.producer = undefined;
			} else if (step === "close") {
				defined(this.finished).close();
			} else {
				const requests = defined(this.producer).requests();
				this.handlers.push(requests);
				void (async () => {
					for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
						if (step === "drop") fill.dropGroups(fill.start, fill.end);
						else if (step === "refuse") fill.refuseGroups(fill.start, fill.end, new NotFound("group"));
						fill.close();
					}
				})();
			}
		}
	}

	close(): void {
		this.writer?.close();
		for (const handler of this.handlers) handler.close();
		(this.producer ?? this.finished)?.close();
	}
}

function frame(key: number) {
	return { payload: new Uint8Array(64), timestamp: Timestamp.fromMillis(key) };
}

function describe(item: Item): string {
	if (item.kind === "group") {
		item.group.close();
		return `group ${item.group.start}`;
	}
	const code = item.error instanceof StreamError ? item.error.code : undefined;
	const error = code === StreamCode.NotFound ? "not found" : code === StreamCode.Old ? "old" : item.error.message;
	return `gap ${item.start}..${item.end} ${error}`;
}

// Coalesce adjacent gaps of the same kind, which a relay may split differently.
function coalesce(items: string[]): string[] {
	const out: string[] = [];
	for (const item of items) {
		const last = parseGap(out.at(-1));
		const next = parseGap(item);
		if (last && next && last.end === next.start && last.kind === next.kind) {
			out[out.length - 1] = `gap ${last.start}..${next.end} ${last.kind}`;
			continue;
		}
		out.push(item);
	}
	return out;
}

function parseGap(item: string | undefined) {
	const match = item?.match(/^gap (\d+)\.\.(\d+) (.*)$/);
	return match ? { start: match[1], end: match[2], kind: match[3] } : undefined;
}

function oldest({ time, until, join }: Case): Subscription {
	if (join) return joining(join.max);
	const range = { start: BigInt(time ?? 0), end: until === undefined ? undefined : BigInt(until) };
	return everyRange(withMax({ ranges: [range], delay: { max: HOUR } }), { order: "ascending" });
}

// A lite-07 session pulling from `origin`, and the broadcast it receives.
async function copyOf(origin: OriginProducer, cleanup: (() => void)[]): Promise<() => BroadcastConsumer> {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const [client, server] = await Promise.all([
		connectSession({ url, transport: pair.client }),
		acceptSession({ transport: pair.server, url, publish: origin.consume() }),
	]);
	cleanup.push(
		() => client.abort(),
		() => server.abort(),
	);
	return () => {
		const broadcast = wireOf(client).consume(path);
		cleanup.push(() => broadcast.close());
		return broadcast;
	};
}

// An origin advertising the broadcast for the next hop and serving each request from `serve`, as
// a relay does: a session never announces a received broadcast to another.
function relay(serve: () => BroadcastConsumer, cleanup: (() => void)[]): OriginProducer {
	const published = new OriginProducer();
	const claim = published.claim(path);
	void (async () => {
		for await (const request of claim.requested()) request.serve(serve());
	})();
	cleanup.push(
		() => claim.close(),
		() => published.close(),
	);
	return published;
}

// The ordered reads before and after `after`, and the arrival reader's groups.
async function read(c: Case, links: number, warm: boolean): Promise<[string[], string[], string[]]> {
	const clock = manual();
	const cleanup: (() => void)[] = [];
	const origin = new OriginProducer();
	const route = origin.route(path);
	const producer = defined(route.broadcast.createTrack("text", { timescale: Timescale.MILLI, maxAge: HOUR }));
	hooks.poolTrack(producer, new cache.Pool({ expiry: c.expiry ?? cache.DEFAULT_EXPIRY }));
	const expiry = c.expiry ?? cache.DEFAULT_EXPIRY;
	const source = new Publisher(producer, clock, expiry);
	try {
		await source.run(c.before);

		let broadcast: BroadcastConsumer;
		if (links === 0) {
			const request = origin.consume().request(path);
			cleanup.push(() => request.close());
			await clock.advance(Duration.millis(1));
			broadcast = defined(request.active.peek());
		} else {
			let consume = await copyOf(origin, cleanup);
			for (let hop = 1; hop < links; hop++) consume = await copyOf(relay(consume, cleanup), cleanup);
			broadcast = consume();
		}

		if (warm) {
			const latest = broadcast.track("text").subscribe().ordered();
			cleanup.push(() => latest.close());
			const first = await clock.drive(timeout(TIMEOUT, latest.nextItem()));
			expect(first?.kind, `${c.name}: warm read`).toBe("group");
			if (first?.kind === "group") first.group.close();
		}

		const items: string[] = [];
		const ordered = broadcast.track("text").subscribe(oldest(c)).ordered();
		cleanup.push(() => ordered.close());
		const orderedTask = (async () => {
			for (;;) {
				let item: string;
				try {
					const next = await ordered.nextItem();
					item = next ? describe(next) : "end";
				} catch (err) {
					item = `error ${err}`;
				}
				items.push(item);
				if (!item.startsWith("group") && !item.startsWith("gap")) return;
			}
		})();
		const arrivals: string[] = [];
		const arrival = broadcast.track("text").subscribe(oldest(c));
		cleanup.push(() => arrival.close());
		const arrivalTask = (async () => {
			for (;;) {
				let item: string;
				try {
					const group = await arrival.recvGroup();
					group?.close();
					item = group ? `group ${group.start}` : "end";
				} catch (err) {
					item = `error ${err}`;
				}
				arrivals.push(item);
				if (!item.startsWith("group")) return;
			}
		})();

		await clock.advance(SETTLE);
		const early = [...items];
		if (c.join) {
			for (const reader of [ordered, arrival]) reader.update(joining(c.join.widened));
			await clock.advance(SETTLE);
		}
		await source.run(c.after);
		try {
			await clock.drive(timeout(TIMEOUT, Promise.all([orderedTask, arrivalTask])));
		} catch (err) {
			if (!(err instanceof Elapsed)) throw err;
			items.push("hang");
			arrivals.push("hang");
		}
		return [coalesce(early), coalesce([...items]), [...arrivals].sort()];
	} finally {
		source.close();
		for (const close of cleanup.reverse()) close();
		route.broadcast.close();
		origin.close();
	}
}

async function check(c: Case): Promise<void> {
	const wrong: string[] = [];
	const wantArrived = (c.join?.arrived ?? c.ordered)
		.filter((item) => item.startsWith("group") || item === "end")
		.sort();
	for (const links of [0, 1, 2]) {
		for (const warm of [false, true]) {
			const [early, ordered, arrived] = await read(c, links, warm);
			const same = (a: string[], b: string[]) => JSON.stringify(a) === JSON.stringify(b);
			if (!same(early, c.early) || !same(ordered, c.ordered) || !same(arrived, wantArrived)) {
				wrong.push(
					`${links} links, warm ${warm}: early ${JSON.stringify(early)}, ordered ${JSON.stringify(ordered)}, arrived ${JSON.stringify(arrived)}`,
				);
			}
		}
	}
	expect(wrong, `${c.name}: want early ${JSON.stringify(c.early)}, ordered ${JSON.stringify(c.ordered)}`).toEqual([]);
}

function fillDrops(drops: number, joined: boolean): Case {
	const starts = Array.from({ length: drops }, (_, n) => 3 * (n + 1));
	const gaps = joined
		? [`gap 3..${3 * drops + 1} not found`]
		: starts.map((start) => `gap ${start}..${start + 1} not found`);
	// The append takes the live edge from the created group, which is idle long enough to expire.
	const early = [...gaps, "gap 1000..1001 not found", "group 2000"];
	return {
		name: `${drops} separate fill drops`,
		expiry: Duration.millis(60_000),
		before: [
			{ create: 1000 },
			"drop",
			...starts.map((start): Step => ({ ask: [start, start + 1] })),
			"expire",
			{ append: 2000 },
		],
		after: ["finish"],
		early,
		ordered: [...early, "end"],
	};
}

const cases: Case[] = [
	// A finished track whose only group was created far above 0, once no `Requests` handle could
	// create the keys below it: they are skipped, so no reader waits on or reports them.
	{
		name: "created first",
		before: [{ create: 1000 }, "release", "finish"],
		after: [],
		early: ["group 1000", "end"],
		ordered: ["group 1000", "end"],
	},
	// An append after a created group says the producer will not go back, from 0: skipped keys
	// are no gap.
	{
		name: "created then appended",
		before: [{ create: 5 }, { append: 7 }],
		after: ["finish"],
		early: ["group 5", "group 7"],
		ordered: ["group 5", "group 7", "end"],
	},
	// Groups created out of order leave the keys between them owed while the `Requests` handle that
	// may still create them lives; closing it skips them.
	{
		name: "out of order",
		before: [{ create: 2 }, { create: 5 }],
		after: [{ create: 4 }, "release", "finish"],
		early: [],
		ordered: ["group 2", "group 4", "group 5", "end"],
	},
	// A track that finished while its keys below a created group were still owed: the handle closing
	// skips them, as it would before the finish, since no writer is left to create them.
	{
		name: "released after finish",
		before: [{ create: 2 }, { create: 5 }],
		after: [{ create: 4 }, "finish", "release"],
		early: [],
		ordered: ["group 2", "group 4", "group 5", "end"],
	},
	// A publisher dropping what it no longer has below its first append, as a stats track re-held
	// under a name an earlier hold used does: the drop is a not-found gap on every path, and the
	// append skips only from its end.
	{
		name: "drop before first append",
		before: [{ dropGroups: [0, 10] }, { append: 12 }, { append: 13 }],
		after: ["finish"],
		early: ["gap 0..10 not found", "group 12", "group 13"],
		ordered: ["gap 0..10 not found", "group 12", "group 13", "end"],
	},
	// A drop between appends: the next append skips only past it.
	{
		name: "drop between appends",
		before: [{ append: 1 }, { dropGroups: [2, 5] }, { append: 7 }],
		after: ["finish"],
		early: ["group 1", "gap 2..5 not found", "group 7"],
		ordered: ["group 1", "gap 2..5 not found", "group 7", "end"],
	},
	// An append keeps a drop its `Requests` handle gave below it, rather than skipping over it.
	{
		name: "append keeps a drop",
		before: [{ dropGroups: [2, 4] }, { append: 6 }],
		after: ["release", "finish"],
		early: ["gap 2..4 not found", "group 6"],
		ordered: ["gap 2..4 not found", "group 6", "end"],
	},
	// Separate fill drops the pool forgot stay not found once an append passes them, while the keys
	// between them, which no reader asked for, are skipped. A track keeps 64 such drops: one more
	// joins them all into a single span, whose keys are all not found.
	fillDrops(2, false),
	fillDrops(64, false),
	fillDrops(65, true),
	// A fill handler dropping every key is what a reader learns of each missed key.
	{
		name: "dropping handler",
		before: ["drop", { create: 3 }, { create: 5 }],
		after: ["finish"],
		early: ["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5"],
		ordered: ["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5", "end"],
	},
	// A fill handler refusing every key for now is a gap for the reader that asked, and never holds
	// its read.
	{
		name: "refusing handler",
		before: ["refuse", { create: 3 }, { create: 5 }],
		after: ["finish"],
		early: ["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5"],
		ordered: ["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5", "end"],
	},
	// A fill handler letting every fill go unanswered names its keys dropped.
	{
		name: "unanswering handler",
		before: ["ignore", { create: 3 }, { create: 5 }],
		after: ["finish"],
		early: ["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5"],
		ordered: ["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5", "end"],
	},
	// A range from before the first group of a finished track.
	{
		name: "before every group",
		before: [{ append: 10 }, { append: 11 }, "finish"],
		after: [],
		early: ["group 10", "group 11", "end"],
		ordered: ["group 10", "group 11", "end"],
	},
	// Groups the publisher's cache evicted, with no fill handler to bring them back, are gaps at once
	// rather than waited for. The JS cache evicts only by idle time, so a short idle window stands in
	// for the Rust byte budget that holds only the newest group.
	{
		name: "evicted",
		expiry: Duration.millis(1_000),
		before: [{ append: 0 }, { append: 1 }, { append: 2 }, { append: 3 }, { append: 4 }, "expire"],
		after: ["finish"],
		early: ["gap 0..4 not found", "group 4"],
		ordered: ["gap 0..4 not found", "group 4", "end"],
	},
	// Only group 1 expired, with no fill handler to bring it back: a gap on every path. The skips
	// before and after it survive.
	{
		name: "expired",
		expiry: Duration.millis(1_000),
		before: [{ append: 1 }, { append: 3 }, "expire"],
		after: ["finish"],
		early: ["gap 1..2 not found", "group 3"],
		ordered: ["gap 1..2 not found", "group 3", "end"],
	},
	// Groups created through a released `Requests` handle that the pool expired are gaps too: the
	// publisher produced them, so no reader waits on them.
	{
		name: "created then expired",
		expiry: Duration.millis(1_000),
		before: [{ create: 0 }, { create: 1 }, "release", "expire"],
		after: ["finish"],
		early: ["gap 0..1 not found", "group 1"],
		ordered: ["gap 0..1 not found", "group 1", "end"],
	},
	// A track that finished after the pool expired its older groups, before any reader looked: the
	// finish settles the history, which the readers still learn is gone, past the skip the expiry
	// keeps. Closed here too, which the Rust case cannot do: a Rust track whose last handle dropped
	// takes no new subscriber.
	{
		name: "finished after expiry",
		expiry: Duration.millis(1_000),
		before: [{ append: 0 }, { append: 1000 }, "expire", "finish", "close"],
		after: [],
		early: ["gap 0..1 not found", "group 1000", "end"],
		ordered: ["gap 0..1 not found", "group 1000", "end"],
	},
	// A bounded read of a track that finished and closed after the pool expired the group it names:
	// the readers still learn it is gone before the end. Rust finishes without closing, as above.
	{
		name: "bounded read finished after expiry",
		expiry: Duration.millis(1_000),
		until: 0,
		before: [{ append: 0 }, { append: 1 }, "expire", "finish", "close"],
		after: [],
		early: ["gap 0..1 not found", "end"],
		ordered: ["gap 0..1 not found", "end"],
	},
	// Groups created apart through a released `Requests` handle, the lower one expired: the skip the
	// release declared between them outlives it, so only the expired group is gone.
	{
		name: "sparse created then expired",
		expiry: Duration.millis(1_000),
		before: [{ create: 0 }, { create: 2 }, "release", "expire"],
		after: ["finish"],
		early: ["gap 0..1 not found", "group 2"],
		ordered: ["gap 0..1 not found", "group 2", "end"],
	},
	// Groups created in order on an open track, keyed by time, leave the keys between them owed while
	// the `Requests` handle lives; closing it skips them.
	{
		name: "in order",
		before: [{ create: 0 }, { create: 1000 }, { create: 2000 }],
		after: ["release", "finish"],
		early: ["group 0"],
		ordered: ["group 0", "group 1000", "group 2000", "end"],
	},
	// Groups appended on an open track, keyed by time, skip the keys between them at once.
	{
		name: "appended in order",
		before: [{ append: 0 }, { append: 1000 }, { append: 2000 }],
		after: ["finish"],
		early: ["group 0", "group 1000", "group 2000"],
		ordered: ["group 0", "group 1000", "group 2000", "end"],
	},
	// A time start in groups the publisher's pool expired, all but the live edge. The time falls in
	// a skip the expiry keeps, so only the expired group at 3000 is missing.
	{
		name: "time in expired",
		expiry: Duration.millis(1_000),
		time: 2500,
		before: [{ append: 0 }, { append: 1000 }, { append: 2000 }, { append: 3000 }, { append: 4000 }, "expire"],
		after: ["finish"],
		early: ["gap 3000..3001 not found", "group 4000"],
		ordered: ["gap 3000..3001 not found", "group 4000", "end"],
	},
	// A time start inside a recorded drop names only the portion from the time on.
	{
		name: "time in a recorded drop",
		time: 2500,
		before: [{ dropGroups: [0, 3000] }, "release", { append: 4000 }, { append: 5000 }],
		after: ["finish"],
		early: ["gap 2500..3000 not found", "group 4000", "group 5000"],
		ordered: ["gap 2500..3000 not found", "group 4000", "group 5000", "end"],
	},
	// A time start before the first group held names the drops recorded between them.
	{
		name: "time before a recorded drop",
		time: 2500,
		before: [{ dropGroups: [3000, 3500] }, "release", { append: 4000 }, { append: 5000 }],
		after: ["finish"],
		early: ["gap 3000..3500 not found", "group 4000", "group 5000"],
		ordered: ["gap 3000..3500 not found", "group 4000", "group 5000", "end"],
	},
	// A time start inside a held group starts at that group, past a drop recorded above it.
	{
		name: "time in a group below a recorded drop",
		time: 2500,
		before: [{ dropGroups: [0, 3000] }, "release", { append: 2000 }, { append: 4000 }],
		after: ["finish"],
		early: ["group 2000", "gap 2001..3000 not found", "group 4000"],
		ordered: ["group 2000", "gap 2001..3000 not found", "group 4000", "end"],
	},
	// A bounded range can be answered wholly by drops, with no group reaching the copy.
	{
		name: "bounded time in a recorded drop",
		time: 2500,
		until: 2900,
		before: [{ dropGroups: [0, 3000] }, "release", { append: 4000 }, { append: 5000 }, "finish"],
		after: [],
		early: ["gap 2500..2901 not found", "end"],
		ordered: ["gap 2500..2901 not found", "end"],
	},
	// A live join reaching back past every group skips none: the groups its max already expired are
	// old gaps on every path, and once the readers widen the max, the arrival reader gets those the
	// wider budget reaches.
	{
		name: "join past expired groups",
		before: [{ append: 0 }, { append: 1000 }, { append: 2000 }, { append: 3000 }, { append: 4000 }],
		after: ["finish"],
		early: ["gap 0..1 old", "gap 1000..1001 old", "group 2000", "group 3000", "group 4000"],
		ordered: ["gap 0..1 old", "gap 1000..1001 old", "group 2000", "group 3000", "group 4000", "end"],
		join: {
			max: Duration.millis(1500),
			widened: Duration.millis(3500),
			arrived: ["group 0", "group 1000", "group 2000", "group 3000", "group 4000", "end"],
		},
	},
	{
		name: "stale expired",
		expiry: Duration.millis(1_000),
		before: [{ append: 0 }, { append: 1000 }, "expire"],
		after: ["finish"],
		early: ["group 1000"],
		ordered: ["group 1000", "end"],
		join: {
			max: Duration.millis(500),
			widened: Duration.millis(500),
			arrived: ["group 1000", "end"],
		},
	},
	{
		name: "fresh expired",
		expiry: Duration.millis(1_000),
		before: [{ append: 0 }, { append: 1000 }, "expire"],
		after: ["finish"],
		early: ["group 1000"],
		ordered: ["group 1000", "end"],
		join: {
			max: HOUR,
			widened: HOUR,
			arrived: ["group 1000", "end"],
		},
	},
	// A time start before every group starts at the first group.
	{
		name: "time before every group",
		time: 5,
		before: [{ append: 10 }, { append: 11 }],
		after: ["finish"],
		early: ["group 10", "group 11"],
		ordered: ["group 10", "group 11", "end"],
	},
];

for (const c of cases) {
	test(`publisher accounting: ${c.name}`, async () => {
		await check(c);
	});
}

// A track that finished and closed before the pool expired its only group: a late read through any
// path still learns the group is gone before the end. Cold only: no group is left to warm a copy
// with. No Rust counterpart: an open Rust track keeps its newest group, and a closed one takes no
// new subscriber.
test.each([0, 1, 2])(
	"publisher accounting: a closed track's last expired group is not found (%i links)",
	async (links) => {
		const c: Case = {
			name: "last group expired after close",
			expiry: Duration.millis(1_000),
			before: [{ append: 0 }, "finish", "close", "expire"],
			after: [],
			early: ["gap 0..1 not found", "end"],
			ordered: ["gap 0..1 not found", "end"],
		};
		expect(await read(c, links, false)).toEqual([c.early, c.ordered, ["end"]]);
	},
);

// No group can warm the copy. The drop must reach every cold reader before the finish.
test.each([0, 1, 2])("publisher accounting: drops alone place an open subscription (%i links)", async (links) => {
	const c: Case = {
		name: "drop without a group",
		before: [{ dropGroups: [0, 2] }],
		after: ["finish"],
		early: ["gap 0..2 not found"],
		ordered: ["gap 0..2 not found", "end"],
	};
	expect(await read(c, links, false)).toEqual([c.early, c.ordered, ["end"]]);
});

// A fill handler drops the history below an open track's first drop: the reader learns the gap
// below it before any group or end, whether the drop came before the read started or after.
test.each([0, 1, 2])("publisher accounting: a dropping handler fills below an open drop (%i links)", async (links) => {
	const c: Case = {
		name: "drop above dropped history",
		before: [{ dropGroups: [1, 2] }, "drop"],
		after: ["finish"],
		early: ["gap 0..2 not found"],
		ordered: ["gap 0..2 not found", "end"],
	};
	expect(await read(c, links, false)).toEqual([c.early, c.ordered, ["end"]]);
});

// The same drop made once the reader already waits, with no finish: the gap still reaches it.
test.each([0, 1, 2])("publisher accounting: a later open drop fills below it (%i links)", async (links) => {
	const c: Case = {
		name: "later drop above dropped history",
		before: ["drop"],
		after: [{ dropGroups: [1, 2] }],
		early: [],
		ordered: ["gap 0..2 not found", "hang"],
	};
	expect(await read(c, links, false)).toEqual([c.early, c.ordered, ["hang"]]);
});

// The same drop with its handle released and no fill handler: nobody answers key 0, so a bounded
// read through it waits for the append that produces it rather than ending past it.
test("publisher accounting: a released open drop leaves the keys below it owed", async () => {
	const c: Case = {
		name: "released drop above owed history",
		until: 0,
		before: [{ dropGroups: [1, 2] }, "release"],
		after: [{ append: 0 }],
		early: [],
		ordered: ["group 0", "end"],
	};
	expect(await read(c, 0, false)).toEqual([c.early, c.ordered, ["end", "group 0"]]);
});

// A gap forgotten when the last `Requests` handle closes stays not found after a later append.
test.each([0, 1, 2])("publisher accounting: forgotten gap stays not found after append (%i links)", async (links) => {
	const c: Case = {
		name: "forgotten gap after append",
		before: [{ create: 0 }, { create: 2 }, "release", "expire"],
		after: [{ append: 3 }, "finish"],
		early: ["gap 0..1 not found", "group 2"],
		ordered: ["gap 0..1 not found", "group 2", "group 3", "end"],
	};
	expect(await read(c, links, false)).toEqual([c.early, c.ordered, ["end", "group 2", "group 3"]]);
});

// A long-lived publisher whose newest group was created rather than appended, dropping one
// scattered fill miss per reader and letting the pool expire each drop: the forgotten drops stay in
// its bounded fill-drop records, so its settled state does not grow with the misses.
test("publisher accounting: scattered fill drops a pool forgets keep bounded state", async () => {
	const clock = manual();
	const origin = new OriginProducer();
	const route = origin.route(path);
	const producer = defined(route.broadcast.createTrack("text", { timescale: Timescale.MILLI, maxAge: HOUR }));
	const expiry = Duration.millis(1_000);
	hooks.poolTrack(producer, new cache.Pool({ expiry }));
	const source = new Publisher(producer, clock, expiry);
	try {
		await source.run([{ create: 100_000 }, "drop"]);
		for (let n = 0; n < 80; n++) {
			await source.run([{ ask: [2 * n, 2 * n + 1] }, "expire"]);
		}
		expect(hooks.producedRuns(producer)).toBeLessThanOrEqual(2);
		expect(hooks.fillDropRuns(producer)).toBeLessThanOrEqual(64);
	} finally {
		source.close();
		route.broadcast.close();
		origin.close();
	}
});

// A publisher whose newest group was created rather than appended drops a reader's fill miss, then
// releases every `Requests` handle and lets the pool expire the drop: no handler is left to create
// the key, so a fresh bounded read of it still learns it is gone before ending.
test("publisher accounting: a released fill drop the pool forgot is still not found", async () => {
	const clock = manual();
	const origin = new OriginProducer();
	const route = origin.route(path);
	const producer = defined(route.broadcast.createTrack("text", { timescale: Timescale.MILLI, maxAge: HOUR }));
	const expiry = Duration.millis(1_000);
	hooks.poolTrack(producer, new cache.Pool({ expiry }));
	const source = new Publisher(producer, clock, expiry);
	const readKey0 = async (): Promise<string[]> => {
		const reader = producer
			.subscribe(
				everyRange(withMax({ ranges: [{ start: 0n, end: 0n }], delay: { max: HOUR } }), { order: "ascending" }),
			)
			.ordered();
		const items: string[] = [];
		try {
			for (;;) {
				const item = await clock.drive(timeout(TIMEOUT, reader.nextItem()));
				items.push(item ? describe(item) : "end");
				if (!item) return items;
			}
		} finally {
			reader.close();
		}
	};
	try {
		await source.run([{ create: 1 }, "drop"]);
		expect(await readKey0()).toEqual(["gap 0..1 not found", "end"]);
		for (const handler of source.handlers.splice(0)) handler.close();
		await source.run(["release", "expire"]);
		expect(await readKey0()).toEqual(["gap 0..1 not found", "end"]);
	} finally {
		source.close();
		route.broadcast.close();
		origin.close();
	}
});
