/**
 * Grades a run's summaries against `budgets.json`, prints the table, and writes `grade.md`.
 *
 * Outside the report-only listening lane, every budget value is a ceiling on one `<metric>_<aggregation>` key, except on a replay row, which
 * is deterministic and so budgets exactly what it measures. Under `--enforce` a run fails on any of: a
 * value over its ceiling, a replay value that differs from its budget in either direction, a budgeted
 * value the run never measured, a void row, or a row with no budget at all. Each of those would
 * otherwise read as a pass while grading nothing.
 *
 *     bun grade.ts --run <run dir> --budgets <budgets.json> [--listen] [--enforce]
 *
 * @module
 */
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { parseArgs } from "node:util";
import { type Budgets, METRIC_KEYS, type Row, rowKey, type Summary } from "./src/schema.ts";
import type { Perceptual } from "./src/visqol.ts";

const { values } = parseArgs({
	options: {
		run: { type: "string" },
		listen: { type: "boolean" },
		budgets: { type: "string" },
		enforce: { type: "boolean", default: false },
	},
});
if (!values.run || !values.budgets) {
	console.error("usage: grade.ts --run <run dir> --budgets <budgets.json> [--listen] [--enforce]");
	process.exit(2);
}
const run = values.run;

const budgets = JSON.parse(readFileSync(values.budgets, "utf8")) as Budgets;
// Listening rows never feed natural pauses into the tone budgets or enforcement.
if (values.listen) {
	const rows = JSON.parse(readFileSync(join(run, "listen/visqol.json"), "utf8")) as Perceptual[];
	const lines = [
		"ViSQOL v3 (report only)",
		"",
		"| row | MOS-LQO | scored ms | coverage | trimmed ms | floor |",
		"|---|---|---|---|---|---|",
	];
	for (const row of rows) {
		const floor = budgets.mosFloors?.[row.tag];
		const verdict = floor === undefined ? "-" : row.mos === null ? "unmeasured" : row.mos < floor ? "below" : "met";
		const duration = row.windowMs + row.trimmedMs;
		const coverage = duration > 0 ? row.scoredMs / duration : 0;
		lines.push(
			`| ${row.tag} | ${row.mos?.toFixed(3) ?? "n/a"} | ${Math.round(row.scoredMs)} | ${(100 * coverage).toFixed(1)}% | ${Math.round(row.trimmedMs)} | ${verdict} ${floor ?? ""} |`,
		);
	}
	const report = lines.join("\n");
	console.log(report);
	await Bun.write(join(run, "grade.md"), `${report}\n`);
	process.exit(0);
}
const summaries = readdirSync(run)
	.filter((f) => f.endsWith(".summary.json"))
	.sort()
	.map((f) => JSON.parse(readFileSync(join(run, f), "utf8")) as Summary);
if (summaries.length === 0) {
	console.error(`error: no summaries in ${run}`);
	process.exit(1);
}

/** A budget applies to exactly one matrix cell, matched on the whole row. */
const budgetFor = (row: Row) =>
	budgets.rows.find(
		(b) => b.runtime === row.runtime && b.codec === row.codec && b.rate === row.rate && b.profile === row.profile,
	);

const failures: string[] = [];
for (const summary of summaries) {
	const key = rowKey(summary.row);
	const budget = budgetFor(summary.row);
	if (!budget) {
		failures.push(`${key}: no budget`);
		continue;
	}
	for (const v of summary.voids) failures.push(`${key}: void, ${v.assertion} (${v.detail})`);
	if (summary.voids.length > 0) continue;
	for (const metric of METRIC_KEYS) {
		const ceiling = budget[metric];
		if (typeof ceiling !== "number") continue;
		const value = summary.metrics[metric];
		if (value === null || value === undefined) failures.push(`${key}: ${metric} unmeasured, ceiling ${ceiling}`);
		else if (summary.row.runtime === "replay" && value !== ceiling)
			failures.push(`${key}: ${metric} ${value} != ${ceiling}, a replay budgets exactly what it measures`);
		else if (value > ceiling) failures.push(`${key}: ${metric} ${value} > ${ceiling}`);
	}
}

/** The columns a reader scans first: what the listener would have noticed, and the delay paid for it. */
const COLUMNS: [string, string][] = [
	["player underruns/min", "player_underruns_per_min"],
	["player skips/min", "player_skips_per_min"],
	["underruns/min", "underruns_per_min"],
	["short/min", "short_quanta_per_min"],
	["episodes/min", "underrun_episodes_per_min"],
	["gap ms/min", "underrun_ms_per_min"],
	["trimmed ms/min", "trimmed_ms_per_min"],
	["accelerated ms/min", "accelerated_ms_per_min"],
	["clicks/min", "clicks_per_min"],
	["buzz ms", "buzz_ms_total"],
	["stalled", "stalled_share"],
	["silence", "silence_share"],
	["A/V lag p50", "av_lag_ms_p50"],
	["A/V lag p95", "av_lag_ms_p95"],
	["recover ms", "recover_ms_max"],
	["target p95", "target_ms_p95"],
	["converge ms", "converge_ms_last"],
];

/** What a viewer of the A/V rows saw of the picture, and how the ladder followed the rate. */
const VIDEO_COLUMNS: [string, string][] = [
	["freezes/min", "video_freezes_per_min"],
	["freeze ms", "video_freeze_ms_total"],
	["longest freeze ms", "video_freeze_ms_max"],
	["cadence p95", "video_cadence_ms_p95"],
	["cadence max", "video_cadence_ms_max"],
	["bursts/min", "video_bursts_per_min"],
	["late/min", "video_late_per_min"],
	["video skew p5", "video_skew_ms_p5"],
	["video skew p50", "video_skew_ms_p50"],
	["video skew p95", "video_skew_ms_p95"],
	["video recover ms", "video_recover_ms_max"],
	["downgrade ms", "video_downgrade_ms_max"],
	["upgrade ms", "video_upgrade_ms_max"],
	["switches", "video_switches_total"],
	["reversals/step", "video_reversals_max"],
];

const table = (columns: [string, string][], rows: Summary[]) => [
	`| row | ${columns.map(([label]) => label).join(" | ")} | void |`,
	`|---|${columns.map(() => "---|").join("")}---|`,
	...rows.map(
		(s) =>
			`| ${rowKey(s.row)} | ${columns.map(([, k]) => s.metrics[k] ?? "n/a").join(" | ")} | ${s.voids.map((v) => v.assertion).join(",") || "-"} |`,
	),
];

// Only the rows that put up a picture get the video table.
const pictured = summaries.filter((s) => s.metrics.video_freezes_total !== null);
const lines = [
	...table(COLUMNS, summaries),
	...(pictured.length > 0 ? ["", ...table(VIDEO_COLUMNS, pictured)] : []),
	"",
	...(failures.length > 0 ? ["failures:", ...failures.map((f) => `- ${f}`)] : ["within budget"]),
];
const report = lines.join("\n");
console.log(report);
await Bun.write(join(run, "grade.md"), `${report}\n`);

if (!values.enforce) {
	if (failures.length > 0) console.log("\nreporting only: pass --enforce to fail on these");
	process.exit(0);
}
process.exit(failures.length > 0 ? 1 : 0);
