/**
 * WebVTT captions end to end, driven by `test/webvtt/run.sh`: the import carries the fixture's
 * `wvtt` track as a `vtt` text track in the `legacy` container on both catalogs, and a
 * `<moq-watch captions="...">` selecting it draws each cue on time with its styling, placement and
 * region, while a hostile payload builds no element.
 *
 * `--cues` is the cue list the fixture generator wrote, so both sides read one source of truth.
 * `--catalog msf` has the player read the MSF catalog instead of the hang one. `--page` points the
 * same check at a page that already holds the player.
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
		broadcast: { type: "string", default: "webvtt.hang" },
		cues: { type: "string" },
		hang: { type: "string" },
		msf: { type: "string" },
		catalog: { type: "string", default: "hang" },
		version: { type: "string", default: "moq-lite-07" },
	},
});
if (!values.url && !values.page) throw new Error("webvtt.ts requires --url or --page");
if (!values.cues) throw new Error("webvtt.ts requires --cues");

type Expect = "bold" | "italic" | "top" | "vertical" | "region" | "voice" | "inert";
type Cue = { start: number; end: number; shows: string; expect: Expect[] };
const fixture = JSON.parse(readFileSync(values.cues, "utf8")) as { loop: number; cues: Cue[] };
const LOOP = fixture.loop;
const CUES = fixture.cues;
// The overlay follows the painted frame, so a sample this close to a cue edge may see either side.
const EDGE = 0.5;

/** What the overlay showed at a painted frame's position in the loop. */
type Sample = { at: number; text: string; seen: Expect[]; images: number };

// Each catalog lists exactly one `vtt` track in the `legacy` container; returns each one's name.
function checkCatalogs(hang: string, msf: string | undefined): { hang: string; msf?: string } {
	type Text = { format?: string; role?: string; lang?: string; container?: { kind?: string }; track?: string };
	type Hang = { text?: { renditions?: Record<string, Text> } };
	const renditions = Object.entries((JSON.parse(readFileSync(hang, "utf8")) as Hang).text?.renditions ?? {});
	const vtt = renditions.filter(([, text]) => text.format === "vtt");
	check(vtt.length === 1, "hang catalog lists one vtt track", () => readFileSync(hang, "utf8"));
	const [name, config] = vtt[0];
	check(config.container?.kind === "legacy", "hang vtt track is legacy", () => JSON.stringify(config));
	check(config.role === "caption", "hang vtt track is a caption", () => JSON.stringify(config));
	// The fixture's mdhd says "eng"; the import publishes it as BCP-47.
	check(config.lang === "en", "hang vtt track keeps its language", () => JSON.stringify(config));
	if (!msf) return { hang: config.track ?? name };
	type Msf = { tracks?: { name?: string; codec?: string; packaging?: string; role?: string }[] };
	const tracks = (JSON.parse(readFileSync(msf, "utf8")) as Msf).tracks ?? [];
	const found = tracks.filter((t) => t.codec === "vtt");
	check(found.length === 1, "MSF catalog lists one vtt track", () => readFileSync(msf, "utf8"));
	check(found[0].packaging === "legacy", "MSF vtt track is legacy", () => JSON.stringify(found[0]));
	return { hang: config.track ?? name, msf: found[0].name };
}

// Each cue must be drawn as written through its middle, with what it expects; gaps stay blank.
function checkSamples(samples: Sample[]): void {
	const at = (from: number, to: number) => samples.filter((s) => s.at >= from + EDGE && s.at <= to - EDGE);
	const shown = (s: Sample[]) => [...new Set(s.map((x) => `${x.text} [${x.seen.join(",")}]`))].join(" / ");
	check(
		samples.every((s) => s.images === 0),
		"no cue built an element outside the allowlist",
		() => shown(samples.filter((s) => s.images > 0)),
	);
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
			during.every((s) => s.text === cue.shows && cue.expect.every((e) => e === "inert" || s.seen.includes(e))),
			`cue ${i + 1} drawn as ${cue.expect.join(", ")}`,
			() => `want "${cue.shows}" [${cue.expect.join(",")}], saw "${shown(during)}"`,
		);
	}
	const tail = at(CUES.at(-1)?.end ?? 0, LOOP);
	check(
		tail.every((s) => s.text === ""),
		"gap after the last cue blank",
		() => `saw "${shown(tail)}"`,
	);
}

const names = values.hang ? checkCatalogs(values.hang, values.msf) : undefined;
const msfRender = values.catalog === "msf";
const track = msfRender ? names?.msf : names?.hang;
if (!values.page && !track) throw new Error("webvtt.ts requires --hang (and --msf for --catalog msf) with --url");

const server = values.page ? undefined : serve();
const browser = await launch();
let failed = true;
try {
	const url =
		values.page ??
		pageUrl(server?.origin ?? "", "subscribe", {
			url: values.url ?? "",
			broadcast: values.broadcast ?? "webvtt.hang",
			muted: "true",
			visible: "always",
			captions: track ?? "",
			...(msfRender ? { "catalog-format": "msf" } : {}),
			versions: values.version ?? "moq-lite-07",
		});
	const [page, errors] = await open(browser, url, "webvtt", true);

	await page.waitForFunction(
		() => {
			const watch = document.querySelector("moq-watch") as MoqWatch | null;
			return watch?.text.out.config.peek()?.format === "vtt";
		},
		undefined,
		{ timeout: 30_000 },
	);

	// One full loop, from the first loop start the player sees.
	const samples = (await page.evaluate(async (loop) => {
		const watch = document.querySelector("moq-watch") as MoqWatch;
		const out: { at: number; text: string; seen: string[]; images: number }[] = [];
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
			if (end === undefined) continue;

			const cues = [...watch.querySelectorAll<HTMLElement>('[part="cue"]')];
			const seen: string[] = [];
			for (const cue of cues) {
				const box = cue.closest<HTMLElement>('[part="cue-display"]');
				const overlay = cue.closest<HTMLElement>('[part="captions"]');
				if (cue.querySelector("b")?.textContent === "bold") seen.push("bold");
				if (cue.querySelector("i")?.textContent === "italic") seen.push("italic");
				if (cue.querySelector<HTMLElement>('[part="voice"]')?.title === "Alice") seen.push("voice");
				if (cue.closest('[part="region"]')?.getAttribute("data-id") === "speaker") seen.push("region");
				if (box?.hasAttribute("data-vertical")) seen.push("vertical");
				if (
					box &&
					overlay &&
					box.getBoundingClientRect().top - overlay.getBoundingClientRect().top < overlay.clientHeight * 0.3
				) {
					seen.push("top");
				}
			}
			const text = cues.map((cue) => cue.textContent ?? "").join("|");
			out.push({ at, text, seen, images: watch.querySelectorAll("img").length });
		}
		return out;
	}, LOOP)) as Sample[];
	checkSamples(samples);
	throwPageErrors(errors);
	console.log(
		`webvtt: vtt track in the ${values.catalog} catalog and ${CUES.length} cues drawn on time over ${samples.length} frames`,
	);
	failed = false;
} finally {
	await finishTraces(failed);
	await browser.close();
	server?.stop();
}
