import { describe, expect, it } from "bun:test";
import { rendition } from "./decoder.ts";
import { Feed } from "./feed.ts";

// Set bit 7 so the byte has odd parity, as CEA-608 sends it.
function odd(byte: number): number {
	let ones = 0;
	for (let bits = byte; bits; bits >>= 1) ones += bits & 1;
	return ones % 2 === 1 ? byte : byte | 0x80;
}

// Byte pairs with parity, from raw byte values.
function pairs(...bytes: number[]): Uint8Array {
	return Uint8Array.from(bytes.map(odd));
}

// Text as basic character pairs, the last padded with a null.
function text(value: string): Uint8Array {
	const bytes = [...value].map((char) => char.charCodeAt(0));
	if (bytes.length % 2) bytes.push(0);
	return pairs(...bytes);
}

// A roll-up caption on data channel `dc` (1 or 2) of field 1: RU2, CR, PAC row 15, the text.
function rollUp(dc: 1 | 2, value: string): Uint8Array[] {
	const misc = dc === 1 ? 0x14 : 0x1c;
	return [pairs(misc, 0x25), pairs(misc, 0x2d), pairs(misc, 0x60), text(value)];
}

// The channel of a catalog rendition, which also carries a display label.
function of(config: { channel?: string; label?: string }) {
	return rendition(config);
}

function lines(feed: Feed, at: number): string[] {
	return feed.timeline.at(at).rows.map((row) => row.spans.map((span) => span.text).join(""));
}

// Feed `frames` one per tenth of a second from `from`.
function play(feed: Feed, from: number, frames: Uint8Array[]): number {
	let time = from;
	for (const frame of frames) {
		feed.frame(time, frame);
		time += 0.1;
	}
	return time;
}

describe("cea608 feed", () => {
	it("skips a group below one already read", () => {
		const feed = new Feed("CC1");
		expect(feed.group(10n)).toBe(true);
		expect(feed.group(10n)).toBe(true);
		expect(feed.group(5n)).toBe(false);
		expect(feed.group(11n)).toBe(true);
		expect(feed.group(10n)).toBe(false);
	});

	it("carries a pop-on caption loaded in one group into the next", () => {
		const feed = new Feed("CC1");
		// RCL, PAC row 15, the text: loaded into hidden memory, so nothing shows yet.
		expect(feed.group(1n)).toBe(true);
		const end = play(feed, 0, [pairs(0x14, 0x20), pairs(0x14, 0x60), text("LOADED")]);
		expect(lines(feed, end)).toEqual([]);
		// The next group starts at its first pair, an EOC, which displays what the last one loaded.
		expect(feed.group(2n)).toBe(true);
		feed.frame(end + 0.5, pairs(0x14, 0x2f));
		expect(lines(feed, end + 0.5)).toEqual(["LOADED"]);
	});

	it("resets on a gap in the groups or a group that ended in error", () => {
		const feed = new Feed("CC1");
		const end = play(feed, 0, rollUp(1, "BEFORE"));
		expect(lines(feed, end)).toEqual(["BEFORE"]);
		// A gap, or a group read error: the decoder forgets the roll-up and the screen clears.
		feed.reset(end);
		expect(lines(feed, end)).toEqual([]);
		// Text with no fresh mode command shows nothing: the decoder starts over.
		feed.frame(end + 0.1, text("AFTER"));
		expect(lines(feed, end + 0.1)).toEqual([]);
		const later = play(feed, end + 0.2, rollUp(1, "NEW"));
		expect(lines(feed, later)).toEqual(["NEW"]);
	});

	it("resets where the media after a loss resumes, still showing what was decoded before it", () => {
		const feed = new Feed("CC1");
		const end = play(feed, 0, rollUp(1, "BEFORE"));
		// Read ahead of the playhead, which has reached none of it yet.
		feed.reset(end + 2);
		expect(lines(feed, end + 1)).toEqual(["BEFORE"]);
		expect(lines(feed, end + 2)).toEqual([]);
	});

	it("resets at a discontinuity marker", () => {
		const feed = new Feed("CC1");
		const end = play(feed, 0, rollUp(1, "OLD"));
		feed.frame(end, new Uint8Array());
		expect(lines(feed, end)).toEqual([]);
		feed.frame(end + 0.1, text("XX"));
		expect(lines(feed, end + 0.1)).toEqual([]);
	});

	it("takes the channel from `channel` alone", () => {
		expect(of({ channel: "CC3", label: "English" })).toBe("CC3");
		expect(of({ channel: "CC2", label: "CC1" })).toBe("CC2");
		expect(of({ label: "CC4" })).toBeUndefined();
		expect(of({ channel: "SERVICE1" })).toBeUndefined();
		expect(of({})).toBeUndefined();
	});

	it("decodes whichever data channel the pairs address with no channel", () => {
		// An MSF track has no `channel`, and its label is only a display name, even one reading CC1.
		for (const dc of [1, 2] as const) {
			const feed = new Feed(of({ label: "CC1" }));
			const end = play(feed, 0, rollUp(dc, "ANY"));
			expect(lines(feed, end)).toEqual(["ANY"]);
		}
		// A named channel still filters the other one out.
		const cc1 = new Feed(rendition({ channel: "CC1" }));
		const end = play(cc1, 0, rollUp(2, "OTHER"));
		expect(lines(cc1, end)).toEqual([]);
	});
});
