/**
 * TTML captions end to end, driven by `test/ttml/run.sh`: the import turns the fixture's fMP4
 * `stpp` track into a `ttml` text track in both catalogs, and a `<moq-watch captions="...">`
 * selecting that track draws the fixture's caption text while its pictures play.
 *
 * `--catalog msf` has the player read the MSF catalog instead of the hang one.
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
		broadcast: { type: "string", default: "ttml.hang" },
		hang: { type: "string" },
		msf: { type: "string" },
		catalog: { type: "string", default: "hang" },
	},
});
if (!values.url || !values.hang || !values.msf) throw new Error("ttml.ts requires --url, --hang and --msf");

// The `just pub ttml` fixture: in each 10 s period k, "Caption k" shows from 2 s and gains a second
// line from 4 s to 6 s; the rest of the period is blank.
const PERIOD = 10;
const expected = (at: number): string => {
	const k = Math.floor(at / PERIOD);
	const t = at - k * PERIOD;
	if (t >= 2 && t < 4) return `Caption ${k}`;
	if (t >= 4 && t < 6) return `Caption ${k}/second line`;
	return "";
};
// The overlay follows the painted frame, so a sample this close to a cue edge may see either side.
const EDGE = 0.5;
const near = (at: number) => [2, 4, 6, 10].some((edge) => Math.abs((at % PERIOD) - (edge % PERIOD)) < EDGE);
// How long to sample, from the first drawn caption: two periods.
const WINDOW = 2 * PERIOD;

// Each catalog lists exactly one ttml track; returns each one's track name.
function checkCatalogs(hang: string, msf: string): { hang: string; msf: string } {
	type Text = { format?: string; lang?: string; container?: { kind?: string }; track?: string };
	type Hang = { text?: { renditions?: Record<string, Text> } };
	const renditions = Object.entries((JSON.parse(readFileSync(hang, "utf8")) as Hang).text?.renditions ?? {});
	const ttml = renditions.filter(([, text]) => text.format === "ttml");
	check(ttml.length === 1, "hang catalog lists one ttml track", () => readFileSync(hang, "utf8"));
	const [name, config] = ttml[0];
	// The fixture's mdhd says "eng"; the import publishes it as BCP-47.
	check(config.lang === "en", "hang ttml track keeps the source language", () => JSON.stringify(config));
	check(config.container?.kind === "legacy", "hang ttml track is unwrapped", () => JSON.stringify(config));
	type Msf = { tracks?: { name?: string; codec?: string; packaging?: string; lang?: string }[] };
	const tracks = (JSON.parse(readFileSync(msf, "utf8")) as Msf).tracks ?? [];
	const found = tracks.filter((t) => t.codec === "ttml");
	check(found.length === 1, "MSF catalog lists one ttml track", () => readFileSync(msf, "utf8"));
	check(found[0].packaging === "legacy", "MSF ttml track is legacy", () => JSON.stringify(found[0]));
	check(found[0].lang === "en", "MSF ttml track keeps the source language", () => JSON.stringify(found[0]));
	return { hang: config.track ?? name, msf: found[0].name ?? "" };
}

const names = checkCatalogs(values.hang, values.msf);
const msfRender = values.catalog === "msf";
const server = serve();
const browser = await launch();
let failed = true;
try {
	const url = pageUrl(server.origin, "subscribe", {
		url: values.url,
		broadcast: values.broadcast ?? "ttml.hang",
		muted: "true",
		visible: "always",
		captions: msfRender ? names.msf : names.hang,
		...(msfRender ? { "catalog-format": "msf" } : {}),
		versions: "moq-lite-07",
	});
	const [page, errors] = await open(browser, url, "ttml", true);

	await page.waitForFunction(
		() => (document.querySelector("moq-watch") as MoqWatch | null)?.text.out.config.peek()?.format === "ttml",
		undefined,
		{ timeout: 30_000 },
	);

	// What the TTML overlay shows at each painted frame, from the first caption drawn for `window` s.
	// `bottom` is the lowest cue box's bottom edge, as a fraction of the overlay's height.
	const samples: { at: number; text: string; bottom?: number }[] = await page.evaluate(async (window) => {
		const watch = document.querySelector("moq-watch") as MoqWatch;
		const out: { at: number; text: string; bottom?: number }[] = [];
		const deadline = performance.now() + 60_000;
		let end: number | undefined;
		while (performance.now() < (end ?? deadline)) {
			await new Promise(requestAnimationFrame);
			const timestamp = watch.renderer.out.timestamp.peek();
			if (!timestamp) continue;
			const cues = [...watch.querySelectorAll<HTMLElement>('[part="cue"]')];
			const lines = cues.map((cue) => (cue.textContent ?? "").trim().replaceAll("\n", "/"));
			const text = lines.filter(Boolean).join("|");
			let bottom: number | undefined;
			for (const cue of cues) {
				const box = cue.closest<HTMLElement>('[part="cue-display"]');
				const overlay = cue.closest<HTMLElement>('[part="captions"]');
				if (!box || !overlay || overlay.clientHeight === 0) continue;
				const edge =
					(box.getBoundingClientRect().bottom - overlay.getBoundingClientRect().top) / overlay.clientHeight;
				bottom = Math.max(bottom ?? 0, edge);
			}
			if (end === undefined && text) end = performance.now() + window * 1000;
			if (end !== undefined) out.push({ at: timestamp.asMillis() / 1000, text, bottom });
		}
		return out;
	}, WINDOW);

	check(samples.length > 0, "a caption was drawn", () => "no caption within 60 s");
	const checked = samples.filter((s) => !near(s.at));
	const wrong = checked.filter((s) => s.text !== expected(s.at));
	check(
		wrong.length === 0,
		"each caption drawn word for word at its time, and blank between",
		// Each change of what was drawn, which shows a shifted or missing caption at a glance.
		() =>
			samples
				.filter((s, i) => i === 0 || s.text !== samples[i - 1].text)
				.map((s) => `${s.at.toFixed(2)} s: saw "${s.text}", want "${expected(s.at)}"`)
				.join("\n"),
	);
	// The fixture's region (ffmpeg's) has origin 0%, extent 97% and displayAlign after, so the caption
	// sits on its bottom edge, 97% of the way down.
	const placed = checked.filter((s) => s.text);
	const misplaced = placed.filter((s) => s.bottom === undefined || Math.abs(s.bottom - 0.97) > 0.02);
	check(placed.length > 0 && misplaced.length === 0, "each caption's bottom edge sits near 97% of the picture", () =>
		misplaced
			.slice(0, 5)
			.map((s) => `${s.at.toFixed(2)} s: bottom ${s.bottom?.toFixed(3)}`)
			.join("\n"),
	);
	const shown = new Set(checked.map((s) => s.text).filter(Boolean));
	check(shown.size >= 2, "both lines of a caption drawn", () => [...shown].join(" / "));
	throwPageErrors(errors);
	console.log(`ttml: ttml track in the ${values.catalog} catalog drawn on time over ${samples.length} frames`);
	failed = false;
} finally {
	await finishTraces(failed);
	await browser.close();
	server.stop();
}
