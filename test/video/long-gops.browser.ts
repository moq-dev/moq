// Launched by the Rust fixture, which owns the server and its lifetime.
import assert from "node:assert/strict";
import { chromium } from "playwright";
import { play } from "./src/hls";

const base = process.argv[2];
const browser = await chromium.launch({ channel: "chromium" });
try {
	const watch = async (name: string, url: string, startLevel: number) => ({
		name,
		...(await play(browser, base, url, { startLevel })),
	});
	const alone = async (name: string) => {
		const master = await (await fetch(`${base}/${name}/master.m3u8?start=6`)).text();
		const uris = master.split("\n").filter((line) => line.includes("/video/"));
		assert(uris.length === 2, master);
		return `/${name}/${uris[1]}`;
	};
	// Nothing here is measured but which rendition plays, so all at once.
	const reports = await Promise.all([
		watch("live even", "/even/master.m3u8", 1),
		watch("live long", "/long/master.m3u8", 0),
		watch("live long", "/long/master.m3u8", 1),
		watch("range even", "/even/master.m3u8?start=6", 1),
		watch("range even alone", await alone("even"), -1),
		watch("range long", "/long/master.m3u8?start=6", 1),
		watch("range long alone", await alone("long"), -1),
	]);
	for (const { name, failed, errors, jumps, playlists, duration, end } of reports) {
		assert.equal(failed, undefined, name);
		assert(Math.abs(end - duration) < 0.1, `${name} plays to the end`);
		assert.deepEqual(jumps, [], name);
		assert(
			playlists.length > 1 && playlists.at(-1)?.endsWith("ended"),
			`${name} followed the broadcast to its end`,
		);
		// A segment keeps the number it was first listed under. A live player may still switch down
		// at a slot a long GOP covers, a gap to hls.js.
		const allowed = name.includes("long") ? ["fragGap"] : [];
		assert(
			errors.every((error) => allowed.some((name) => error.startsWith(name))),
			`${name}: ${errors}`,
		);
	}
} finally {
	await browser.close();
}
