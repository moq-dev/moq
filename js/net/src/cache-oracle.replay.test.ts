// Replay cache_oracle/{script,world}.rs on the viewer side of lite-07. One publisher over
// one or two links replaces the relay chain: hop and capacity affect only relay caches.
import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { Duration, sleep } from "@moq/clock";
import { useManualClock } from "./clock.test-util.ts";
import { accept, connect } from "./connection/index.ts";
import { defined } from "./defined.test-util.ts";
import { StreamCode, StreamError } from "./error.ts";
import type { FillGroups } from "./fill.ts";
import type { Consumer as GroupConsumer, Producer as GroupProducer } from "./group.ts";
import { insertRun, type Run, runGaps } from "./internal.ts";
import * as Lite from "./lite/index.ts";
import { createMockTransportPair, textFrame } from "./mock.ts";
import { Producer } from "./origin.ts";
import * as Path from "./path.ts";
import { Stream } from "./stream.ts";
import { Timescale, Timestamp } from "./time.ts";
import type * as track from "./track.ts";

interface Case {
	pace: "Quiet" | { Racing: Time };
	latency: Time;
	max_age: Time | null;
	twin: boolean;
	history: boolean;
	steps: Step[];
}

type Point = { group: number; past: number };
type End = "Open" | "Whole" | "Reaching" | "Closed" | "Aborted" | "Skipped";
type Tune = { priority: number; ascending: boolean; max_age: Time | null; widen: boolean };
type Time = { secs: number; nanos: number };
type Read =
	| { Fetch: { at: Point; priority: number } }
	| { Range: { start: Point | null; end: Point; tune: Tune } }
	| { Live: { behind: Time | null; history: Point | null; tune: Tune } };
type Step =
	| { Append: { frames: number; size: number; end: End; hole: "Skipped" | "Dropped" } }
	| { Insert: { at: number; end: End } }
	| { Write: { group: number; size: number } }
	| { End: { group: number; end: End } }
	| "Finish"
	| "Vanish"
	| { Read: { hop: number; read: Read } }
	| { Update: { read: number; tune: Tune } }
	| { Cancel: { read: number } }
	| { Evict: { hop: number } }
	| "Drain";

const manual = useManualClock();
const path = Path.from("live");
const url = new URL("https://localhost/test");
const quiet = Duration.secs(2);

function duration(time: Time): Duration {
	return Duration.nanos(time.secs * 1e9 + time.nanos);
}

function age(time: Time | null) {
	return time && duration(time);
}

function pick<T>(items: T[], selector: number): T | undefined {
	return items[selector % items.length];
}

async function link(from: Producer, to: Producer, latency: Duration, cost: bigint) {
	const pair = createMockTransportPair(Lite.ALPN_07, { latency });
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client, consume: to, cost }),
		accept({ url, transport: pair.server, publish: from.consume() }),
	]);
	return {
		async drain() {
			const stream = await Stream.open(pair.server, { version: Lite.Version.DRAFT_07 });
			await stream.writer.u53(Lite.StreamId.Goaway);
			await new Lite.Goaway("").encode(stream.writer, Lite.Version.DRAFT_07);
			await client.draining;
		},
		close() {
			client.abort();
			server.abort();
		},
	};
}

interface Published {
	start: bigint;
	/** When it was created. */
	at: bigint;
	frames: { time: bigint; size: number }[];
	writer: GroupProducer;
	end: End;
	reach?: bigint;
}

function payload(start: bigint, index: number, size: number) {
	return `${start}/${index}`.padEnd(size);
}

function last(group: Published) {
	return defined(group.frames.at(-1)).time;
}

function min(a: bigint, b: bigint) {
	return a < b ? a : b;
}

class Publisher {
	groups: Published[] = [];
	skips: Run[] = [];
	holes: Run[] = [];
	finished = false;
	vanished = false;
	fills = new Set<FillGroups>();

