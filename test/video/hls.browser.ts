// Launched by the Rust fixture, which owns the server and its lifetime.
import assert from "node:assert/strict";
import type Hls from "hls.js";
import { chromium } from "playwright";

declare global {
	interface Window {
		Hls: typeof Hls;
	}
}

const browser = await chromium.launch({ channel: "chromium" });
try {
	const page = await browser.newPage();
	page.on("console", (msg) => console.log(msg.text()));
	page.on("pageerror", (error) => console.error(error));
	await page.goto(process.argv[2]);
	await page.addScriptTag({ path: require.resolve("hls.js/dist/hls.js") });
	const report = await page.evaluate(async () => {
		const { Hls } = window;
		const video = document.querySelector("video");
		if (!video) throw new Error("missing video");
		// Seed the high rendition. Start on its 4–6s segment so the next cut is a
		// keyframe on both grids. Leave every subsequent choice to the bandwidth estimator.
		// Force whole-segment loading for this ABR test. At 2 Mbit/s over a 1 Mbit/s
		// link, each 500 ms part takes about a second. Playback needs the full seed
		// segment buffered before the estimator can switch levels without stalling.
		const hls = new Hls({ lowLatencyMode: false, startLevel: 1, startPosition: 4, liveSyncDurationCount: 5 });
		const widths: number[] = [];
		const playlists = new Map<number, Set<number>>();
		let longGop = false;
		let blocking = false;
		let start: { wall: number; media: number } | undefined;
		const done = Promise.withResolvers<void>();
		const fail = (reason: string) => done.reject(new Error(reason));
		hls.on(Hls.Events.ERROR, (_, data) => {
			console.log(data.details, data.error.message);
			if (
				data.fatal ||
				data.details === Hls.ErrorDetails.BUFFER_STALLED_ERROR ||
				data.details === Hls.ErrorDetails.FRAG_GAP
			) {
				fail(data.details);
			}
		});
		hls.on(Hls.Events.LEVEL_LOADED, (_, { level, details, deliveryDirectives }) => {
			blocking ||= deliveryDirectives?.msn !== undefined;
			console.log("playlist", level, details.startSN, details.endSN, details.live, details.m3u8);
			const ends = playlists.get(level) ?? new Set<number>();
			playlists.set(level, ends.add(details.endSN));
		});
		hls.on(Hls.Events.FRAG_CHANGED, (_, { frag }) => {
			console.log("playing", frag.level, frag.sn, frag.duration);
			if (frag.duration > 2 && frag.level === 0) longGop = true;
		});
		hls.on(Hls.Events.FRAG_BUFFERED, (_, { frag }) => {
			console.log(
				"buffered",
				frag.type,
				frag.level,
				frag.sn,
				frag.start,
				frag.duration,
				JSON.stringify(
					Array.from({ length: video.buffered.length }, (_, i) => [
						video.buffered.start(i),
						video.buffered.end(i),
					]),
				),
			);
		});
		video.onplaying = () => {
			start ??= { wall: performance.now(), media: video.currentTime };
		};
		video.onwaiting = () => {
			if (start) fail(`waiting at ${video.currentTime}`);
		};
		video.onerror = () => fail(video.error?.message ?? "media error");
		video.onended = () => done.resolve();
		const frame: VideoFrameRequestCallback = (_, { width }) => {
			if (widths.at(-1) !== width) {
				console.log("presented", width, video.currentTime);
				widths.push(width);
			}
			video.requestVideoFrameCallback(frame);
		};
		video.requestVideoFrameCallback(frame);
		try {
			hls.attachMedia(video);
			hls.loadSource("/live/master.m3u8");
			video.play().catch(done.reject);
			await done.promise;
			if (!start) throw new Error("no playback");
			return {
				widths,
				longGop,
				blocking,
				reloaded: [...playlists.values()].some((ends) => ends.size > 1),
				media: video.currentTime - start.media,
				wall: (performance.now() - start.wall) / 1000,
			};
		} finally {
			hls.destroy();
		}
	});
	console.log(report);
	assert.deepEqual(report.widths, [640, 320, 480]);
	assert(report.blocking);
	assert(report.reloaded && report.longGop);
	// Allow one audio/video segment boundary's worth of clock skew.
	assert(Math.abs(report.media - report.wall) < 2);
} finally {
	await browser.close();
}
