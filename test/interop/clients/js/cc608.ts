/**
 * CEA-608 captions end to end, driven by `test/cc608/run.sh`: the import extracts the fixture's
 * caption SEI into a `cea608` text track for channel CC1 in both catalogs, and a
 * `<moq-watch captions="...">` selecting that track draws the fixture's caption text on its grid
 * while the matching pictures play.
 *
 * `--catalog msf` has the player read the MSF catalog, which carries no `channel`, instead of the
 * hang one. `--tail` checks the clip that ends with its last caption up instead. `--page` points the same check at a page that already holds the player.
 *
 * @module
 */
import { readFileSync } from "node:fs";
import { parseArgs } from "node:util";
import type MoqWatch from "@moq/watch/element";
import { check, finishTraces, launch, open, pageUrl, serve, throwPageErrors } from "./harness";

const { values } = parseArgs({
	options: {
		url: { type: "string" },
		page: { type: "string" },
		broadcast: { type: "string", default: "cc608.hang" },
		hang: { type: "string" },
		msf: { type: "string" },
		catalog: { type: "string", default: "hang" },
		tail: { type: "boolean", default: false },
		// The version the player speaks. Only lite-07 and moq-transport carry the starts the publisher
		// skipped through each caption pause.
		version: { type: "string", default: "moq-lite-07" },
	},
});
if (!values.url && !values.page) throw new Error("cc608.ts requires --url or --page");

// The test/cc608 injector's default script, in seconds within the fixture's 30 s loop, rows joined by `|`.
// The last two are roll-up rows, the second rolling up beneath the first after a pause longer than a
// group, which only a decoder that kept its state through the pause still shows.
const LOOP = 30;
const CUES = [
	{ start: 2, end: 5, text: "Four score and seven years ago|our fathers brought forth" },
	{ start: 7, end: 10, text: "on this continent, a new nation,|conceived in Liberty," },
	{ start: 12, end: 15, text: "and dedicated to the proposition|that all men are created equal." },
	{ start: 17, end: 19.5, text: "Abraham Lincoln, 1863" },
	{ start: 22, end: 25, text: "Now we are engaged" },
	{ start: 25, end: 28, text: "Now we are engaged|in a great civil war," },
];
// The last caption of the `--tail` clip, which nothing erases before the clip ends.
const TAIL = { start: 20, end: 30, text: "It is altogether fitting" };
// The grid follows the painted frame, so a sample taken this close to a cue edge may see either side.
const EDGE = 0.5;

/** What the grid showed at a painted frame's position in the loop. */
type Sample = { at: number; text: string };

// Each catalog lists exactly one CC1 caption track in the `cea608` format; returns each one's track name.
function checkCatalogs(hang: string, msf: string | undefined): { hang: string; msf?: string } {
	type Text = { format?: string; role?: string; label?: string; channel?: string; track?: string };
	type Hang = { text?: { renditions?: Record<string, Text> } };
	const renditions = Object.entries((JSON.parse(readFileSync(hang, "utf8")) as Hang).text?.renditions ?? {});
	const cc1 = renditions.filter(([, text]) => text.format === "cea608" && text.channel === "CC1");
	check(cc1.length === 1, "hang catalog lists one cea608 track for channel CC1", () => readFileSync(hang, "utf8"));
	const [name, config] = cc1[0];
	check(config.role === "caption", "hang CC1 track is a caption", () => JSON.stringify(config));
	check(config.label === "CC1", "hang CC1 track's default label is CC1", () => JSON.stringify(config));
	if (!msf) return { hang: config.track ?? name };
	type Msf = { tracks?: { name?: string; role?: string; codec?: string; label?: string; channel?: string }[] };
	const tracks = (JSON.parse(readFileSync(msf, "utf8")) as Msf).tracks ?? [];
	const found = tracks.filter((t) => t.codec === "cea608" && t.label === "CC1" && t.role === "caption");
	check(found.length === 1, "MSF catalog lists one cea608 CC1 caption track", () => readFileSync(msf, "utf8"));
	check(found[0].channel === undefined, "MSF CC1 track carries no channel", () => JSON.stringify(found[0]));
	return { hang: config.track ?? name, msf: found[0].name };
}

