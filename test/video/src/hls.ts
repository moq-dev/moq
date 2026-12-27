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
			const audioPlaylists: string[] = [];
			const loaded: string[] = [];
			const widths: [number, number][] = [];
			const jumps: [number, number][] = [];
			const seeks: {
				type: "seeking" | "seeked";
				now: number;
				currentTime: number;
				readyState: number;
				buffered: [number, number][];
			}[] = [];
			const jumpFrames: {
				presentedFrames: number;
				mediaTime: number;
				now: number;
				delta: number;
				readyState: number;
				buffered: [number, number][];
			}[] = [];
			const buffered = () =>
				Array.from(
					{ length: video.buffered.length },
					(_, i) => [video.buffered.start(i), video.buffered.end(i)] as [number, number],
				);
			const done = Promise.withResolvers<void>();
			hls.on(Hls.Events.ERROR, (_, data) => {
				errors.push(`${data.details}@${video.currentTime.toFixed(1)} ${data.error.message.split("\n")[0]}`);
				if (data.fatal) done.reject(new Error(data.details));
			});
			hls.on(Hls.Events.LEVEL_LOADED, (_, { level, details }) => {
				const fragments = details.fragments.map(
					(fragment) =>
						`${fragment.sn}@${fragment.start.toFixed(3)}+${fragment.duration.toFixed(3)}${fragment.gap ? " gap" : ""}`,
				);
				playlists.push(
					`${level}:${details.startSN}-${details.endSN} offset=${details.startTimeOffset ?? "none"} fragments=${fragments.join(",")}${details.live ? "" : " ended"}`,
				);
			});
			hls.on(Hls.Events.AUDIO_TRACK_LOADED, (_, { id, details }) => {
				const fragments = details.fragments.map(
					(fragment) =>
						`${fragment.sn}@${fragment.start.toFixed(3)}+${fragment.duration.toFixed(3)}${fragment.gap ? " gap" : ""}`,
				);
				audioPlaylists.push(
					`${id}:${details.startSN}-${details.endSN} offset=${details.startTimeOffset ?? "none"} fragments=${fragments.join(",")}${details.live ? "" : " ended"}`,
				);
			});
			hls.on(Hls.Events.FRAG_LOADED, (_, { frag }) => {
				if (frag.type === "main") loaded.push(`${frag.level}:${frag.sn}@${frag.start.toFixed(1)}`);
			});
			for (const type of ["seeking", "seeked"] as const) {
				video.addEventListener(type, () =>
					seeks.push({
						type,
						now: performance.now(),
						currentTime: video.currentTime,
						readyState: video.readyState,
						buffered: buffered(),
					}),
				);
			}
			video.onerror = () => done.reject(new Error(video.error?.message ?? "media error"));
			video.onended = () => done.resolve();
			// Presented media time, which moves by a frame unless playback jumps.
			let previous:
				| {
						presentedFrames: number;
						mediaTime: number;
						now: number;
						delta: number;
						readyState: number;
						buffered: [number, number][];
				  }
				| undefined;
			const frame: VideoFrameRequestCallback = (now, { width, mediaTime, presentedFrames }) => {
				if (widths.at(-1)?.[1] !== width) widths.push([mediaTime, width]);
				const current = {
					presentedFrames,
					mediaTime,
					now,
					delta: previous ? now - previous.now : 0,
					readyState: video.readyState,
					buffered: buffered(),
				};
				if (previous !== undefined && mediaTime - previous.mediaTime > 1) {
					jumps.push([previous.mediaTime, mediaTime]);
					jumpFrames.push(previous, current);
				}
				previous = current;
				video.requestVideoFrameCallback(frame);
			};
			// Register before attaching media so startup seeks remain part of the trace.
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
			return {
				failed,
				errors,
				playlists,
				audioPlaylists,
				loaded,
				widths,
				jumps,
				seeks,
				jumpFrames,
				duration,
				end,
			};
		},
		{ url, config },
	);
	await page.close();
	console.log(url, JSON.stringify(config), JSON.stringify(report));
	return report;
}