	readonly source: track.Producer;
	readonly maxAge: Duration | null;
	readonly #clock: () => Duration;
	constructor(source: track.Producer, maxAge: Duration | null, clock: () => Duration) {
		this.source = source;
		this.maxAge = maxAge;
		this.#clock = clock;
	}

	/** Milliseconds into the script. */
	get now() {
		return BigInt(Math.floor(this.#clock().asMillis()));
	}

	get newest() {
		return this.groups.at(-1)?.start;
	}

	point({ group, past }: Point) {
		return (pick(this.groups, group)?.start ?? 0n) + BigInt(past);
	}

	open() {
		return this.groups.filter((g) => g.end === "Open");
	}

	// Whether `group` is `budget` past its successor by now, as in check::Report::old_at but for the
	// largest group an upstream reported, which nothing here records.
	old(group: Published, budget: Duration) {
		const live = this.groups.filter((g) => g.end !== "Aborted" && g.end !== "Skipped");
		const above = live.filter((g) => g.start > group.start);
		if (!above.length) return false;
		const wall = Number(this.now - above.map((g) => g.at).reduce(min));
		const newest = Math.max(...live.map((g) => Number(last(g))));
		const media = newest - Number(group.reach ?? above.map((g) => g.start).reduce(min));
		return Math.max(wall, media) >= budget.asMillis();
	}

	// As in world::lookup, history answers only keys already passed, after 20 ms.
	async lookup(fill: FillGroups) {
		await sleep(Duration.millis(20));
		this.fills.add(fill);
		this.answer();
	}

	answer() {
		for (const fill of this.fills) {
			if (this.newest !== undefined && this.newest >= fill.start)
				fill.dropGroups(fill.start, min(fill.end, this.newest + 1n));
			if (fill.wanted() === undefined || this.finished || this.vanished) {
				this.fills.delete(fill);
				fill.close();
			}
		}
	}

	write(group: Published, size: number) {
		const above = this.groups.find((g) => g.start > group.start);
		const time = min(last(group) + 1n, above ? above.start - 1n : last(group) + 1n);
		group.writer.writeFrame(
			textFrame(payload(group.start, group.frames.length, size), Timestamp.fromMillis(Number(time))),
		);
		group.frames.push({ time, size });
	}

	end(group: Published, end: End) {
		group.end = end;
		switch (end) {
			case "Whole":
			case "Reaching": {
				const past = last(group) + 1n;
				const reach = end === "Reaching" && this.now > past ? this.now : past;
				group.reach = min(reach, this.groups.find((g) => g.start > group.start)?.start ?? reach);
				group.writer.finishAt(group.reach);
				insertRun(this.skips, group.start + 1n, group.reach);
				break;
			}
			case "Closed":
				group.writer.finish();
				break;
			case "Aborted":
				group.writer.abort();
				break;
			case "Skipped":
				group.writer.skip();
				insertRun(this.skips, group.start, group.start + 1n);
				break;
			case "Open":
				break;
			default:
				throw new Error(`unknown ending ${end satisfies never}`);
		}
	}

	publish(
		step: Exclude<
			Step,
			"Drain" | { Read: unknown } | { Update: unknown } | { Cancel: unknown } | { Evict: unknown }
		>,
	) {
		if (this.vanished) return;
		if (step === "Finish") {
			if (!this.finished) this.source.finish();
			this.finished = true;
		} else if (step === "Vanish") {
			for (const group of this.open()) this.end(group, "Aborted");
			this.source.close();
			this.vanished = true;
		} else if ("End" in step) {
			const group = pick(this.open(), step.End.group);
			if (group) this.end(group, step.End.end);
		} else if ("Write" in step) {
			const group = pick(this.open(), step.Write.group);
			if (group) this.write(group, step.Write.size);
		} else if ("Append" in step || "Insert" in step) {
			if (this.finished) return;
			const requests = this.source.requests();
			try {
				let start: bigint;
				if ("Append" in step) {
					const prev = this.groups.at(-1);
					const floor = prev ? (prev.reach ?? last(prev)) + 1n : 0n;
					const from = prev ? prev.start + 1n : 0n;
					start = this.now > floor ? this.now : floor;
					if (step.Append.hole === "Dropped" && floor < start) {
						requests.dropGroups(floor, start);
						this.holes.push({ start: floor, end: start });
						insertRun(this.skips, from, floor);
					} else insertRun(this.skips, from, start);
				} else {
					if (!this.holes.length) return;
					const [hole] = this.holes.splice(step.Insert.at % this.holes.length, 1);
					start = (hole.start + hole.end) / 2n;
					const below = this.groups.findLast((g) => g.start < start);
					if (below && ((below.reach ?? last(below)) > start || last(below) === start)) return;
				}
				const { frames, size, end } = "Append" in step ? step.Append : { ...step.Insert, frames: 1, size: 16 };
				const first = textFrame(payload(start, 0, size), Timestamp.fromMillis(Number(start)));
				const writer = "Append" in step ? this.source.appendGroup(first) : requests.createGroup(first);
				const group: Published = { start, at: this.now, frames: [{ time: start, size }], writer, end: "Open" };
				this.groups.push(group);
				this.groups.sort((a, b) => Number(a.start - b.start));
				for (let i = 1; i < frames; i++) this.write(group, size);
				this.end(group, end);
			} finally {
				requests.close();
			}
		} else throw new Error(`unknown step ${JSON.stringify(step satisfies never)}`);
		this.answer();
	}
}

function tune(ranges: track.Range[], options: Tune) {
	for (const range of ranges) {
		range.priority = options.priority;
		range.order = options.ascending ? "ascending" : "descending";
		if (typeof range.start === "object") range.start.live.max = age(options.max_age);
	}
}

// What a reader uses of a track and of a read of it in order.
type Reading = Pick<track.Ordered, "nextItem" | "floor" | "tryNextSkip" | "update" | "close">;
interface Video extends Pick<track.Consumer, "fetchGroup"> {
	subscribe(options: track.Subscription): { ordered(): Reading };
}

class Reader {
	source: Publisher;
	read: Read;
	ranges: track.Range[] = [];
	sub?: Reading;
	fetch?: bigint;
	cancel = new AbortController();
	cursor = 0n;
	gaps: Run[] = [];
	reportedSkips: Run[] = [];
	seen = new Map<bigint, GroupConsumer>();
	complete = new Set<bigint>();
	// Given up for good, as this read's own max age had truly run out on them by then. Lifting it
	// since asks for no group again that was handed out, nor one below a gap told in order.
	outlived = new Set<bigint>();
	done = false;
	readError?: unknown;
	frameError?: unknown;
	floor?: bigint;
	joined?: bigint;

	constructor(source: Publisher, video: Video, read: Read) {
		this.source = source;
		this.read = read;
		this.joined = source.newest;
		if ("Fetch" in read) {
			const key = source.point(read.Fetch.at);
			this.fetch = key;
			void video.fetchGroup(key, { priority: read.Fetch.priority, signal: this.cancel.signal }).then(
				(group) => {
					this.receive(group);
					this.done = true;
				},
				(error) => {
					this.readError = error;
					this.done = true;
				},
			);
			return;
		}
		if ("Range" in read) {
			const { start, end, tune: options } = read.Range;
			const until = source.point(end);
			this.ranges.push({ start: start ? min(source.point(start), until) : undefined, end: until });
			tune(this.ranges, options);
		} else {
			const { behind, history, tune: options } = read.Live;
			this.ranges.push({ start: { live: { min: age(behind), max: age(options.max_age) } } });
			if (history) this.ranges.push({ start: source.point(history) });
			tune(this.ranges, options);
		}
		this.sub = video.subscribe({ ranges: this.ranges }).ordered();
		void this.readSubscription(this.sub);
	}

	update(options: Tune) {
		if (!this.sub || this.done || this.cancel.signal.aborted) return;
		this.ranges = structuredCloneRanges(this.ranges);
		if (options.widen) this.ranges.push({});
		tune(this.ranges, options);
		this.sub.update({ ranges: this.ranges });
	}

	async readSubscription(sub: Reading) {
		for (;;) {
			let item: Awaited<ReturnType<Reading["nextItem"]>>;
			try {
				item = await sub.nextItem();
			} catch (error) {
				this.readError = error;
				return;
			}
			this.drainSkips(sub);
			if (this.cancel.signal.aborted) return;
			this.floor ??= sub.floor();
			if (!item) {
				this.done = true;
				return;
			}
			if (item.kind === "gap") {
				expect(item.start).toBeGreaterThanOrEqual(this.cursor);
				expect(item.end).toBeGreaterThan(item.start);
				this.gaps.push(item);
				for (const group of this.source.groups)
					if (item.start <= group.start && group.start < item.end) this.outlive(group, item.error);
				this.cursor = item.end;
			} else {
				expect(item.group.start).toBeGreaterThanOrEqual(this.cursor);
				this.cursor = item.group.start + 1n;
				this.receive(item.group);
			}
		}
	}

	drainSkips(sub: Reading) {
		for (let skip = sub.tryNextSkip(); skip; skip = sub.tryNextSkip()) {
			expect(runGaps(this.source.skips, skip.start, skip.end)).toEqual([]);
			insertRun(this.reportedSkips, skip.start, skip.end);
		}
	}

	receive(group: GroupConsumer) {
		const key = group.start;
		if (this.fetch !== undefined) expect(key).toBe(this.fetch);
		else expect(this.ranges.some((r) => r.end === undefined || key <= r.end)).toBe(true);
		expect(this.seen.has(key)).toBe(false);
		this.seen.set(key, group);
		const truth = defined(this.source.groups.find((g) => g.start === key));
		void this.frames(group, truth).catch((error) => {
			this.frameError = error;
		});
	}

	async frames(group: GroupConsumer, truth: Published) {
		for (let index = 0; ; index++) {
			let frame: Awaited<ReturnType<GroupConsumer["readFrameIndex"]>>;
			try {
				frame = await group.readFrameIndex();
			} catch (error) {
				if (!this.canLose(truth) && !this.historyLost()) throw error;
				this.outlive(truth, error);
				return;
			}
			if (this.cancel.signal.aborted) return;
			if (!frame) {
				expect(index).toBe(truth.frames.length);
				expect(["Closed", "Whole", "Reaching"]).toContain(truth.end);
				expect(group.end).toBe(truth.reach);
				this.complete.add(group.start);
				return;
			}
			const expected = defined(truth.frames[index]);
			expect(frame.index).toBe(index);
			expect(frame.timestamp.asMillis()).toBe(Number(expected.time));
			expect(new TextDecoder().decode(frame.payload)).toBe(payload(group.start, index, expected.size));
		}
	}

	// Note that `group` was just given up with `error`, if every range that wants it now is a live
	// join whose max age it is past.
	outlive(group: Published, error: unknown) {
		if (!(error instanceof StreamError) || error.code !== StreamCode.Old) return;
		const wanting = this.ranges.filter((range) => range.end === undefined || group.start <= range.end);
		const ages = wanting.map((range) => (typeof range.start === "object" ? range.start.live.max : null));
		const old = ages.every((max) => max !== null && this.source.old(group, max ?? Duration.ZERO));
		if (ages.length && old) this.outlived.add(group.start);
	}

	canLose(group: Published) {
		return (
			this.outlived.has(group.start) ||
			group.end === "Skipped" ||
			group.end === "Aborted" ||
			this.source.vanished ||
			(group.start !== this.source.newest &&
				(this.source.maxAge !== null ||
					this.ranges.some((r) => typeof r.start === "object" && r.start.live.max !== null)))
		);
	}

	check() {
		if (this.readError && !this.hasLostPlacement()) throw this.readError;
		if (this.frameError) throw this.frameError;
		if (this.cancel.signal.aborted) return;
		const source = this.source;
		if (this.sub && !this.readError) this.drainSkips(this.sub);
		if (this.boundedComplete() || source.finished) {
			expect(this.done).toBe(true);
		}
		if (!this.bounded() && !source.finished && !source.vanished && !this.readError) expect(this.done).toBe(false);
		for (const gap of this.gaps) {
			for (const group of source.groups.filter((group) => gap.start <= group.start && group.start < gap.end))
				expect(this.canLose(group), `gap covers live group ${group.start}`).toBe(true);
		}
		for (const group of source.groups) {
			const key = group.start;
			if (!this.asked(group) || this.canLose(group)) continue;
			const accounted = this.seen.has(key) || this.gaps.some((gap) => gap.start <= key && key < gap.end);
			expect(accounted, `owed group ${key}`).toBe(true);
			if (this.seen.has(key) && !this.historyLost())
				expect(this.complete.has(key), `incomplete ${key}`).toBe(true);
		}
	}

	bounded() {
		if ("Fetch" in this.read) return true;
		return this.ranges.every((range) => range.end !== undefined);
	}

	boundedComplete() {
		if (!this.bounded()) return false;
		if ("Fetch" in this.read)
			return this.fetch !== undefined && (this.seen.has(this.fetch) || this.readError !== undefined);
		if (this.ranges.length === 0) return false;
		return this.ranges.every((range) => {
			if (range.end === undefined) return false;
			const start = typeof range.start === "bigint" ? range.start : 0n;
			const end = range.end + 1n;
			const accounted: Run[] = [];
			for (const run of [...this.gaps, ...this.reportedSkips]) insertRun(accounted, run.start, run.end);
			for (const key of this.seen.keys()) insertRun(accounted, key, key + 1n);
			return runGaps(accounted, start, end).length === 0;
		});
	}

	asked(group: Published) {
		const key = group.start;
		if ("Fetch" in this.read) return key === this.fetch;
		if (!this.ranges.some((range) => range.end === undefined || key <= range.end)) return false;
		return this.ranges.some((range) => {
			if (range.end !== undefined && key > range.end) return false;
			if (typeof range.start === "object" && this.joined !== undefined && key < this.joined) return false;
			if (range.start === undefined || typeof range.start === "object") return true;
			if (key >= range.start) return true;
			const group = this.source.groups.findLast((candidate) => candidate.start === key);
			return group !== undefined && (group.reach === undefined || group.reach > range.start);
		});
	}

	hasLostPlacement() {
		if ("Fetch" in this.read) {
			const key = this.fetch;
			if (key === undefined) return false;
			const group = this.source.groups.find((candidate) => candidate.start === key);
			if (!group)
				return (
					this.source.finished ||
					this.source.vanished ||
					(this.source.newest !== undefined && this.source.newest >= key) ||
					this.source.holes.some((hole) => hole.start <= key && key < hole.end) ||
					this.source.skips.some((skip) => skip.start <= key && key < skip.end)
				);
			return this.canLose(group);
		}
		return (
			this.historyLost() ||
			this.source.groups.some(
				(group) => this.asked(group) && (group.end === "Skipped" || group.end === "Aborted"),
			)
		);
	}

	historyLost() {
		if ("Live" in this.read && this.read.Live.history) {
			const point = this.source.point(this.read.Live.history);
			const group = this.source.groups.findLast((candidate) => candidate.start <= point);
			if (group && (group.end === "Skipped" || group.end === "Aborted")) return true;
		}
		return false;
	}

	close() {
		this.cancel.abort();
		this.sub?.close();
		for (const group of this.seen.values()) group.close();
	}
}

function structuredCloneRanges(ranges: track.Range[]) {
	return ranges.map((r) => (typeof r.start === "object" ? { ...r, start: { live: { ...r.start.live } } } : { ...r }));
}

async function replay(input: Case) {
	const clock = manual();
	const node = new Producer();
	const viewer = new Producer();
	const route = node.route(path, { hidden: true });
	const source = defined(
		route.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: age(input.max_age) }),
	);
	let epoch = clock.now();
	const publisher = new Publisher(source, age(input.max_age), () => clock.now().since(epoch));
	const history = input.history ? source.requests() : undefined;
	if (history)
		void (async () => {
			for (let fill = await history.requestedFill(); fill; fill = await history.requestedFill())
				void publisher.lookup(fill);
		})();
	route.announce();
	const latency = duration(input.latency);
	const links = await clock.drive(
		Promise.all((input.twin ? [1n, 5n] : [1n]).map((cost) => link(node, viewer, latency, cost))),
	);
	const request = viewer.request(path);
	const readers: Reader[] = [];
	let draining: Promise<void> | undefined;
	try {
		await clock.advance(quiet);
		const video = defined(request.active.peek()).track("video");
		const gap = input.pace === "Quiet" ? quiet : duration(input.pace.Racing);
		epoch = clock.now();
		for (const step of input.steps) {
			if (step === "Drain") {
				if (input.twin) draining ??= links[0].drain();
			} else if (typeof step === "string") publisher.publish(step);
			else if ("Read" in step) readers.push(new Reader(publisher, video, step.Read.read));
			else if ("Update" in step) pick(readers, step.Update.read)?.update(step.Update.tune);
			else if ("Cancel" in step) pick(readers, step.Cancel.read)?.close();
			else if ("Evict" in step) throw new Error("unclassified relay eviction");
			else publisher.publish(step);
			await clock.advance(gap);
		}
		for (const group of publisher.open()) publisher.end(group, "Whole");
		await clock.advance(quiet.mul(2));
		await draining;
		for (const reader of readers) reader.check();
	} finally {
		for (const reader of readers) reader.close();
		history?.close();
		request.close();
		for (const session of links) session.close();
		source.close();
		route.close();
		node.close();
		viewer.close();
		await clock.advance(Duration.ZERO);
	}
}

