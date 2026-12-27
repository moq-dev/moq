import { expect, test } from "bun:test";
import type { Transcript } from "@moq/hang/catalog";
import { createServer } from "./fixture-server";
import { launch } from "./harness";

// The overlay module as a data URL the page can import.
async function overlaySource(): Promise<string> {
	const bundle = await Bun.build({
		entrypoints: [`${import.meta.dir}/../../../../js/watch/src/text/transcript.ts`],
		target: "browser",
	});
	if (!bundle.success) throw new AggregateError(bundle.logs, "could not bundle the transcript overlay");
	return `data:text/javascript;base64,${Buffer.from(await bundle.outputs[0].text()).toString("base64")}`;
}

test("watch revises a transcript caption and highlights its words on the shifted playback clock", async () => {
	const source = await overlaySource();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		const seen = await page.evaluate(async (source) => {
			const { TranscriptOverlay } = (await import(
				source
			)) as typeof import("../../../../js/watch/src/text/transcript.ts");
			const root = document.createElement("div");
			const overlay = new TranscriptOverlay(root, 1024);
			const segment = { id: 2, start: 10, end: 11, final: false, text: "old" };
			const put = (revision: Transcript, arrival?: number) =>
				overlay.ingest(9n, new TextEncoder().encode(JSON.stringify(revision)), 10, arrival);
			put(segment, 10);
			overlay.render(10);
			const interim = root.textContent;
			put(
				{
					...segment,
					final: true,
					text: "<tag> hello!",
					speaker: 0,
					words: [
						{ text: "unmatched", start: 10, end: 10.5 },
						{ text: "hello", start: 10.5, end: 11 },
					],
				},
				14,
			);
			overlay.render(14.6);
			const final = [
				root.textContent,
				root.querySelector("tag") === null,
				root.querySelector("span")?.style.color,
			];
			overlay.render(15);
			const expired = root.textContent;
			put(segment);
			overlay.render(14);
			const firstPlayhead = root.textContent;
			overlay.render(15);
			return [interim, ...final, expired, firstPlayhead, root.textContent];
		}, source);
		expect(seen).toEqual(["old", "Speaker 1: <tag> hello!", true, "yellow", "", "old", ""]);
	} finally {
		await browser.close();
	}
}, 30_000);

test("watch highlights every word of a huge revision with a constant number of DOM nodes", async () => {
	const source = await overlaySource();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		const seen = await page.evaluate(async (source) => {
			const { TranscriptOverlay } = (await import(
				source
			)) as typeof import("../../../../js/watch/src/text/transcript.ts");
			const root = document.createElement("div");
			document.body.append(root);
			const overlay = new TranscriptOverlay(root, 1024);
			const encode = (revision: Transcript) => new TextEncoder().encode(JSON.stringify(revision));
			const count = 50_000;
			const words = Array.from({ length: count }, (_, i) => ({
				text: `w${i}`,
				start: i * 0.1,
				end: i * 0.1 + 0.05,
			}));
			const text = words.map((w) => w.text).join(" ");
			overlay.ingest(1n, encode({ id: 0, final: true, start: 0, end: count * 0.1, text, words }), 0, 0);

			const nodes = () => {
				const walker = document.createTreeWalker(root);
				let n = 0;
				while (walker.nextNode()) n++;
				return n;
			};
			const samples = [];
			for (const i of [0, 1234, 25_000, count - 1]) {
				overlay.render(i * 0.1 + 0.01);
				samples.push([
					root.querySelector("span")?.textContent,
					root.querySelector("span")?.style.color,
					nodes(),
				]);
			}

			// Retained revisions stay within a byte budget, keeping the newest.
			const big = encode({ id: 0, final: true, start: 0, end: 1000, text: "x".repeat(400_000) });
			for (let group = 2n; group < 10n; group++) overlay.ingest(group, big, 0, 0);
			overlay.render(1);
			return { samples, lines: root.childElementCount };
		}, source);
		expect(seen.samples).toEqual([
			["w0", "yellow", 5],
			["w1234", "yellow", 5],
			["w25000", "yellow", 5],
			["w49999", "yellow", 5],
		]);
		expect(seen.lines).toBeLessThanOrEqual(3);
		expect(seen.lines).toBeGreaterThanOrEqual(1);
	} finally {
		await browser.close();
	}
}, 30_000);

test("watch suppresses history and displays a late revision before the relay forwards the group end", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/transcript-relay`,
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		await page.locator("body[data-visible]").waitFor({ state: "attached" });
		expect(await page.locator("body").getAttribute("data-visible")).toBe("late");
	} finally {
		await browser.close();
		await server.close();
	}
}, 30_000);
