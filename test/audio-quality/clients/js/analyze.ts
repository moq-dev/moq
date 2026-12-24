/**
 * Reduces one row of a run directory to `<tag>.summary.json`, and prints it.
 *
 * Reads what the row left: `<tag>.ndjson` and `<tag>.page.json` from the driver, and the shaper's log,
 * exit status, and start from run.sh. A row shaped by a profile file whose downlink rate steps, as the
 * A/V rows are, names it with `--shaper-profile`, and its video is graded against those steps.
 * `--ladder` names what an A/V row's publisher encoded, for the bitrates its catalog leaves out.
 *
 *     bun analyze.ts --run <run dir> --row <tag> [--warmup 5] [--shaper-profile <profile.toml>] [--ladder <ladder.json>]
 *
 * @module
 */
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { parseArgs } from "node:util";
import { analyze } from "./src/analyze.ts";
import {
	type Encoded,
	type Environment,
	METRICS,
	type Ms,
	parseRow,
	type RateStep,
	type Sample,
	type Shaper,
	type ShaperCounters,
	STAGES,
	type Void,
} from "./src/schema.ts";

const { values } = parseArgs({
	options: {
		run: { type: "string" },
		row: { type: "string" },
		warmup: { type: "string", default: "5" },
		"shaper-profile": { type: "string" },
		ladder: { type: "string" },
	},
});
if (!values.run || !values.row) {
	console.error(
		"usage: analyze.ts --run <run dir> --row <tag> [--warmup 5] [--shaper-profile <profile.toml>] [--ladder <ladder.json>]",
	);
	process.exit(2);
}
const run = values.run;
const tag = values.row;
const read = (file: string) => {
	const path = join(run, file);
	return existsSync(path) ? readFileSync(path, "utf8") : undefined;
};

const samples: Sample[] = (read(`${tag}.ndjson`) ?? "")
	.split("\n")
	.filter((line) => line.trim() !== "")
	.map((line) => JSON.parse(line) as Sample);

const page = JSON.parse(read(`${tag}.page.json`) ?? "null") as {
	environment?: Environment;
	notes: string[];
	voids: Void[];
} | null;

/** The shaper prints its seed at start and its counters at exit; run.sh records the exit status. */
function shaperOf(): Shaper | null {
	const log = read(`shaper-${tag}.log`);
	const status = read(`shaper-${tag}.status`);
	if (log === undefined || status === undefined) return null;
	const counters = (direction: "up" | "down"): ShaperCounters | null => {
		const match = log.match(
			new RegExp(
				`${direction}: (\\d+) packets, (\\d+) lost, (\\d+) overflowed, (\\d+) throttled, (\\d+) delayed, (\\d+) reordered(?:, (\\d+) dropped at the socket)?`,
			),
		);
		if (!match) return null;
		const [packets, lost, overflowed, throttled, delayed, reordered] = match.slice(1, 7).map(Number) as number[];
		const socketDropped = match[7] === undefined ? null : Number(match[7]);
		return { packets, lost, overflowed, throttled, delayed, reordered, socketDropped } as ShaperCounters;
	};
	const seed = log.match(/seed (\d+)/)?.[1];
	return {
		seed: seed === undefined ? null : Number(seed),
		status: Number.parseInt(status, 10),
		up: counters("up"),
		down: counters("down"),
	};
}

/** A profile duration as moq-shaper's TOML writes one: whole `ms` or `s`. */
function duration(text: string): Ms {
	const match = text.match(/^(\d+)(ms|s)$/);
	if (!match) throw new Error(`unsupported profile duration ${JSON.stringify(text)}: write whole ms or s`);
	return Number(match[1]) * (match[2] === "s" ? 1000 : 1);
}

/**
 * The profile's downlink rate over the run, on the viewer clock. Its steps are timed from shaper
 * startup, which run.sh stamps on the Unix epoch once the shaper is bound; the page's time origin is
 * on the same epoch.
 */
function scheduleOf(path: string | undefined, timeOrigin: Ms | undefined): RateStep[] {
	if (path === undefined) return [];
	type Profile = {
		down?: { rate?: { bits_per_second: number }; steps?: { at: string; bits_per_second?: number }[] };
	};
	const profile = Bun.TOML.parse(readFileSync(path, "utf8")) as Profile;
	const initial = profile.down?.rate?.bits_per_second;
	// Profiles without a downlink rate limit (e.g. Wi-Fi jitter) have no ABR rate steps to grade.
	if (initial === undefined) return [];
	const start = read(`shaper-${tag}.start`);
	if (start === undefined) throw new Error(`shaper-${tag}.start is missing, so ${path}'s steps cannot be placed`);
	// A page that never reported is void already, with nothing to grade against the steps.
	if (timeOrigin === undefined) return [];
	const origin = Number.parseInt(start, 10) - timeOrigin;
	const steps: RateStep[] = [{ at: origin, bps: initial }];
	for (const step of profile.down?.steps ?? []) {
		if (step.bits_per_second === undefined) continue;
		steps.push({ at: origin + duration(step.at), bps: step.bits_per_second });
	}
	return steps;
}

const summary = analyze({
	row: parseRow(tag),
	samples,
	environment: page?.environment,
	voids: page?.voids ?? [{ assertion: "driver", detail: "left no page report" }],
	notes: page?.notes ?? [],
	shaper: shaperOf(),
	schedule: scheduleOf(values["shaper-profile"], page?.environment?.timeOrigin),
	encoded: values.ladder === undefined ? undefined : (JSON.parse(readFileSync(values.ladder, "utf8")) as Encoded),
	warmupMs: Number.parseFloat(values.warmup) * 1000,
});
await Bun.write(join(run, `${tag}.summary.json`), JSON.stringify(summary, null, 1));

const lines = [`## ${tag}`, "", `window ${summary.windowMs} ms after a ${summary.warmupMs} ms warmup`, ""];
if (summary.voids.length > 0) {
	lines.push(`**void**: ${summary.voids.map((v) => `${v.assertion} (${v.detail})`).join("; ")}`, "");
}
lines.push("| metric | unit | clock | aggregation | value |", "|---|---|---|---|---|");
for (const [name, spec] of Object.entries(METRICS)) {
	for (const aggregation of spec.aggregations) {
		lines.push(
			`| ${name} | ${spec.unit} | ${spec.clock} | ${aggregation} | ${summary.metrics[`${name}_${aggregation}`] ?? "n/a"} |`,
		);
	}
}
lines.push(
	"",
	"| stage | ms | source |",
	"|---|---|---|",
	...STAGES.map((s) => `| ${s} | ${summary.stages[s].ms ?? "n/a"} | ${summary.stages[s].source} |`),
);
const shaper = summary.shaper;
if (shaper) {
	lines.push(
		"",
		`shaper seed ${shaper.seed} exit ${shaper.status}: up ${JSON.stringify(shaper.up)} down ${JSON.stringify(shaper.down)}`,
	);
}
if (summary.notes.length > 0) lines.push("", "notes:", ...summary.notes.slice(0, 20).map((n) => `- ${n}`));
console.log(lines.join("\n"));
