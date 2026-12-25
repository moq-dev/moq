import type Hls from "hls.js";
import type { Browser } from "playwright";

declare global {
	interface Window {
		Hls: typeof Hls;
	}
}

export interface Config {
	startLevel: number;
	errorPenaltyExpireMs?: number;
}

/** Play `url` to its end through hls.js, on a page of its own, and report how that went. */
export async function play(browser: Browser, base: string, url: string, config: Config) {
	const page = await browser.newPage();
	page.on("pageerror", (error) => console.error(url, error));
	await page.goto(base);
	await page.addScriptTag({ path: require.resolve("hls.js/dist/hls.js") });
	const report = await page.evaluate(
		async ({ url, config }) => {
			const { Hls } = window;
			const video = document.querySelector("video");
			if (!video) throw new Error("missing video");
			const hls = new Hls(config);
			const errors: string[] = [];
			const playlists: string[] = [];
			const loaded: string[] = [];
			const widths: [number, number][] = [];
			const jumps: [number, number][] = [];
			const done = Promise.withResolvers<void>();
			hls.on(Hls.Events.ERROR, (_, data) => {
				errors.push(`${data.details}@${video.currentTime.toFixed(1)} ${data.error.message.split("\n")[0]}`);
				if (data.fatal) done.reject(new Error(data.details));
			});
			hls.on(Hls.Events.LEVEL_LOADED, (_, { level, details }) => {
				playlists.push(`${level}:${details.startSN}-${details.endSN}${details.live ? "" : " ended"}`);
			});
			hls.on(Hls.Events.FRAG_LOADED, (_, { frag }) => {
				if (frag.type === "main") loaded.push(`${frag.level}:${frag.sn}@${frag.start.toFixed(1)}`);
			});
			video.onerror = () => done.reject(new Error(video.error?.message ?? "media error"));
			video.onended = () => done.resolve();
			// Presented media time, which moves by a frame unless playback jumps.
			let last: number | undefined;
			const frame: VideoFrameRequestCallback = (_, { width, mediaTime }) => {
				if (widths.at(-1)?.[1] !== width) widths.push([mediaTime, width]);
				if (last !== undefined && mediaTime - last > 1) jumps.push([last, mediaTime]);
				last = mediaTime;
				video.requestVideoFrameCallback(frame);
			};
			video.requestVideoFrameCallback(frame);
			const timeout = setTimeout(() => done.reject(new Error(`stuck at ${video.currentTime}`)), 40_000);
			let failed: string | undefined;
			try {
				hls.attachMedia(video);
				hls.loadSource(url);
				video.play().catch(done.reject);
				await done.promise;
			} catch (error) {
				failed = String(error);
			} finally {
				clearTimeout(timeout);
			}
			const { duration, currentTime: end } = video;
			hls.destroy();
			return { failed, errors, playlists, loaded, widths, jumps, duration, end };
		},
		{ url, config },
	);
	await page.close();
	console.log(url, JSON.stringify(config), JSON.stringify(report));
	return report;
}
