// Launched by the Rust fixture, which owns the server and its lifetime.
import assert from "node:assert/strict";
import { chromium } from "playwright";
import { type Config, play } from "./src/hls";

const base = process.argv[2];
const browser = await chromium.launch({ channel: "chromium" });
try {
	const watch = async (name: string, config: Config, start = 0) => ({
		name,
		config,
		start,
		...(await play(browser, base, `/${name}/master.m3u8?start=${start}`, config)),
	});
	const returning = { startLevel: 1, errorPenaltyExpireMs: 2_000 };
	const names = ["healthy", "damaged", "added", "root"];
	// Nothing here is measured, so all at once.
	const reports = await Promise.all([
		...names.flatMap((name) => [
			watch(name, { startLevel: 0 }),
			watch(name, { startLevel: 1 }),
			// Load a ladder with gaps at most 6 s ahead, so playback, not the server's speed, leaves
			// segments to load once the penalty expires.
			watch(name, name === "healthy" ? returning : { ...returning, maxMaxBufferLength: 6 }),
		]),
		// Within a GOP of the video, whose segment starts earlier than the audio's.
		watch("healthy", { startLevel: 1 }, 8.9),
	]);
	for (const { name, config, start, failed, errors, widths, jumps, duration, end } of reports) {
		const at = `${name} from ${start} ${JSON.stringify(config)}`;
		assert.equal(failed, undefined, at);
		assert(Math.abs(end - duration) < 0.1, `${at} plays to the end`);
		assert.deepEqual(jumps, [], at);
		assert(!errors.some((error) => error.startsWith("bufferAppendNoProgress")), at);
		if (start > 0) continue;
		assert(Math.abs(duration - 18) < 0.2, `${at} plays it all`);
		if (name === "healthy") {
			assert.deepEqual(errors, [], at);
			const presented = widths.map(([, width]) => width);
			assert.deepEqual(presented, config.startLevel === 0 ? [320, 640] : [640], at);
		} else if (config.errorPenaltyExpireMs) {
			// By default hls.js never returns to a variant once it met a gap there.
			assert.equal(widths.at(-1)?.[1], 640, `${at} plays the late rendition once it has media`);
		}
	}
} finally {
	await browser.close();
}
