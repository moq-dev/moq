/**
 * Replays the recorded traces through the player's consumer and ring, and writes each row the way
 * `driver.ts` writes a browser row, so `analyze.ts` reduces both alike.
 *
 * The player half is `js/watch/src/audio/replay.test-util.ts`: the real container consumer and ring on a
 * simulated clock, at the delay a real `Sync` resolves from the playout target it measures, rendered
 * through the worklet's own fades and comfort noise. This half reads its quanta through the same
 * classifier, click detector, and peak meter the page's output tap runs, and samples the ring
 * every 250 ms of simulated time, as the probe samples a page. Every profile is the trace's name at
 * the "auto" delay a viewer gets by default.
 *
 *     bun replay.ts --traces ../../traces --profiles relay-bbb --codecs aac --list
 *     bun replay.ts --traces ../../traces --out <run dir>
 *
 * `--list` prints the row tags; otherwise it writes `<tag>.ndjson` and `<tag>.page.json` per row.
 *
 * @module
 */
import { readdirSync, readFileSync } from "node:fs";
import { basename, join } from "node:path";
import { parseArgs } from "node:util";
import type * as Catalog from "@moq/hang/catalog";
import { Detector } from "./src/clicks.ts";
import { Peak } from "./src/peak.ts";
import { classify, Ledger } from "./src/quantum.ts";
import {
	type Environment,
	type Row,
	rowKey,
	SAMPLE_INTERVAL_MS,
	type Sample,
	SILENCE_RMS,
	type Stall,
	type Trace,
	traceCodec,
} from "./src/schema.ts";

const { values } = parseArgs({
	options: {
		traces: { type: "string" },
		profiles: { type: "string" },
		codecs: { type: "string", default: "opus,aac" },
		out: { type: "string" },
		list: { type: "boolean", default: false },
	},
});
if (!values.traces || (!values.list && !values.out)) {
	console.error("usage: replay.ts --traces DIR [--profiles a,b] [--codecs c] (--list | --out DIR)");
	process.exit(2);
}
const dir = values.traces;
const split = (list: string) => list.split(",").filter((s) => s !== "");

const traces = readdirSync(dir)
	.filter((f) => f.endsWith(".json"))
	.sort()
	.map((f) => ({ profile: basename(f, ".json"), trace: JSON.parse(readFileSync(join(dir, f), "utf8")) as Trace }));
const profiles = values.profiles === undefined ? undefined : split(values.profiles);
const codecs = split(values.codecs);
const selectors: [string, string[], string[]][] = [
	["profile", profiles ?? [], traces.map((t) => t.profile)],
	["codec", codecs, ["opus", "aac"]],
];
for (const [name, list, known] of selectors) {
	const unknown = list.find((v) => !known.includes(v));
	if (unknown !== undefined) {
		console.error(`unknown ${name} '${unknown}' (known: ${known.join(", ")})`);
		process.exit(2);
	}
}

const rows: { row: Row; trace: Trace }[] = [];
for (const { profile, trace } of traces) {
	if (trace.version !== 4) throw new Error(`${profile}: trace version ${trace.version}, expected 4`);
	const codec = traceCodec(trace);
	if (profiles && !profiles.includes(profile)) continue;
	if (!codecs.includes(codec)) continue;
	rows.push({ row: { runtime: "replay", codec, rate: trace.config.sampleRate, profile }, trace });
}

if (values.list) {
	for (const { row } of rows) console.log(rowKey(row));
	process.exit(0);
}
const out = values.out as string;

// Loaded only to play: listing runs before `run.sh` has installed the workspace the player needs.
const { replay } = await import("../../../../js/watch/src/audio/replay.test-util.ts");

/** What a sample reads from the latest quantum. */
interface Reading {
	at: number;
	/** Unset in a declared silence, where the playhead holds at the end of what was said. */
	timestamp: number | undefined;
	clock?: number;
	stalled: boolean;
	delay: number;
	underruns: number;
	skips: number;
	trimmed: number;
	accelerated: number;
}

for (const { row, trace } of rows) {
	const tag = rowKey(row);
	const rate = row.rate;

	const ledger = new Ledger(rate, SILENCE_RMS);
	const detector = new Detector({ rate });
	const peak = new Peak();
	const samples: Sample[] = [];
	let stalls: Stall[] = [];
	let stalled = true;
	let frame = 0;
	let next = SAMPLE_INTERVAL_MS;

	// The consumer's warnings, as the page's probe keeps a browser row's console.
	const notes: string[] = [];
	const warn = console.warn;
	console.warn = (...args: unknown[]) => {
		if (notes.length < 200) notes.push(args.map(String).join(" ").slice(0, 200));
	};

	const arrivals = trace.arrivals.map(([at, timestamp, group, duration, end]) => ({
		at,
		timestamp,
		group,
		duration,
		end,
	}));
	const sample = (quantum: Reading) => {
		const gaps = ledger.take();
		samples.push({
			at: quantum.at,
			render: quantum.at,
			timestamp: quantum.timestamp,
			clock: quantum.clock,
			stalled: quantum.stalled,
			delay: quantum.delay,
			playerUnderruns: quantum.underruns,
			playerSkips: quantum.skips,
			trimmed: quantum.trimmed,
			accelerated: quantum.accelerated,
			quanta: ledger.counts.quanta,
			quiet: ledger.counts.quiet,
			clicks: detector.clicks,
			buzz: (detector.buzz / rate) * 1000,
			clipped: peak.clipped,
			truePeak: peak.take(),
			gaps: gaps.length > 0 ? gaps : undefined,
			stalls: stalls.length > 0 ? stalls : undefined,
		});
		stalls = [];
	};

	const quanta = replay(arrivals, {
		rate,
		delay: "auto",
		config: trace.config as unknown as Catalog.AudioConfig,
		duration: trace.duration,
	});
	let last: Reading | undefined;
	for await (const quantum of quanta) {
		// The render clock is the simulated one: the trace's `at`, which starts at zero. What went missing
		// is the ring's own count; what the listener heard, the rendered quantum.
		ledger.add(frame, quantum.output.length, classify([quantum.rendered], quantum.output.length, quantum.missing));
		detector.push([quantum.rendered]);
		peak.push([quantum.rendered], quantum.rendered.length);
		frame += quantum.output.length;
		if (quantum.stalled !== stalled) {
			stalled = quantum.stalled;
			stalls.push({ at: quantum.at, stalled });
		}
		last = {
			at: quantum.at,
			timestamp: quantum.silent ? undefined : quantum.timestamp,
			clock: quantum.clock,
			stalled: quantum.stalled,
			delay: quantum.delay,
			underruns: quantum.underruns,
			skips: quantum.skips,
			trimmed: quantum.trimmed,
			accelerated: quantum.accelerated,
		};

		if (quantum.at >= next) {
			next += SAMPLE_INTERVAL_MS;
			sample(last);
		}
	}
	// A trace that ends inside a gap still counts it.
	ledger.finish();
	if (last) sample(last);
	console.warn = warn;

	const environment: Environment = {
		transport: trace.transport,
		codec: trace.config.codec,
		rate,
		jitter: trace.config.jitter,
		contextRate: rate,
	};
	await Bun.write(join(out, `${tag}.ndjson`), `${samples.map((s) => JSON.stringify(s)).join("\n")}\n`);
	await Bun.write(join(out, `${tag}.page.json`), JSON.stringify({ environment, notes, voids: [] }, null, 1));
	console.log(`${tag}: ${samples.length} samples, settling at a ${Math.round(last?.delay ?? 0)} ms target`);
}
