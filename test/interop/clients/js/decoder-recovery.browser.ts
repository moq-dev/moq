import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import type { Page } from "playwright";
import { createServer } from "./fixture-server";
import { launch } from "./harness";

const HD = 640;
const SD = 320;

// Wait for a picture of `track` newer than everything shown so far.
async function plays(page: Page, track: string) {
	const from = await page.evaluate(() => window.watch.video.out.timestamp.peek()?.asMicros() ?? 0);
	await page.waitForFunction(
		([track, from]) => {
			const { source, out } = window.watch.video;
			return source.out.track.peek() === track && (out.timestamp.peek()?.asMicros() ?? 0) > from + 200_000;
		},
		[track, from] as const,
	);
}

// A corrupt delta reaches the codec's `error` callback, while Chromium throws on a corrupt keyframe that opens one.
const corrupt = (page: Page, chunks: Record<number, EncodedVideoChunkType[]>) =>
	page.evaluate((chunks) => void Object.assign(window.corrupt, chunks), chunks);

test("a real decoder failure restarts, then falls back, then offers Retry", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/decoder-recovery`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		page.setDefaultTimeout(10_000);
		const errors: string[] = [];
		page.on("pageerror", (error) => errors.push(error.message));
		await page.goto(server.resolvedUrls?.local[0] ?? "");
		const retry = page.getByRole("button", { name: "Retry", exact: true });
		const badge = page.locator(".badge");
		const spinner = page.locator(".buffering");
		const opened = () => page.evaluate(() => window.opened.splice(0));
		const shot = async (name: string) => {
			const dir = process.env.DECODER_RECOVERY_SHOTS;
			if (dir) await page.screenshot({ path: `${dir}/${name}.png` });
		};

		await page.waitForFunction(() => window.watch !== undefined);
		await plays(page, "hd");
		expect(await opened()).toEqual([HD]);

		// Once: the same rendition resumes on a second codec.
		await corrupt(page, { [HD]: ["delta"] });
		await page.waitForFunction(() => window.watch.video.out.stats.peek()?.errors === 1);
		await plays(page, "hd");
		expect(await opened()).toEqual([HD]);
		await retry.waitFor({ state: "hidden" });
		await shot("restarted");

		// Twice: the other rendition takes over.
		await corrupt(page, { [HD]: ["delta"] });
		await plays(page, "sd");
		expect(await opened()).toEqual([SD]);
		await retry.waitFor({ state: "hidden" });
		await badge.filter({ hasText: "LIVE" }).waitFor();
		await shot("fallback");

		// Nothing left: the notice replaces the spinner and badge.
		await corrupt(page, { [SD]: ["key", "key"] });
		await retry.waitFor();
		await page.getByText("Could not play this video").waitFor();
		await badge.waitFor({ state: "hidden" });
		// Longer than a stall takes to raise the spinner.
		await page.waitForTimeout(1_000);
		await spinner.waitFor({ state: "hidden" });
		expect(await opened()).toEqual([SD]);
		await shot("failed");

		// Retry starts from the best rendition again.
		await retry.click();
		await plays(page, "hd");
		await retry.waitFor({ state: "hidden" });
		await badge.filter({ hasText: "LIVE" }).waitFor();
		expect(await opened()).toEqual([HD]);
		await shot("retried");

		// The keyframe it restarts at fails too.
		await corrupt(page, { [HD]: ["delta", "key"] });
		await plays(page, "sd");
		expect(await opened()).toEqual([HD, SD]);
		await retry.waitFor({ state: "hidden" });

		// A pinned rendition fails without switching, and Retry stays on it.
		await page.evaluate(() => window.watch.controls.video.target.set({ name: "hd" }));
		await plays(page, "hd");
		await corrupt(page, { [HD]: ["key", "key"] });
		await retry.waitFor();
		expect(await page.evaluate(() => window.watch.video.source.out.track.peek())).toBe("hd");
		await retry.click();
		await plays(page, "hd");
		expect(await opened()).toEqual([HD, HD, HD]);
		expect(errors).toEqual([]);
	} finally {
		await browser.close();
		await server.close();
	}
}, 60_000);
