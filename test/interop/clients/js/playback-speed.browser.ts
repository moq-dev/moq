/** DVR playback at other speeds than 1, through real codecs, and the overlay control that picks one. @module */
import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import type MoqWatch from "@moq/watch/element";
import type { Page } from "playwright";
import { createServer } from "./fixture-server";
import { launch, open, throwPageErrors, waitFor } from "./harness";
import type { Options, Sample } from "./playback-speed/main";

async function withPage<T>(run: (page: Page) => Promise<T>): Promise<T> {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/playback-speed`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch(["--autoplay-policy=no-user-gesture-required"]);
	try {
		const [page, errors] = await open(browser, server.resolvedUrls?.local[0] ?? "", "playback-speed");
		await waitFor(page, errors, (page) => page.evaluate(() => typeof window.playSpeeds === "function"), {
			deadline: Date.now() + 30_000,
			description: "the playback speed fixture to load",
			predicate: (ready) => ready,
		});
		const result = await run(page);
		throwPageErrors(errors);
		return result;
	} finally {
		await browser.close();
		await server.close();
	}
}

const play = (options: Options, speeds: number[]): Promise<Sample[]> =>
	withPage((page) =>
		page.evaluate(([options, speeds]) => window.playSpeeds(options, speeds), [options, speeds] as const),
	);

for (const stills of [true, false]) {
	test(`playback keeps to each speed ${stills ? "with" : "without"} a thumbnail track`, async () => {
		// Each speed plays for 2.2 s, so the last one starts about 36 s in and runs out of recording.
		const samples = await play({ seconds: 60, stills }, [1, 0.5, 2, 12, 1, 16]);
		const [normal, slow, double, fast, back, end] = samples;
		for (const [sample, speed] of [
			[normal, 1],
			[slow, 0.5],
			[double, 2],
			[fast, 12],
			[back, 1],
		] as const) {
			expect(sample.speed).toBe(speed);
			expect(Math.abs(sample.rate / speed - 1)).toBeLessThan(0.05);
			expect(sample.state).toBe("playing");
			// Sound plays at normal speed alone.
			expect(sample.audible).toBe(speed === 1);
			// Within a step of the playhead, plus the group a skimmed picture opens.
			expect(sample.off).toBeLessThan(speed > 4 ? 0.5 * speed + 1 : 0.5 * Math.max(1, speed));
		}
		// Whole video at 10 fps of media, then at most four skimmed pictures a second.
		expect(normal.pictures).toBeGreaterThan(8);
		expect(slow.pictures).toBeWithin(4, 6);
		expect(double.pictures).toBeGreaterThan(16);
		expect(fast.pictures).toBeWithin(2, 5);
		expect(back.pictures).toBeGreaterThan(8);
		expect(fast.still).toBe(stills);
		expect(back.still).toBe(false);
		// The end of a recording plays out at normal speed.
		expect(end.speed).toBe(1);
	}, 60_000);
}

test("the overlay picks a speed in DVR mode alone", async () => {
	await withPage(async (page) => {
		await page.evaluate(() => {
			document.body.innerHTML =
				'<moq-watch-ui><moq-watch mode="dvr"><canvas width="640" height="360"></canvas></moq-watch></moq-watch-ui>';
		});
		const watch = page.locator("moq-watch");
		await page.getByRole("button", { name: "Settings" }).first().click();
		await page.getByRole("tab", { name: "Speed" }).click();
		await page.getByRole("button", { name: "8x", exact: true }).click();
		await page.locator('moq-watch[speed="8"]').waitFor();
		expect(await page.getByRole("button", { name: "8x", exact: true }).getAttribute("aria-pressed")).toBe("true");
		// The attribute drives it back.
		await watch.evaluate((el) => el.setAttribute("speed", "0.5"));
		expect(await watch.evaluate((el) => (el as MoqWatch).speed)).toBe(0.5);
		await page.locator('button[aria-pressed="true"]', { hasText: "0.5x" }).waitFor();

		await watch.evaluate((el) => el.removeAttribute("mode"));
		await page.getByRole("tab", { name: "Speed" }).waitFor({ state: "hidden" });
		await page.locator('[role="tab"][aria-selected="true"]', { hasText: "Quality" }).waitFor();
	});
}, 30_000);
