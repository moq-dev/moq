import { describe, expect, it } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { type Entry, History, Jitter } from "./jitter";

// The conformance corpus beside doc/concept/audio-jitter/SPEC.md, read directly so this is graded
// against the document rather than against another implementation.
const CORPUS = join(dirname(fileURLToPath(import.meta.url)), "../../../../doc/concept/audio-jitter");
const ESTIMATOR_CORPUS = join(CORPUS, "estimator/switch-during-join.json");

interface Case {
	name: string;
	frame: number;
	advertised?: number;
	delay?: number;
	arrival: number[];
	media: number[];
	ends?: number[];
	skipped?: number[];
	target: [number, number][];
}

const cases: Case[] = readdirSync(CORPUS)
	.filter((file) => file.endsWith(".json"))
	.map((file) => JSON.parse(readFileSync(join(CORPUS, file), "utf8")));

// The composition the document specifies on top of the measured term. `@moq/watch` owns it in
// production (`audio/latency.ts`); it is repeated here so the whole target series is checked.
function target(jitter: Jitter, c: Case): number {
	if (c.delay !== undefined) return c.delay;
	return Math.max(jitter.measured, c.advertised ?? 0) + c.frame;
}

describe("audio jitter conformance", () => {
	it("reads the whole corpus", () => {
		expect(cases.map((c) => c.name).sort()).toEqual([
			"advertised",
			"backlog",
			"batches",
			"buildup",
			"fixed",
			"flush",
			"idle",
			"join",
			"outage",
			"paced",
			"reorder",
			"silence",
			"skipped",
			"spike",
			"straggler",
			"tunein",
		]);
	});

	for (const c of cases) {
		it(c.name, () => {
			const jitter = new Jitter();
			const expected = new Map(c.target);
			const ends = new Set(c.ends);
			const skipped = new Set(c.skipped);
			let current: number | undefined;
			for (let i = 0; i < c.arrival.length; i++) {
				if (ends.has(i)) jitter.end();
				if (skipped.has(i)) jitter.backlog(c.arrival[i]);
				else jitter.observe(c.arrival[i], c.media[i]);
				const value = target(jitter, c);
				const listed = expected.get(i);
				if (listed !== undefined) {
					expect(value).toBeCloseTo(listed, 6);
				} else if (current !== undefined) {
					// Unlisted frames hold the previous target.
					expect(value).toBeCloseTo(current, 6);
				}
				current = value;
			}
		});
	}
});

