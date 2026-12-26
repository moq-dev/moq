// Launched by the Rust fixture, which owns the server and its lifetime.
import assert from "node:assert/strict";
import type Hls from "hls.js";
import { chromium } from "playwright";

declare global {
	interface Window {
		Hls: typeof Hls;
	}
}

const base = process.argv[2];
const browser = await chromium.launch({ channel: "chromium" });
try {
	const play = async (url: string) => {
		const page = await browser.newPage();
		page.on("console", (msg) => console.log(url, msg.text()));
		page.on("pageerror", (error) => console.error(url, error));
		await page.goto(base);
		await page.addScriptTag({ path: require.resolve("hls.js/dist/hls.js") });
		const report = await page.evaluate(async (url) => {
			const { Hls } = window;
			const video = document.querySelector("video");
			if (!video) throw new Error("missing video");
			const hls = new Hls();
			// Start on the rendition that resizes and lacks an object.
			hls.on(Hls.Events.MANIFEST_PARSED, (_, { levels }) => {
				hls.startLevel = Math.max(
					levels.findIndex(({ width }) => width === 480),
					0,
				);
			});
			const widths: number[] = [];
			const jumps: [number, number][] = [];
			const details: { type: string | null; gaps: number[] }[] = [];
			const done = Promise.withResolvers<void>();
			hls.on(Hls.Events.ERROR, (_, data) => {
				console.log("error", data.details, data.fatal, data.error.message);
				if (data.fatal) done.reject(new Error(data.details));
			});
			hls.on(Hls.Events.LEVEL_LOADED, (_, { details: { type, fragments } }) => {
				// By the segment number their URLs carry, which skips the ones a long GOP covers.
				const gaps = fragments.filter((frag) => frag.gap);
				details.push({ type, gaps: gaps.map((frag) => Number(frag.relurl?.match(/\.(\d+)\.m4s/)?.[1])) });
			});
			video.onerror = () => done.reject(new Error(video.error?.message ?? "media error"));
			video.onended = () => done.resolve();
			// Presented media time, which moves by a frame unless playback jumps.
			let last: number | undefined;
			const frame: VideoFrameRequestCallback = (_, { width, mediaTime }) => {
				if (widths.at(-1) !== width) widths.push(width);
				if (last !== undefined && mediaTime - last > 1) jumps.push([last, mediaTime]);
				last = mediaTime;
				video.requestVideoFrameCallback(frame);
			};
			video.requestVideoFrameCallback(frame);
			try {
				hls.attachMedia(video);
				hls.loadSource(url);
				video.play().catch(done.reject);
				await done.promise;
				return { widths, jumps, details, duration: video.duration, end: video.currentTime };
			} finally {
				hls.destroy();
			}
		}, url);
		await page.close();
		console.log(url, JSON.stringify(report));
		assert(report.details.every(({ type }) => type === "VOD"));
		assert(Math.abs(report.end - report.duration) < 0.1, "played to the end");
		return report;
	};

	const master = await (await fetch(`${base}/live/master.m3u8?start=0`)).text();
	const damaged = master.split("\n").find((line) => line.includes("video/1.avc3/media.m3u8"));
	assert(damaged, master);

	// Nothing here is measured, so all at once.
	const [whole, range, alone] = await Promise.all([
		play("/live/master.m3u8?start=0"),
		// 11 s is inside the lost object.
		play("/live/master.m3u8?start=11&end=15"),
		play(`/live/${damaged}`),
	]);

	assert(Math.abs(whole.duration - 18) < 0.2);
	assert.equal(whole.widths[0], 320);
	assert.deepEqual(whole.details[0].gaps, [4, 5, 6]);
	assert.deepEqual(whole.jumps, [], "the other rendition covers the lost object");

	assert(range.duration < 8);
	assert.deepEqual(range.details[0].gaps, [5, 6]);
	assert.deepEqual(range.jumps, []);

	assert(Math.abs(alone.duration - 18) < 0.2);
	assert.deepEqual(alone.widths, [320, 480], "it plays through the resize");
	assert.equal(alone.jumps.length, 1, "it passes the lost object and plays on");
} finally {
	await browser.close();
}