const excluded = new Map([
	["miss_under_pending_start", "Evicts a relay under an outstanding start."],
	["pending_start_arrival_evicted", "Flushes two relay caches while groups arrive."],
	["zero_capacity_oldest_range_descending", "Evicts a warm relay before the bounded read."],
]);
const root = new URL("../../../vectors/cache-oracle/cases/", import.meta.url);
const files = readdirSync(root)
	.filter((file) => file.endsWith(".json"))
	.sort();
test("only scripts that explicitly evict a relay cache are excluded", () => {
	expect(files.length).toBeGreaterThan(excluded.size);
	for (const [name, reason] of excluded) {
		expect(files).toContain(`${name}.json`);
		expect(reason.trim()).not.toBe("");
		const input: Case = JSON.parse(readFileSync(new URL(`${name}.json`, root), "utf8"));
		expect(input.steps.some((step) => typeof step === "object" && "Evict" in step)).toBe(true);
	}
});
for (const file of files) {
	const input: Case = JSON.parse(readFileSync(new URL(file, root), "utf8"));
	const name = file.slice(0, -5);
	if (excluded.has(name)) {
		test(name, () => expect(excluded.get(name)?.length).toBeGreaterThan(0));
	} else test(name, () => replay(input));
}

describe("a group its reader outlived", () => {
	const live = (secs: number): Read => ({
		Live: {
			behind: { secs: 0, nanos: 0 },
			history: null,
			tune: { priority: 0, ascending: false, max_age: { secs, nanos: 0 }, widen: false },
		},
	});
	const lift = (widen: boolean): Tune => ({ priority: 0, ascending: false, max_age: null, widen });
	const old = () => new StreamError(StreamCode.Old);

	// Judge a live join that reads group 2000 whole, after `script` said when it lost group 0, whose
	// successor came at 2 s, and when it widened.
	async function judge(read: Read, script: (reader: Reader, lose: Lose, until: Until) => Promise<void>) {
		const clock = manual();
		const epoch = clock.now();
		const publisher = new Publisher({} as track.Producer, null, () => clock.now().since(epoch));
		const writer = {} as GroupProducer;
		for (const start of [0n, 2000n]) {
			const frames = [{ time: start, size: 16 }];
			publisher.groups.push({ start, at: start, frames, writer, end: "Whole", reach: start + 1n });
		}
		type Item = Awaited<ReturnType<Reading["nextItem"]>>;
		const items: Item[] = [];
		let wake = Promise.withResolvers<void>();
		const deliver = async (item: Item) => {
			items.push(item);
			wake.resolve();
			wake = Promise.withResolvers();
			await clock.advance(Duration.ZERO);
		};
		const sub: Reading = {
			async nextItem() {
				while (!items.length) await wake.promise;
				return items.shift();
			},
			floor: () => 0n,
			tryNextSkip: () => undefined,
			update() {},
			close() {},
		};
		const video: Video = {
			subscribe: () => ({ ordered: () => sub }),
			fetchGroup: () => Promise.reject(new Error("a live join")),
		};
		const reader = new Reader(publisher, video, read);
		type Frames = Pick<GroupConsumer, "start" | "end" | "readFrameIndex" | "close">;
		const group = (start: bigint, readFrameIndex: Frames["readFrameIndex"]) => {
			const frames: Frames = { start, end: start + 1n, readFrameIndex, close() {} };
			return deliver({ kind: "group", group: frames as GroupConsumer });
		};
		const until: Until = async (secs) => {
			await clock.advance(Duration.millis(secs * 1000 - clock.now().since(epoch).asMillis()));
		};
		const lose: Lose = {
			cut: (error) => group(0n, () => Promise.reject(error)),
			gap: (error) => deliver({ kind: "gap", start: 0n, end: 1n, error }),
		};
		await until(6);
		await script(reader, lose, until);
		const frame = {
			index: 0,
			timestamp: Timestamp.fromMillis(2000),
			payload: new TextEncoder().encode(payload(2000n, 0, 16)),
		};
		const frames = [frame];
		await group(2000n, async () => frames.shift());
		await until(20);
		try {
			reader.check();
		} finally {
			reader.close();
		}
	}
	type Until = (secs: number) => Promise<void>;
	type Lose = Record<"cut" | "gap", (error: Error) => Promise<void>>;

	for (const how of ["cut", "gap"] as const) {
		const owed = how === "cut" ? "incomplete 0" : "gap covers live group 0";

		test(`${how} at its max age is not owed to a later widen`, async () => {
			await judge(live(5), async (reader, lose, until) => {
				await until(7);
				await lose[how](old());
				reader.update(lift(true));
			});
		});

		test(`${how} before its max age is still owed`, async () => {
			const early = judge(live(6), async (reader, lose, until) => {
				await until(7);
				await lose[how](old());
				reader.update(lift(true));
			});
			await expect(early).rejects.toThrow(owed);
		});

		test(`${how} for anything but age is still owed`, async () => {
			const cancelled = judge(live(5), async (reader, lose, until) => {
				await until(7);
				await lose[how](new StreamError(StreamCode.Cancel));
				reader.update(lift(true));
			});
			await expect(cancelled).rejects.toThrow(owed);
		});
	}

	test("cut under no max age is still owed", async () => {
		for (const widen of [false, true]) {
			const lifted = judge(live(5), async (reader, lose, until) => {
				reader.update(lift(widen));
				await until(7);
				await lose.cut(old());
				reader.update(lift(true));
			});
			await expect(lifted).rejects.toHaveProperty("code", StreamCode.Old);
		}
	});

	test("cut under a history range is still owed", async () => {
		const history = judge(live(5), async (reader, lose, until) => {
			reader.ranges.push({});
			await until(7);
			await lose.cut(old());
			reader.update(lift(false));
		});
		await expect(history).rejects.toThrow("incomplete 0");
	});

	test("never handed out nor told is still owed", async () => {
		const lost = judge(live(5), async (reader, _, until) => {
			await until(7);
			reader.update(lift(true));
		});
		await expect(lost).rejects.toThrow("owed group 0");
	});
});
