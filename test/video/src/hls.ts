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
	allowInitialLiveStartupSkip?: boolean;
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
			const { allowInitialLiveStartupSkip = false, ...hlsConfig } = config;
			const video = document.querySelector("video");
			if (!video) throw new Error("missing video");
			const hls = new Hls(hlsConfig);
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
			// The master playlist's EXT-X-START, and the seek hls.js opens with to honor it.
			let startOffset: number | null = null;
			let startSeek: number | undefined;
			let initialSeek: { time: number; buffered: [number, number] | undefined } | undefined;
			hls.on(Hls.Events.MANIFEST_LOADED, (_, { startTimeOffset }) => {
				startOffset = startTimeOffset;
			});
			video.addEventListener(
				"seeking",
				() => {
					// hls.js moves a start that is not buffered by up to this much.
					const tolerance = Math.max(hls.config.maxBufferHole, hls.config.maxFragLookUpTolerance);
					const { currentTime } = video;
					if (initialSeek === undefined) initialSeek = { time: currentTime, buffered: buffered()[0] };
					if (startOffset !== null && Math.abs(currentTime - startOffset) <= tolerance)
						startSeek = currentTime;
				},
				{ once: true },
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
				// Chrome may present the frame at 0 before the declared start seek, so playback then
				// continues from where that seek landed. Any other startup skip is a jump.
				const startupRange = initialSeek?.buffered;
				const liveStartupSkip =
					allowInitialLiveStartupSkip &&
					previous?.mediaTime === 0 &&
					initialSeek !== undefined &&
					startupRange !== undefined &&
					previous.mediaTime < startupRange[0] &&
					initialSeek.time >= startupRange[0] &&
					initialSeek.time <= startupRange[1] &&
					mediaTime >= startupRange[0] &&
					mediaTime <= startupRange[1];
				const from =
					previous?.mediaTime === 0 && (startSeek !== undefined || liveStartupSkip)
						? (startSeek ?? initialSeek?.time)
						: previous?.mediaTime;
				if (mediaTime > 0) startSeek = undefined;
				if (previous !== undefined && from !== undefined && mediaTime - from > 1) {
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
				startOffset,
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
