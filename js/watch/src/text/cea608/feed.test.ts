import { describe, expect, it } from "bun:test";
import { Feed } from "./feed.ts";
import { rendition } from "./model.ts";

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
	it("carries a pop-on caption loaded in one group into the next", () => {
		const feed = new Feed("CC1");
		// RCL, PAC row 15, the text: loaded into hidden memory, so nothing shows yet.
		const end = play(feed, 0, [pairs(0x14, 0x20), pairs(0x14, 0x60), text("LOADED")]);
		expect(lines(feed, end)).toEqual([]);
		// The next group starts at its first pair, an EOC, which displays what the last one loaded.
		feed.frame(end + 0.5, pairs(0x14, 0x2f));
		expect(lines(feed, end + 0.5)).toEqual(["LOADED"]);
	});

	it("starts over after a break, still showing what was decoded until the next frame", () => {
		const feed = new Feed("CC1");
		// A pop-on caption shown at 10 s, with the redundant EOC copy a frame later.
		feed.frame(9.9, pairs(0x14, 0x20));
		feed.frame(9.95, pairs(0x14, 0x60));
		feed.frame(9.96, text("SHOWN"));
		feed.frame(10, pairs(0x14, 0x2f));
		feed.frame(10.033, pairs(0x14, 0x2f));
		// A gap or a discontinuity marker, read well ahead of the playhead: the next frame is at 12 s.
		feed.break();
		expect(lines(feed, 11.9)).toEqual(["SHOWN"]);
		// Text with no fresh mode command shows nothing: the decoder starts over.
		feed.frame(12, text("AFTER"));
		expect(lines(feed, 11.9)).toEqual(["SHOWN"]);
		expect(lines(feed, 12)).toEqual([]);
		// A row address identifies the channel but cannot recover the missing first row.
		const end = play(feed, 12.1, [pairs(0x14, 0x60), text("SECOND ROW"), pairs(0x14, 0x2f)]);
		expect(lines(feed, end)).toEqual([]);
		const later = play(feed, end, rollUp(1, "NEW"));
		expect(lines(feed, later)).toEqual(["NEW"]);
	});

	it("shows nothing from the end on", () => {
		const feed = new Feed("CC1");
		const end = play(feed, 0, rollUp(1, "LAST"));
		feed.break();
		feed.end(end + 2);
		expect(lines(feed, end + 1)).toEqual(["LAST"]);
		expect(lines(feed, end + 2)).toEqual([]);
		// The decoder starts over too.
		feed.frame(end + 3, text("XX"));
		expect(lines(feed, end + 3)).toEqual([]);
	});

	it("still shows the captions queued ahead of a finish", () => {
		const feed = new Feed("CC1");
		play(feed, 10, rollUp(1, "FIRST"));
		// A carriage return, then the last row at 12 s.
		feed.frame(11.9, pairs(0x14, 0x2d));
		feed.frame(12, text("LAST"));
		// The text track's finish arrived when the other media had only reached 11 s.
		feed.finish(11, true);
		expect(lines(feed, 11.5)).toEqual(["FIRST"]);
		expect(lines(feed, 12)).toEqual(["FIRST", "LAST"]);
		expect(lines(feed, 12.1)).toEqual([]);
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
