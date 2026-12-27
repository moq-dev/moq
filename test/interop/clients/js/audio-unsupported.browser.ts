import { expect, test } from "bun:test";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { createServer } from "./fixture-server";
import { launch } from "./harness";

test("an audio-only broadcast the browser can't decode shows the notice in place of the play button", async () => {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/audio-unsupported`,
		plugins: [worklet()],
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		const errors: string[] = [];
		page.on("pageerror", (error) => errors.push(error.message));
		await page.goto(server.resolvedUrls?.local[0] ?? "");

		// The real probe refuses the codec, which reaches the notice and hides the play button.
		await page.locator('body[data-audio-error="NotSupportedError"]').waitFor();
		const notice = page.getByRole("status");
		await notice.waitFor();
		expect(await notice.innerText()).toBe("This audio codec is not supported by your browser: x-refused");
		const play = page.getByRole("button", { name: "Play", exact: true });
		expect(await play.isVisible()).toBe(false);

		// Playable video carries the broadcast, so the audio failure alone no longer blocks playback.
		await page.getByRole("button", { name: "Add video", exact: true }).click();
		// Wait for the video probe to accept vp8, so the button can't be showing only while it's pending.
		await page.locator('body[data-video="picture"]').waitFor();
		expect(await play.isVisible()).toBe(true);
		expect(await notice.isVisible()).toBe(false);
		expect(errors).toEqual([]);
	} finally {
		await browser.close();
		await server.close();
	}
}, 30000);