// Each cue must be on screen, word for word, through its middle, and the gaps between cues blank.
function checkSamples(samples: Sample[]): void {
	const at = (from: number, to: number) => samples.filter((s) => s.at >= from + EDGE && s.at <= to - EDGE);
	const shown = (s: Sample[]) => [...new Set(s.map((x) => x.text))].join(" / ");
	for (const [i, cue] of CUES.entries()) {
		const gap = at(CUES[i - 1]?.end ?? 0, cue.start);
		check(
			gap.every((s) => s.text === ""),
			`gap before cue ${i + 1} blank`,
			() => `saw "${shown(gap)}"`,
		);
		const during = at(cue.start, cue.end);
		check(during.length > 0, `cue ${i + 1} sampled`, () => `no painted frame in ${cue.start}-${cue.end} s`);
		check(
			during.every((s) => s.text === cue.text),
			`cue ${i + 1} text`,
			() => `want "${cue.text}", saw "${shown(during)}"`,
		);
	}
}

// The final caption must be on screen, word for word, from its start until the clip ends, then gone.
function checkTail(samples: Sample[]): void {
	const during = samples.filter((s) => s.at >= TAIL.start + EDGE && s.at <= TAIL.end - EDGE);
	check(
		during.some((s) => s.at >= TAIL.end - 2 * EDGE),
		"final caption sampled to its end",
		() => `last painted frame at ${samples.at(-1)?.at} s`,
	);
	check(
		during.every((s) => s.text === TAIL.text),
		"final caption held",
		() => `want "${TAIL.text}", saw "${[...new Set(during.map((s) => s.text))].join(" / ")}"`,
	);
	check(samples.at(-1)?.text === "", "final caption gone after the end", () => `saw "${samples.at(-1)?.text}"`);
}

const names = values.hang ? checkCatalogs(values.hang, values.msf) : undefined;
const msfRender = values.catalog === "msf";
const track = msfRender ? names?.msf : names?.hang;
if (!values.page && !track) throw new Error("cc608.ts requires --hang (and --msf for --catalog msf) with --url");

const server = values.page ? undefined : serve();
const browser = await launch();
let failed = true;
try {
	const url =
		values.page ??
		pageUrl(server?.origin ?? "", "subscribe", {
			url: values.url ?? "",
			broadcast: values.broadcast ?? "cc608.hang",
			muted: "true",
			visible: "always",
			captions: track ?? "",
			...(msfRender ? { "catalog-format": "msf" } : {}),
			versions: values.version ?? "moq-lite-07",
		});
	const [page, errors] = await open(browser, url, "cc608", true);

	// The player must select the CC1 track out of its catalog, through the ordinary text path.
	await page.waitForFunction(
		() => {
			const watch = document.querySelector("moq-watch") as MoqWatch | null;
			return watch?.text.out.config.peek()?.format === "cea608";
		},
		undefined,
		{ timeout: 30_000 },
	);

	// One full loop, from the first loop start the player sees. A pop-on caption is loaded before it
	// shows, so a player that joins partway through one has nothing to draw until the next.
	const samples: Sample[] = await page.evaluate(
		async ({ loop, tail }) => {
			const watch = document.querySelector("moq-watch") as MoqWatch;
			const grid = () => [...watch.querySelectorAll("div")].find((el) => el.style.gridTemplateRows !== "");
			const out: { at: number; text: string }[] = [];
			const deadline = performance.now() + 3 * loop * 1000;
			let previous: number | undefined;
			let end: number | undefined;
			while (performance.now() < (end ?? deadline)) {
				await new Promise(requestAnimationFrame);
				const timestamp = watch.renderer.out.timestamp.peek();
				if (!timestamp) continue;
				const at = (timestamp.asMillis() / 1000) % loop;
				if (end === undefined && previous !== undefined && at < previous) end = performance.now() + loop * 1000;
				previous = at;
				// The clip plays once: sample from the start, and past its last frame.
				if (tail && end === undefined && at > tail - 0.5) end = performance.now() + 3000;
				if (end === undefined && !tail) continue;
				const rows = [...(grid()?.children ?? [])].map((row) => (row.textContent ?? "").trim());
				out.push({ at, text: rows.filter(Boolean).join("|") });
			}
			return out;
		},
		{ loop: LOOP, tail: values.tail ? TAIL.end : undefined },
	);
	if (values.tail) checkTail(samples);
	else checkSamples(samples);
	// A pause in the captions is a run of starts the publisher skipped, not a loss.
	const gaps = errors.warnings.filter((warning) => /^skipping (?!slow)\S+ groups:/.test(warning));
	check(gaps.length === 0, "no caption pause read as a gap", () => gaps.join("\n"));
	throwPageErrors(errors);
	console.log(
		values.tail
			? `cc608: the final caption drawn until its track's end over ${samples.length} frames`
			: `cc608: cea608 CC1 track in the ${values.catalog} catalog and ${CUES.length} cues drawn on time over ${samples.length} frames`,
	);
	failed = false;
} finally {
	await finishTraces(failed);
	await browser.close();
	server?.stop();
}
