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

/** Open a page with its own connections, so neither player's held reloads use up the other's. */
async function open(player: string) {
	const page = await (await browser.newContext()).newPage();
	page.on("console", (msg) => console.log(`${player}:`, msg.text()));
	page.on("pageerror", (error) => console.error(`${player}:`, error));
	await page.goto(process.argv[2]);
	await page.addScriptTag({ path: require.resolve("hls.js/dist/hls.js") });
	return page;
}

/** Play from the live edge until the broadcast ends, failing on the first stall. */
async function play({ player, lowLatencyMode }: { player: string; lowLatencyMode?: boolean }) {
	const { Hls } = window;
	const video = document.querySelector("video");
	if (!video) throw new Error("missing video");
	// Only the baseline sets anything: the player under test runs hls.js defaults.
	const hls = new Hls(lowLatencyMode === undefined ? {} : { lowLatencyMode });
	// The video appended: each part by its size, and the whole segments' ends.
	const parts: number[] = [];
	const segments: number[] = [];
	const latencies: number[] = [];
	// When playback started, where, and where the last complete segment listed by then ended.
	let start: { wall: number; media: number; complete: number } | undefined;
	const done = Promise.withResolvers<void>();
	const fail = (reason: string) => done.reject(new Error(`${player}: ${reason}`));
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
		console.log("playlist", level, details.edge, details.live, deliveryDirectives?.msn, deliveryDirectives?.part);
		// The baseline only measures live latency, so don't wait for it to play out its hold-back.
		if (!details.live && lowLatencyMode === false) done.resolve();
	});
	// Sizes are taken as each part loads: a playlist reload can replace the part before it is appended,
	// and hls.js 1.7.5 leaves the replacement's stats zeroed.
	const loaded = new Map<string, number>();
	const partKey = (frag: { level: number; sn: number | "initSegment" }, part: { index: number }) =>
		`${frag.level}/${frag.sn}/${part.index}`;
	hls.on(Hls.Events.FRAG_LOADED, (_, { frag, part }) => {
		if (frag.type !== "main" || frag.sn === "initSegment" || !part) return;
		// Not the payload's length: it may already have been transferred to the transmuxer's worker.
		loaded.set(partKey(frag, part), part.stats.total);
	});
	hls.on(Hls.Events.BUFFER_APPENDED, (_, { type, frag, part }) => {
		if (type !== "video" || frag.sn === "initSegment") return;
		console.log("appended", frag.level, frag.sn, part?.index);
		if (part) {
			parts.push(loaded.get(partKey(frag, part)) ?? 0);
		} else {
			segments.push(frag.end);
		}
	});
	video.onplaying = () => {
		start ??= {
			wall: performance.now(),
			media: video.currentTime,
			complete: hls.latestLevelDetails?.fragmentEnd ?? 0,
		};
	};
	video.onwaiting = () => {
		if (!start) return;
		// hls.js 1.7.5 loads no more parts of the final segment once the playlist ends, so it runs
		// dry there rather than firing `ended`: https://github.com/moq-dev/moq/issues/13151
		const details = hls.latestLevelDetails;
		const last = details?.fragments.at(-1);
		if (details?.live === false && last && video.currentTime >= last.start) done.resolve();
		else fail(`waiting at ${video.currentTime}`);
	};
	video.ontimeupdate = () => {
		if (start && hls.latestLevelDetails?.live) latencies.push(hls.latency);
	};
	video.onerror = () => fail(video.error?.message ?? "media error");
	video.onended = () => done.resolve();
	try {
		hls.attachMedia(video);
		hls.loadSource(`/live/master.m3u8?player=${player}`);
		video.play().catch(done.reject);
		await done.promise;
		if (!start || !latencies.length) throw new Error(`${player}: no live playback`);
		return {
			start: start.media,
			complete: start.complete,
			media: video.currentTime - start.media,
			wall: (performance.now() - start.wall) / 1000,
			parts,
			segments,
			latency: { min: Math.min(...latencies), max: Math.max(...latencies) },
		};
	} finally {
		hls.destroy();
	}
}

try {
	const [lowLatency, classic] = await Promise.all([open("low-latency"), open("classic")]);
	const [report, baseline] = await Promise.all([
		lowLatency.evaluate(play, { player: "low-latency" }),
		classic.evaluate(play, { player: "classic", lowLatencyMode: false }),
	]);
	console.log({ ...report, parts: report.parts.length }, { classic: baseline.latency });
	// It starts in a complete segment, then plays everything published since from parts.
	assert(report.start < report.complete);
	assert(report.parts.length > 0 && report.parts.every((bytes) => bytes > 0));
	assert(report.segments.every((end) => end <= report.complete));
	// Within one part, played media keeps up with the wall clock.
	assert(Math.abs(report.media - report.wall) < 0.5);
	// Both players watch one broadcast at once, so a slow host delays them alike.
	assert(report.latency.max < baseline.latency.min);
} finally {
	await browser.close();
}
