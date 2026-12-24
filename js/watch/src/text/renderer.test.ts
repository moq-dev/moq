import { beforeAll, describe, expect, mock, onTestFinished, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import type * as Catalog from "@moq/hang/catalog";
import { u53 } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { parseText, VTTCue } from "media-captions";
import { Sync } from "../sync.ts";
import { waitFor } from "../wait-for.test-util.ts";
import {
	type CueStore,
	clearCue,
	cueRegions,
	documentSpan,
	ingestTtml,
	insertCues,
	insertDocument,
	MAX_RETAINED,
	pruneCues,
	Renderer,
	rollUp,
	sanitizeCue,
} from "./renderer.ts";
import type { Source } from "./source.ts";
import * as Ttml from "./ttml.ts";
import { parseVtt } from "./vtt.ts";

function store(cues: VTTCue[] = []): CueStore {
	return { cues, clears: [], held: new Map(), documents: [] };
}

// Build a cue store by inserting one payload per cue in the given delivery order, returning the
// resulting start times.
function starts(order: number[]): number[] {
	const s = store();
	for (const start of order) insertCues(s, [new VTTCue(start, start + 1, `cue ${start}`)]);
	return s.cues.map((cue) => cue.startTime);
}

// The text the renderer would show at `time`, using its own activity test.
function showing(s: CueStore, time: number): string[] {
	return s.cues.filter((cue) => time >= cue.startTime && time <= cue.endTime).map((cue) => cue.text);
}

// A VTT timestamp for a time under an hour.
function vttTime(seconds: number): string {
	// biome-ignore lint/style/noRestrictedGlobals: formats a duration as data, not a clock read.
	return new Date(seconds * 1000).toISOString().slice(11, 23);
}

describe("insertCues", () => {
	test("keeps cues sorted when they arrive in order", () => {
		expect(starts([0, 1, 2, 3])).toEqual([0, 1, 2, 3]);
	});

	// Groups are handed out in delivery order, not sequence order, so a cue can land before one
	// already stored. Appending blindly would render captions out of order.
	test("keeps cues sorted when they arrive out of order", () => {
		expect(starts([2, 0, 3, 1])).toEqual([0, 1, 2, 3]);
	});

	test("keeps equal start times in arrival order", () => {
		const s = store();
		insertCues(s, [new VTTCue(1, 2, "first")]);
		insertCues(s, [new VTTCue(1, 2, "second"), new VTTCue(1, 2, "third")]);
		expect(s.cues.map((c) => c.text)).toEqual(["first", "second", "third"]);
	});

	// Inserting each cue with a splice would make this payload quadratic: seconds, not milliseconds.
	test("merges a descending 100k-cue payload into a bounded store", () => {
		const payload: VTTCue[] = [];
		for (let i = 100_000; i > 0; i--) payload.push(new VTTCue(i, i + 1, `cue ${i}`));

		const s = store([new VTTCue(99_999, 99_999.25, "stored")]);
		insertCues(s, payload);

		expect(s.cues).toHaveLength(MAX_RETAINED);
		// The latest starts survive, one slot going to the stored cue.
		expect(s.cues[0].startTime).toBe(100_000 - MAX_RETAINED + 2);
		expect(s.cues.every((cue, i) => i === 0 || s.cues[i - 1].startTime <= cue.startTime)).toBe(true);
		expect(showing(s, 99_999.5)).toEqual(["cue 99999"]);
		expect(showing(s, 99_999.1)).toEqual(["stored", "cue 99999"]);
	});

	// Unclamped, a cue declaring a far-future end outlives every prune sweep, so a long stream of them
	// grows the store for as long as the viewer watches.
	test("a declared end cannot keep a cue past the prune horizon", () => {
		const s = store();
		for (let t = 0; t <= 600; t++) {
			insertCues(s, [new VTTCue(t, 1e9, `cue ${t}`)]);
			pruneCues(s, t - 30);
		}

		// Ends clamp to 30s past the start, then linger 30s behind the playhead before the sweep.
		expect(s.cues).toHaveLength(61);
		expect(s.cues.every((cue) => cue.endTime === cue.startTime + 30)).toBe(true);
		expect(showing(s, 600).at(-1)).toBe("cue 600");
	});

	// Timestamps that run ahead of the playhead never fall behind the prune horizon, so the ceiling is
	// what holds them; the earliest go first, and nothing is refused.
	test("a stream running ahead of the playhead stays within the ceiling", () => {
		const s = store();
		for (let i = 0; i < 2 * MAX_RETAINED; i++) {
			insertCues(s, [new VTTCue(1e6 + i, 1e6 + i + 1, `cue ${i}`)]);
			clearCue(s, 1e6 + i + 0.5);
			pruneCues(s, 0);
		}

		expect(s.cues).toHaveLength(MAX_RETAINED);
		expect(s.clears).toHaveLength(MAX_RETAINED);
		expect(s.cues[0].text).toBe(`cue ${MAX_RETAINED}`);
		expect(s.clears[0]).toBe(1e6 + MAX_RETAINED + 0.5);
	});
});

describe("cueRegions", () => {
	// Regions kept apart from their cues would outlive them, so a payload declaring a fresh region
	// per frame would grow the store, and the overlay, for the life of the stream.
	test("a fresh region per frame lives only as long as its cue", async () => {
		const s = store();
		for (let t = 0; t < 200; t++) {
			const payload = `WEBVTT\n\nREGION\nid:r${t}\n\n${vttTime(t)} --> ${vttTime(t + 1)} region:r${t}\ncue ${t}\n`;
			const parsed = await parseText(payload, { type: "vtt" });
			insertCues(s, parsed.cues);
			pruneCues(s, t - 30);
		}

		const regions = cueRegions(s.cues).map((region) => region.id);
		expect(regions).toHaveLength(32);
		expect(regions).toEqual(s.cues.map((cue) => cue.region?.id ?? ""));
		expect(showing(s, 199.5)).toEqual(["cue 199"]);
		expect(regions.at(-1)).toBe("r199");
	});
});

describe("rollUp", () => {
	// A utf8 cue has no real end: it runs until the next one starts.
	test("ends the previous cue where this one begins", () => {
		const s = store();
		const first = new VTTCue(0, 30, "first");
		insertCues(s, [first]);
		rollUp(s, first);

		const second = new VTTCue(2, 32, "second");
		insertCues(s, [second]);
		rollUp(s, second);

		expect(first.endTime).toBe(2);
		expect(second.endTime).toBe(32);
	});

	// The successor may already have arrived, in which case the late cue is the one to clamp.
	test("clamps a late cue against the successor already stored", () => {
		const s = store();
		const later = new VTTCue(4, 34, "later");
		insertCues(s, [later]);
		rollUp(s, later);

		const earlier = new VTTCue(1, 31, "earlier");
		insertCues(s, [earlier]);
		rollUp(s, earlier);

		expect(earlier.endTime).toBe(4);
		expect(later.startTime).toBe(4);
		expect(later.endTime).toBe(34);
	});

	test("leaves a lone cue lingering", () => {
		const s = store();
		const only = new VTTCue(0, 30, "only");
		insertCues(s, [only]);
		rollUp(s, only);
		expect(only.endTime).toBe(30);
	});
});

describe("clearCue", () => {
	// The hang draft defines an empty utf8 payload as clearing the caption, so it has to be
	// scheduled rather than dropped: otherwise stale accessibility text stays on screen.
	test("ends the cue showing at the clear time", () => {
		const s = store([new VTTCue(0, 30, "showing")]);
		clearCue(s, 5);
		expect(s.cues[0].endTime).toBe(5);
		expect(s.cues).toHaveLength(1);
	});

	test("ignores cues that have not started yet", () => {
		const s = store([new VTTCue(0, 2, "done"), new VTTCue(10, 40, "later")]);
		clearCue(s, 5);
		expect(s.cues[0].endTime).toBe(2);
		expect(s.cues[1].endTime).toBe(40);
	});

	test("is a no-op with nothing showing", () => {
		expect(() => clearCue(store(), 5)).not.toThrow();
	});

	// Groups are read concurrently, so a clear can complete before the cue it terminates. The clear
	// used to be a no-op then, leaving stale accessibility text up for the full 30s linger.
	test("still applies when it arrives before the cue it ends", () => {
		const s = store();
		clearCue(s, 4);

		const late = new VTTCue(1, 31, "late");
		insertCues(s, [late]);
		rollUp(s, late);

		expect(late.endTime).toBe(4);
	});
});

describe("insertDocument", () => {
	const showing = (s: CueStore, at: number) =>
		s.cues.filter((cue) => cue.startTime <= at && at < cue.endTime).map((cue) => cue.startTime);

	test("holds a cue cut at its document's end until the next document arrives, briefly", () => {
		const s = store();
		insertDocument(s, [new VTTCue(2, 3, "Caption")], 2, 3);
		// The next frame's document is late: the caption stays up rather than blinking out.
		expect(showing(s, 3.1)).toEqual([2]);
		expect(showing(s, 3.25)).toEqual([]);

		// The next document ends the hold where it takes over.
		insertDocument(s, [new VTTCue(3, 4, "Caption")], 3, 4);
		expect(showing(s, 3.1)).toEqual([3]);

		// A document covering the time ends the hold, even with nothing to show.
		insertDocument(s, [], 4, 5);
		expect(showing(s, 4.1)).toEqual([]);
	});

	test("ends a hold when a document with nothing to draw covers the held end", () => {
		const s = store();
		insertDocument(s, [new VTTCue(2, 3, "Caption")], 2, 3);
		const empty = documentSpan({ cues: [] }, Duration.secs(3));
		insertDocument(s, [], empty.start, empty.end);
		expect(showing(s, 3.1)).toEqual([]);
	});

	test("ends a hold for a later document starting inside the hold window", () => {
		const s = store();
		insertDocument(s, [new VTTCue(2, 3, "Caption")], 2, 3);
		insertDocument(s, [new VTTCue(3.1, 4, "Next")], 3.1, 4);
		expect(showing(s, 3.15)).toEqual([3.1]);
	});

	test("ends a hold when the next document arrives after a later one", () => {
		const s = store();
		insertDocument(s, [new VTTCue(2, 3, "Caption")], 2, 3);
		// Groups are read concurrently: a document starting past the hold window lands first.
		insertDocument(s, [new VTTCue(3.5, 4, "Later")], 3.5, 4);
		insertDocument(s, [new VTTCue(3, 3.5, "Caption")], 3, 3.5);
		expect(showing(s, 3.1)).toEqual([3]);
	});

	test("does not hold over a stored document starting inside the hold window", () => {
		const s = store();
		insertDocument(s, [new VTTCue(3.1, 4, "Next")], 3.1, 4);
		insertDocument(s, [new VTTCue(2, 3, "Caption")], 2, 3);
		expect(showing(s, 3.15)).toEqual([3.1]);
	});

	test("does not hold a cue over a later document that arrived first", () => {
		const s = store();
		insertDocument(s, [new VTTCue(2, 3, "Caption")], 2, 3);
		// The earlier document lands second; the time after it is already covered.
		insertDocument(s, [new VTTCue(1, 2, "Caption")], 1, 2);
		expect(showing(s, 2.1)).toEqual([2]);
	});

	test("prunes document starts in place, as it does clear marks", () => {
		const s = store();
		insertDocument(s, [], 1, 2);
		insertDocument(s, [], 50, 51);
		const documents = s.documents;
		pruneCues(s, 10);
		expect(s.documents).toBe(documents);
		expect(s.documents).toEqual([50]);
	});

	test("forgets a held cue once pruning or eviction removes it", () => {
		const s = store();
		const pruned = new VTTCue(2, 3, "pruned");
		insertDocument(s, [pruned], 2, 3);
		expect([...s.held.keys()]).toEqual([pruned]);
		pruneCues(s, 10);
		expect(s.held.size).toBe(0);
		expect(s.documents).toEqual([]);

		const evicted = new VTTCue(20, 21, "evicted");
		insertDocument(s, [evicted], 20, 21);
		insertCues(
			s,
			Array.from({ length: MAX_RETAINED }, (_, i) => new VTTCue(100 + i, 101 + i, "later")),
		);
		expect(s.cues).not.toContain(evicted);
		expect(s.held.has(evicted)).toBe(false);
	});

	test("does not hold a cue that ends inside its document, or one with no document end", () => {
		const s = store();
		insertDocument(s, [new VTTCue(2, 2.5, "inside")], 2, 3);
		insertDocument(s, [new VTTCue(5, 6, "unbounded")], 5, undefined);
		expect(showing(s, 2.6)).toEqual([]);
		expect(showing(s, 6.1)).toEqual([]);
	});
});

describe("ingestTtml", () => {
	const region = (y: number, begin: number) =>
		`<tt xmlns="http://www.w3.org/ns/ttml" xmlns:tts="http://www.w3.org/ns/ttml#styling"><head><layout><region xml:id="r" tts:origin="0% ${y}%" tts:extent="100% 10%" tts:displayAlign="after"/></layout></head><body begin="${begin}s" end="${begin + 1}s"><p region="r">x</p></body></tt>`;

	test("keeps each document's regions apart when they reuse an id", () => {
		const s = store();
		const warned = { skew: false, refused: false };
		ingestTtml(s, region(10, 1), Duration.secs(1), warned, Ttml.document);
		ingestTtml(s, region(80, 2), Duration.secs(2), warned, Ttml.document);
		expect(cueRegions(s.cues).map((r) => r.viewportAnchorY)).toEqual([20, 90]);
	});

	test("shares one region id between documents that repeat a region", () => {
		const s = store();
		const warned = { skew: false, refused: false };
		ingestTtml(s, region(80, 1), Duration.secs(1), warned, Ttml.document);
		ingestTtml(s, region(80, 2), Duration.secs(2), warned, Ttml.document);
		expect(s.cues).toHaveLength(2);
		expect(cueRegions(s.cues)).toHaveLength(1);
	});

	test("warns once per track about refused documents", () => {
		const warn = console.warn;
		const calls: unknown[][] = [];
		console.warn = (...args: unknown[]) => calls.push(args);
		try {
			const s = store();
			const warned = { skew: false, refused: false };
			ingestTtml(s, "<not ttml/>", Duration.secs(1), warned, Ttml.document);
			ingestTtml(s, "<still not/>", Duration.secs(2), warned, Ttml.document);
			expect(calls).toHaveLength(1);
			expect(warned.refused).toBe(true);
		} finally {
			console.warn = warn;
		}
	});
});

describe("documentSpan", () => {
	const frame = Duration.secs(10);

	test("places a document with no timed body at its frame, as an empty span", () => {
		expect(documentSpan({ cues: [] }, frame)).toEqual({ start: 10, end: 10, skewed: false });
	});

	test("reports a body far from its frame timestamp as skewed", () => {
		expect(documentSpan({ start: Duration.secs(10.5), end: Duration.secs(11), cues: [] }, frame).skewed).toBe(
			false,
		);
		expect(documentSpan({ start: Duration.secs(0), end: Duration.secs(1), cues: [] }, frame)).toEqual({
			start: 0,
			end: 1,
			skewed: true,
		});
	});
});

describe("pruneCues", () => {
	test("drops expired cues and reports the change", () => {
		const s = store([new VTTCue(0, 1, "old"), new VTTCue(2, 3, "old"), new VTTCue(9, 10, "fresh")]);
		expect(pruneCues(s, 5)).toBe(true);
		expect(s.cues.map((c) => c.text)).toEqual(["fresh"]);
		expect(pruneCues(s, 5)).toBe(false);
	});

	// Cues are ordered by start time, not end time. A long-running early cue used to stop the
	// sweep at the head, letting every expired cue behind it accumulate for the whole stream.
	test("prunes behind a long-running early cue", () => {
		const s = store([new VTTCue(0, 1_000, "long")]);
		for (let i = 1; i <= 20; i++) s.cues.push(new VTTCue(i, i + 0.5, `short ${i}`));

		expect(pruneCues(s, 15)).toBe(true);
		expect(s.cues.map((c) => c.text)).toEqual([
			"long",
			"short 15",
			"short 16",
			"short 17",
			"short 18",
			"short 19",
			"short 20",
		]);
	});
});

describe("sanitizeCue", () => {
	// The renderer decodes HTML entities in cue text and then splices the result into innerHTML, so
	// an entity-encoded element in an untrusted payload becomes a live one. Assert against the
	// library's real render path rather than just this helper, since that is what ships.
	let render: (cue: VTTCue) => string;

	beforeAll(async () => {
		const url = new URL("../../../../node_modules/media-captions/dist/prod/index.js", import.meta.url);
		const src = await Bun.file(url).text();
		const start = src.indexOf("const DIGIT_RE");
		const end = src.indexOf("function updateTimedVTTCueNodes");
		if (start < 0 || end < 0 || start >= end) {
			throw new Error("media-captions internals moved; update the sanitizer test extraction markers");
		}
		const snippet = src.slice(start, end);
		render = new Function(`${snippet}; return renderVTTCueString;`)() as (cue: VTTCue) => string;
	});

	const html = (text: string) => render(new VTTCue(0, 1, text));

	test("the unsanitized payload really is an injection (guards the premise)", () => {
		expect(html("&lt;img src=x onerror=alert(1)&gt;")).toContain("<img");
	});

	// The invariant that matters: the rendered string carries no raw `<` (so innerHTML cannot build
	// an element) and no raw `"` (so nothing can break out of an attribute). The payload's own words
	// may still appear, because displaying them verbatim is the point.
	const inert = (payload: string) => {
		const out = html(sanitizeCue(payload));
		expect(out).not.toContain("<");
		expect(out).not.toContain('"');
		return out;
	};

	test("an entity-encoded element cannot create one", () => {
		inert("&lt;img src=x onerror=alert(1)&gt;");
	});

	test("a raw tag cannot create one", () => {
		inert("<img src=x onerror=alert(1)>");
	});

	test("a script tag cannot create one", () => {
		inert("&lt;script&gt;alert(1)&lt;/script&gt;");
	});

	// Annotation values are interpolated into attributes with no quote escaping.
	test("a quote-bearing voice annotation cannot inject an attribute", () => {
		inert('<v Sneaky" style="pointer-events:auto" onmouseover="alert(1)>hi</v>');
	});

	test("double-encoded entities cannot smuggle a tag through", () => {
		inert("&amp;lt;img src=x onerror=alert(1)&amp;gt;");
	});

	test("ordinary text still renders as written", () => {
		expect(html(sanitizeCue("Tom & Jerry"))).toBe("Tom &amp; Jerry");
		expect(html(sanitizeCue("a < b > c"))).toBe("a &lt; b &gt; c");
		expect(html(sanitizeCue('she said "hi"'))).toBe("she said &quot;hi&quot;");
		expect(html(sanitizeCue("[BUNNY SNORES]"))).toBe("[BUNNY SNORES]");
	});
});

describe("Renderer", () => {
	test("holds the selected rendition's catalog delay in the shared clock while it can render", async () => {
		onTestFinished(new Manual().install().close);
		const config = new Signal<Catalog.TextConfig | undefined>({
			format: "vtt",
			role: "caption",
			container: { kind: "loc" },
			delay: u53(300),
		});
		const source = {
			in: { broadcast: new Signal(undefined) },
			out: { config, track: new Signal(undefined) },
		} as unknown as Source;
		const enabled = new Signal(true);
		const sync = new Sync();
		// Never touched: with no track selected, nothing subscribes or renders.
		const container = new Signal<HTMLElement | undefined>({} as HTMLElement);
		const renderer = new Renderer({ source, sync, enabled, container });
		try {
			await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(300)));
			expect(sync.out.delay.peek()).toEqual(Duration.millis(300));

			// Captions that are off hold nothing.
			enabled.set(false);
			await waitFor(sync.out.delay, (value) => value.isZero());
			expect(sync.out.delay.peek()).toEqual(Duration.ZERO);
			enabled.set(true);
			container.set(undefined);
			// Re-enabling without a container should leave the delay at zero.
			await yieldNow();
			expect(sync.out.delay.peek()).toEqual(Duration.ZERO);
			container.set({} as HTMLElement);
			await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(300)));
			expect(sync.out.delay.peek()).toEqual(Duration.millis(300));
			// A ttml rendition renders, so it holds its delay too.
			const loc = { kind: "loc" } as const;
			config.set({ format: "ttml", role: "caption", container: loc, delay: u53(500) });
			await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(500)));
			// Nor does a rendition it cannot render, for its format or its container.
			const events = { kind: "unknown", raw: { kind: "eventtimeline" } } as const;
			for (const [format, container] of [
				["srt", loc],
				["vtt", events],
			] as const) {
				config.set({ format, role: "caption", container, delay: u53(500) });
				await waitFor(sync.out.delay, (value) => value.isZero());
				config.set({ format: "vtt", role: "caption", container: loc, delay: u53(300) });
				await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(300)));
			}
			config.set(undefined);
			await waitFor(sync.out.delay, (value) => value.isZero());
			expect(sync.out.delay.peek()).toEqual(Duration.ZERO);
		} finally {
			renderer.close();
			sync.close();
		}
	});

	// A queue of pushed values; `next()` waits for the next one, and `undefined` ends it.
	function queue<T>() {
		const items: (T | undefined)[] = [];
		const waiters: ((value: T | undefined) => void)[] = [];
		return {
			push(value: T | undefined) {
				const waiter = waiters.shift();
				if (waiter) waiter(value);
				else items.push(value);
			},
			next(): Promise<T | undefined> {
				if (items.length > 0) return Promise.resolve(items.shift());
				return new Promise((resolve) => waiters.push(resolve));
			},
		};
	}

	// One `legacy` data object at timestamp 0: a varint timestamp, then the payload.
	function object(text: string) {
		const body = new TextEncoder().encode(text);
		const payload = new Uint8Array(body.length + 1);
		payload.set(body, 1);
		return { payload, timestamp: 0n };
	}

	// A Renderer reading one track of `format` from groups the test opens and writes, recording the
	// cue text of each changeTrack, since media-captions needs a real DOM.
	function subscribed(format: "vtt" | "ttml") {
		const drawn: string[][] = [];
		class Captions {
			currentTime = 0;
			changeTrack({ cues }: { cues: VTTCue[] }) {
				drawn.push(cues.map((cue) => cue.text));
			}
			destroy() {}
		}
		// Mocked per test: a module mock is process-wide, and another file's may have replaced this one.
		mock.module("./captions.ts", () => ({ CaptionsRenderer: Captions, OVERLAY_CSS: "", VTTCue, parseVtt }));
		const restore = new Manual().install();
		const globals = globalThis as Record<string, unknown>;
		const saved = {
			document: globals.document,
			raf: globals.requestAnimationFrame,
			caf: globals.cancelAnimationFrame,
		};
		const element = () => ({
			style: { cssText: "" },
			remove() {},
			appendChild() {},
			attachShadow: () => ({ appendChild: (node: unknown) => node }),
		});
		globals.document = { createElement: element };
		globals.requestAnimationFrame = () => 1;
		globals.cancelAnimationFrame = () => {};

		type Group = { start: bigint; readFrame: () => Promise<ReturnType<typeof object> | undefined>; close(): void };
		const groups = queue<Group>();
		const sub = {
			recvGroup: () => groups.next(),
			closed: new Signal<Error | undefined>(undefined),
			subscription: new Signal({}),
			update() {},
			close() {},
		};
		const consumer = { closed: new Signal(undefined), track: () => ({ subscribe: () => sub }) };
		const config = { format, track: "captions", container: { kind: "legacy" } } as unknown as Catalog.TextConfig;
		const source = {
			// An inactive broadcast never waits on a catalog selection, so the renderer subscribes at once.
			in: { broadcast: new Signal({ relativeBroadcast: () => consumer, out: { active: new Signal(false) } }) },
			out: { config: new Signal(config), track: new Signal("captions") },
			origin: new Signal(undefined),
		} as unknown as Source;
		const sync = new Sync();
		const renderer = new Renderer({
			source,
			sync,
			enabled: new Signal(true),
			container: new Signal({ appendChild() {} } as unknown as HTMLElement),
		});

		const open = (start: number) => {
			const frames = queue<ReturnType<typeof object>>();
			groups.push({ start: BigInt(start), readFrame: () => frames.next(), close() {} });
			return frames;
		};
		const close = () => {
			renderer.close();
			sync.close();
			globals.document = saved.document;
			globals.requestAnimationFrame = saved.raf;
			globals.cancelAnimationFrame = saved.caf;
			restore.close();
		};
		return { drawn, open, close };
	}

	async function settle() {
		for (let i = 0; i < 50; i++) await yieldNow();
	}

	const vtt = (start: string, end: string, text: string) => `WEBVTT\n\n${start} --> ${end}\n${text}\n`;

	// A group may hold many objects, so waiting for its end would draw its cues up to a group late.
	test("draws each vtt object's cues while its group is still open", async () => {
		const { drawn, open, close } = subscribed("vtt");
		try {
			const group = open(0);
			group.push(object(vtt("00:00:00.000", "00:00:00.400", "one")));
			await settle();
			expect(drawn.at(-1)).toEqual(["one"]);

			group.push(object(vtt("00:00:00.400", "00:00:00.800", "two")));
			await settle();
			expect(drawn.at(-1)).toEqual(["one", "two"]);

			group.push(undefined);
			await settle();
			expect(drawn.at(-1)).toEqual(["one", "two"]);
		} finally {
			close();
		}
	});

	test("draws each ttml object's cues while its group is still open", async () => {
		const { drawn, open, close } = subscribed("ttml");
		try {
			const doc = (begin: number, text: string) =>
				`<tt xmlns="http://www.w3.org/ns/ttml"><body begin="${begin}s" end="${begin + 0.4}s"><p>${text}</p></body></tt>`;
			const group = open(0);
			group.push(object(doc(0, "one")));
			await settle();
			expect(drawn.at(-1)).toEqual(["one"]);

			group.push(object(doc(0.4, "two")));
			await settle();
			expect(drawn.at(-1)).toEqual(["one", "two"]);
		} finally {
			close();
		}
	});
});
