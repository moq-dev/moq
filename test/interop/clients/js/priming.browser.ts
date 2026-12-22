import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { chromium, firefox } from "playwright";
import { createServer } from "vite";
import { type Engine, launch } from "./harness";
import type { run } from "./priming/main";
import { safari } from "./safari";

// Omit optional arguments so WebDriver's JSON never turns undefined into null.
const CASES: Parameters<typeof run>[] = [
	["opus", 48_000, 1],
	["opus", 48_000, 2],
	["opus", 48_000, 1, true],
	["opus", 48_000, 1, false, 8_000],
	["aac", 48_000, 2],
	["aac", 44_100, 1],
	["aac", 48_000, 1, true],
	["aac", 48_000, 1, "mute"],
	["aac", 48_000, 1, "disable"],
];

// Runs inside the page under both Playwright and WebDriver.
async function measure(cases: typeof CASES) {
	const priming: typeof import("./priming/main") = await import(`${location.origin}/main.ts`);
	const results = [];
	for (const args of cases) {
		const result = await priming.run(...args);
		results.push(result.kind === "measured" ? { kind: result.kind, error: result.error } : result);
	}
	return { results, errors: (window as typeof window & { errors: string[] }).errors };
}

async function play(engine: Engine | "chrome" | "moz-firefox", url: string, cases: typeof CASES) {
	const browser =
		engine === "chrome"
			? await chromium.launch({ channel: "chrome" })
			: engine === "moz-firefox"
				? // The installed Firefox, driven over WebDriver BiDi.
					await firefox.launch({ channel: "moz-firefox" })
				: await launch([], engine);
	try {
		const page = await browser.newPage();
		const errors: string[] = [];
		page.on("pageerror", (error) => errors.push(error.message));
		await page.goto(url);
		const measurements = await page.evaluate(measure, cases);
		expect(errors).toEqual([]);
		return measurements;
	} finally {
		await browser.close();
	}
}

// Playwright's macOS Firefox build queues every AudioDecoder input without decoding it, so the
// codec probe never publishes a catalog. `moz-firefox` covers macOS Firefox (`just test priming-macos`).
const defaults = process.platform === "darwin" ? "chromium,webkit" : "chromium,firefox";
for (const engine of (process.env.PRIMING_ENGINES ?? defaults).split(",")) {
	if (
		engine !== "chromium" &&
		engine !== "firefox" &&
		engine !== "webkit" &&
		engine !== "chrome" &&
		engine !== "moz-firefox" &&
		engine !== "safari"
	)
		throw new Error(`Unknown priming engine: ${engine}`);
	test(`${engine}: published audio decodes at its capture timestamp, within one sample`, async () => {
		const server = await createServer({
			configFile: false,
			root: `${import.meta.dir}/priming`,
			plugins: [worklet()],
			server: { host: "localhost", port: 0 },
		});
		try {
			await server.listen();
			const url = server.resolvedUrls?.local[0];
			if (!url) throw new Error("Missing priming page URL");
			const { results, errors } =
				engine === "safari"
					? await safari(async (page) => {
							await page.goto(url);
							return page.evaluate(measure, CASES);
						})
					: await play(engine, url, CASES);
			expect(errors).toEqual([]);
			for (const [i, [codec, rate, channels, gap, bitrate]] of CASES.entries()) {
				const result = results[i];
				const label = `${engine} ${codec} ${rate} Hz x${channels}${gap ? ` after ${gap === true ? "a gap" : gap}` : ""}${bitrate ? ` at ${bitrate} bps` : ""}`;
				// Linux Playwright builds and Firefox lack an AAC encoder. WebKit, Chrome and Safari must measure it.
				if (
					codec === "aac" &&
					(engine === "chromium" || engine === "firefox" || engine === "moz-firefox") &&
					result.kind === "unsupported"
				) {
					console.info(`unsupported: ${label}`);
					continue;
				}
				expect(result.kind, label).toBe("measured");
				// Low bitrate smears the impulse, so that case checks only that the rendition publishes.
				if (result.kind === "measured" && bitrate === undefined) {
					expect(result.error, label).toBeNumber();
					expect(Math.abs(result.error), label).toBeLessThanOrEqual(1);
				}
			}
		} finally {
			await server.close();
		}
	}, 120_000);
}
