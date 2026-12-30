import { describe, expect, it } from "bun:test";
import type { Caption } from "./model.ts";
import { Timeline } from "./timeline.ts";

const caption = (text: string): Caption => ({
	rows: [{ row: 15, indent: 0, spans: [{ text, color: "white", italic: false, underline: false }] }],
});

describe("Timeline", () => {
	it("shows each caption from its time until the next", () => {
		const timeline = new Timeline();
		timeline.push(2, caption("TWO"));
		// Arrived late, but presents first.
		timeline.push(1, caption("ONE"));
		expect(timeline.at(0.5)).toEqual({ rows: [] });
		expect(timeline.at(1)).toEqual(caption("ONE"));
		expect(timeline.at(1.9)).toEqual(caption("ONE"));
		expect(timeline.at(2)).toEqual(caption("TWO"));
		expect(timeline.at(60)).toEqual(caption("TWO"));
	});

	it("lets a later frame at the same time replace the caption", () => {
		const timeline = new Timeline();
		timeline.push(1, caption("OLD"));
		timeline.push(1, caption("NEW"));
		expect(timeline.at(1)).toEqual(caption("NEW"));
	});

	it("clears from its time, keeping the captions due before it", () => {
		const timeline = new Timeline();
		timeline.push(1, caption("ONE"));
		timeline.push(2, caption("TWO"));
		timeline.push(4, caption("FOUR"));
		// Decoded ahead of the playhead, which is still at 0.
		timeline.clear(3);
		expect(timeline.at(1.5)).toEqual(caption("ONE"));
		expect(timeline.at(2.5)).toEqual(caption("TWO"));
		expect(timeline.at(3)).toEqual({ rows: [] });
		expect(timeline.at(5)).toEqual({ rows: [] });
	});

	it("still shows the caption before when the playhead steps back", () => {
		const timeline = new Timeline();
		timeline.push(10, caption("A"));
		timeline.push(11, caption("B"));
		timeline.push(12, caption("C"));
		expect(timeline.at(12.1)).toEqual(caption("C"));
		// The playout delay grew, so the playhead steps back before C.
		expect(timeline.at(11.6)).toEqual(caption("B"));
		expect(timeline.at(12)).toEqual(caption("C"));
		// Back across several captions, as roll-up or paint-on steps.
		expect(timeline.at(10.5)).toEqual(caption("A"));
	});

	it("forgets what showed more than 30 s behind the playhead", () => {
		const timeline = new Timeline();
		timeline.push(10, caption("A"));
		timeline.push(11, caption("B"));
		expect(timeline.at(41.5)).toEqual(caption("B"));
		// A showed until 11, beyond the look-back from 41.5.
		expect(timeline.at(10.5)).toEqual({ rows: [] });
		// B still shows, being the latest.
		expect(timeline.at(100)).toEqual(caption("B"));
	});

	it("clears to nothing until the next caption", () => {
		const timeline = new Timeline();
		timeline.push(1, caption("ONE"));
		timeline.clear(2);
		expect(timeline.at(3)).toEqual({ rows: [] });
		timeline.push(4, caption("FOUR"));
		expect(timeline.at(4)).toEqual(caption("FOUR"));
	});

	it("shows captions queued past a finish, then nothing once past the last", () => {
		const timeline = new Timeline();
		timeline.push(10, caption("A"));
		timeline.push(12, caption("B"));
		// The finish arrived when the other media had only reached 11.
		timeline.finish(11, true);
		expect(timeline.at(11.5)).toEqual(caption("A"));
		expect(timeline.at(12)).toEqual(caption("B"));
		expect(timeline.at(12.1)).toEqual({ rows: [] });
	});

	it("keeps the last caption up until the playhead passes a later finish", () => {
		const timeline = new Timeline();
		timeline.push(10, caption("A"));
		timeline.finish(20, true);
		expect(timeline.at(20)).toEqual(caption("A"));
		expect(timeline.at(20.1)).toEqual({ rows: [] });
	});

	it("holds a final caption with no clear until the declared end", () => {
		const timeline = new Timeline();
		timeline.push(7, caption("FIRST"));
		timeline.clear(10);
		timeline.push(12, caption("LAST"));
		// The finish arrived ahead of the catalog's end, when the other media had only reached 11.
		timeline.finish(11, true);
		timeline.finish(15);
		expect(timeline.at(11.9)).toEqual({ rows: [] });
		expect(timeline.at(12)).toEqual(caption("LAST"));
		expect(timeline.at(14.9)).toEqual(caption("LAST"));
		expect(timeline.at(15)).toEqual({ rows: [] });
		expect(timeline.at(60)).toEqual({ rows: [] });
	});
});
