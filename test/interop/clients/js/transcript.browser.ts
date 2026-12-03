import { expect, test } from "bun:test";
import type { Transcript } from "@moq/hang/catalog";
import { createServer } from "vite";
import { launch } from "./harness";

test("watch revises a transcript caption and highlights its words on the shifted playback clock", async () => {
	const bundle = await Bun.build({
		entrypoints: [`${import.meta.dir}/../../../../js/watch/src/text/transcript.ts`],
		target: "browser",
	});
	if (!bundle.success) throw new AggregateError(bundle.logs, "could not bundle the transcript overlay");
	const source = `data:text/javascript;base64,${Buffer.from(await bundle.outputs[0].text()).toString("base64")}`;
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
});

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
}, 30000);