describe("Jitter", () => {
	it("keeps the learned estimate when switching during a join", () => {
		const c = JSON.parse(readFileSync(ESTIMATOR_CORPUS, "utf8")) as {
			every: number;
			warm: number;
			joining: number;
			replacement: number;
			learned: number;
			expected: number;
		};
		const warm = new Jitter();
		for (let i = 0; i < c.warm; i++) warm.observe(i * c.every, i * c.every);
		const joining = warm.fork();
		for (let i = 0; i < c.joining; i++) {
			const arrival = (c.warm + i) * c.every;
			joining.backlog(arrival);
			joining.observe(arrival, i * c.every);
		}
		const replacement = joining.fork();
		for (let i = 0; i < c.replacement; i++) {
			replacement.observe((c.warm + c.joining + i) * c.every, i * c.every);
		}
		expect(replacement.measured).toBe(c.expected);
		expect(joining.measured).toBe(c.learned);
	});

	it("starts at the seed's 95th percentile", () => {
		expect(new Jitter().measured).toBe(40);
	});

	it("rises rather than falls across a gap, even before the seed is spent", () => {
		const jitter = new Jitter();
		jitter.observe(0, 0);
		jitter.observe(30_000, 30_000);
		jitter.observe(30_500, 30_500);
		expect(jitter.measured).toBeGreaterThan(40);
	});

	it("is not moved by a stale frame ahead of the live edge", () => {
		// The #3517 regression: one frame from a stale group, then the live edge 14.5s of media later,
		// then evenly paced audio with no real jitter. The jump must not read as a delay or a frame.
		const jitter = new Jitter();
		jitter.observe(0, 0);
		for (let i = 0; i < 500; i++) {
			jitter.observe(10 + i * 20, 14_500 + i * 20);
		}
		expect(jitter.measured).toBe(20);
	});

	it("ignores an end before any observation", () => {
		// A cold estimator has no interval for a silence to stretch, so the end must not linger and
		// excuse the first unexplained gap.
		const jitter = new Jitter();
		jitter.end();
		for (let i = 0; i < 500; i++) jitter.observe(50 + i * 20, i * 20);
		const settled = jitter.measured;
		// The gap folds once the interval after it closes.
		jitter.observe(50 + 500 * 20 + 30_000, 500 * 20 + 30_000);
		jitter.observe(50 + 500 * 20 + 30_500, 500 * 20 + 30_500);
		expect(jitter.measured).toBeGreaterThan(settled);
	});

	it("leaves the join where it ended once an interval measured the path", () => {
		// Every frame of `outage` from its second interval on also reported as a skipped group's
		// arrival once observed, as a consumer closing groups below its cursor would. Taken as
		// backlog, each would make its interval fold nothing: the prior would linger, and the
		// outages that raise the target would go unmeasured.
		const outage = cases.find((c) => c.name === "outage") as Case;
		const plain = new Jitter();
		const reported = new Jitter();
		for (let i = 0; i < outage.arrival.length; i++) {
			plain.observe(outage.arrival[i], outage.media[i]);
			reported.observe(outage.arrival[i], outage.media[i]);
			if (outage.arrival[i] >= outage.arrival[0] + 500) reported.backlog(outage.arrival[i]);
			expect(reported.measured).toBe(plain.measured);
		}
	});

	it("holds a backlog skipped before the first observation until the join starts", () => {
		// A newest-first replay lands the newer group first, so the backlog given up before anything was
		// observed can land after the first observed frame. The join lasts until it did either way, so
		// the frames held behind it fold nothing.
		const traces = [undefined, 0, 1].map((at) => {
			const jitter = new Jitter();
			const trace: number[] = [];
			for (let i = 0; i < 100; i++) {
				if (i === at) jitter.backlog(1000);
				jitter.observe(500 + i * 20 + (i >= 5 && i < 10 ? 200 : 0), i * 20);
				trace.push(jitter.measured);
			}
			return trace;
		});
		const [plain, early, late] = traces;
		expect(early).toEqual(late);
		expect(late).not.toEqual(plain);
	});

	it("does not follow the absolute delay", () => {
		// Only the spread of arrivals matters, not how far away the sender is.
		const near = new Jitter();
		const far = new Jitter();
		for (let i = 0; i < 500; i++) {
			near.observe(10 + i * 20, i * 20);
			far.observe(2000 + i * 20, i * 20);
		}
		expect(far.measured).toBe(near.measured);
	});

	it("forks what it learned, but measures the replacement's arrivals against their own", () => {
		// A path where every tenth frame lands 300ms late.
		const warm = new Jitter();
		for (let i = 0; i < 500; i++) {
			warm.observe(i * 20 + (i % 10 === 0 ? 300 : 0), i * 20);
		}
		const learned = warm.measured;
		expect(learned).toBeGreaterThan(100);

		const fork = warm.fork();
		expect(fork.measured).toBe(learned);

		// The replacement opens with a backlog: older media arriving at once, long after the warm
		// track's frames. Measured against the warm track's arrivals it would read as seconds late.
		for (let i = 0; i < 100; i++) fork.observe(20_000 + Math.floor(i / 50) * 1000, 8000 + i * 20);
		expect(fork.measured).toBeLessThanOrEqual(learned);
		expect(warm.measured).toBe(learned);
	});

	it("forks an outage still open as its one observation", () => {
		// A second of steady arrivals, then 3 s of media flushed in two halves, the second still behind
		// the first: one stall, open in the interval in progress when the switch forks.
		const feed = (jitter: Jitter) => {
			for (let i = 0; i < 50; i++) jitter.observe(i * 20 + 50, i * 20);
			for (let i = 50; i < 125; i++) jitter.observe(4_050, i * 20);
			for (let i = 125; i < 200; i++) jitter.observe(4_600, i * 20);
		};
		const warm = new Jitter();
		feed(warm);
		const learned = warm.measured;
		expect(learned).toBe(40);

		// The 3 s delay folds once, as when a declared end settles the same stall.
		const fork = warm.fork();
		const ended = new Jitter();
		feed(ended);
		ended.end();
		ended.observe(5_050, 5_000);
		expect(fork.measured).toBe(2000);
		expect(fork.measured).toBe(ended.measured);
		expect(warm.measured).toBe(learned);
	});
});

// The documented scan: the first entry with the smallest key at or before `media`.
function scan(history: History, media: number): Entry | undefined {
	let reference: Entry | undefined;
	for (let i = 0; i < history.length; i++) {
		const entry = history.at(i);
		if (entry.media > media) break;
		if (!reference || entry.arrival - entry.media < reference.arrival - reference.media) reference = entry;
	}
	return reference;
}

describe("History", () => {
	// A tied entry with a different (arrival, media) rounds the delay differently, so the tree must
	// pick exactly the entry the scan would.
	it("picks the entry the scan would, ties included", () => {
		const history = new History();
		let seed = 1;
		let newest = Number.NEGATIVE_INFINITY;
		for (let i = 0; i < 400; i++) {
			seed = (seed * 1103515245 + 12345) % 2 ** 31;
			// Mostly in order, with an occasional reordered frame and a timestamp jump.
			const media = i % 37 === 0 ? i * 20 - 900 : i % 89 === 0 ? i * 20 + 3000 : i * 20;
			// Whole milliseconds of jitter tie often; the occasional fraction does not.
			const jitter = i % 5 === 0 ? seed / 2 ** 21 : seed % 8;
			if (media > newest) {
				newest = media;
				history.push(i * 20 + jitter, media);
			}
			for (const query of [media - 30, media - 10, media, media + 10, media + 1e6]) {
				expect(history.reference(query)).toEqual(scan(history, query));
			}
		}
	});

	it("caps a timestamp rate the peer chooses, and the wrapped ring answers every prefix", () => {
		const history = new History();
		for (let i = 0; i < 8192 + 5000; i++) {
			const media = i / 1000;
			history.push(i + (i % 7), media);
			if (i % 997 === 0) {
				for (const query of [media - 3, media - 0.5, media]) {
					expect(history.reference(query)).toEqual(scan(history, query));
				}
			}
		}
		expect(history.length).toBe(8192);
	});
});
