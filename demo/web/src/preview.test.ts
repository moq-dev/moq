import { expect, test } from "bun:test";
import { type Activation, engaged, preview, type Tile, unmuted } from "./preview.ts";

const idle: Tile = { visible: true, thumbnail: true, engaged: false, active: false };

test("an offscreen tile holds nothing unless active, even engaged or without a still", () => {
	for (const thumbnail of [true, false, undefined]) {
		for (const engaged of [true, false]) {
			expect(preview({ visible: false, thumbnail, engaged, active: false })).toEqual({
				connect: false,
				play: false,
				read: false,
			});
			// The active tile keeps its sound and stats, but no picture.
			expect(preview({ visible: false, thumbnail, engaged, active: true })).toEqual({
				connect: true,
				play: false,
				read: false,
			});
		}
	}
});

test("a visible tile plays nothing until its catalog says whether a still exists", () => {
	expect(preview({ ...idle, thumbnail: undefined })).toEqual({ connect: true, play: false, read: false });
	expect(preview({ ...idle, thumbnail: undefined, engaged: true })).toEqual({
		connect: true,
		play: false,
		read: false,
	});
});

test("a visible idle tile reads its still instead of playing", () => {
	expect(preview(idle)).toEqual({ connect: true, play: false, read: true });
});

test("hover or focus starts playback and stops reading, and letting go restores the still", () => {
	const steps = [idle, { ...idle, engaged: true }, idle].map(preview);
	expect(steps).toEqual([
		{ connect: true, play: false, read: true },
		{ connect: true, play: true, read: false },
		// `read` turning true again is what fetches a fresh still for the restored tile.
		{ connect: true, play: false, read: true },
	]);
});

test("scrolling back on screen reads a fresh still", () => {
	const steps = [idle, { ...idle, visible: false }, idle].map((tile) => preview(tile).read);
	expect(steps).toEqual([true, false, true]);
});

test("a visible broadcast without a still plays as before and reads nothing", () => {
	expect(preview({ ...idle, thumbnail: false })).toEqual({ connect: true, play: true, read: false });
});

const still = { hovered: false, focused: false };

test("only a touch activation engages, and only until another activation replaces it", () => {
	// Tap A, then tap B: B plays, A returns to its still.
	let active: Activation = { name: "a", touch: true };
	expect(engaged("a", { ...still, active })).toBe(true);
	active = { name: "b", touch: true };
	expect(engaged("a", { ...still, active })).toBe(false);
	expect(engaged("b", { ...still, active })).toBe(true);
	// Keyboard-activating A again is no tap: once focus leaves, A shows its still.
	active = { name: "a", touch: false };
	expect(engaged("a", { ...still, active })).toBe(false);
	expect(engaged("a", { ...still, focused: true, active })).toBe(true);
	expect(engaged("b", { ...still, active })).toBe(false);
	// A click activates for sound alone.
	expect(engaged("a", { ...still, active: { name: "a", touch: false } })).toBe(false);
	expect(engaged("a", { ...still, hovered: true, active: undefined })).toBe(true);
});

test("unmuting a tile from its controls makes it the only one with sound", () => {
	const tiles = ["a", "b"];
	const sound = (active: Activation | undefined) => tiles.filter((name) => active?.name === name);
	let active: Activation | undefined = { name: "a", touch: true };
	// The keyboard unmutes B's player while A is active.
	active = unmuted("b", active);
	expect(sound(active)).toEqual(["b"]);
	expect(active).toEqual({ name: "b", touch: false });
	// Unmuting the active tile keeps its activation, touch included.
	const tapped: Activation = { name: "a", touch: true };
	expect(unmuted("a", tapped)).toBe(tapped);
	expect(sound(unmuted("a", undefined))).toEqual(["a"]);
});
