import { expect, test } from "bun:test";
import { MARKER_HEIGHT, MARKER_WIDTH, readMarker } from "./marker.ts";

// Draws the cells `mark_frame` in rs/moq-world does.
function draw(cells: boolean[], [black, white]: [number, number]): Uint8ClampedArray {
	const data = new Uint8ClampedArray(MARKER_WIDTH * MARKER_HEIGHT * 4);
	for (let y = 0; y < MARKER_HEIGHT; y += 1) {
		for (let x = 0; x < MARKER_WIDTH; x += 1) {
			const cell = Math.floor(y / 6) * 17 + Math.floor(x / 6);
			data.fill(cells[cell] ? white : black, (y * MARKER_WIDTH + x) * 4, (y * MARKER_WIDTH + x) * 4 + 4);
		}
	}
	return data;
}

const bits = (sequence: number) => Array.from({ length: 32 }, (_, bit) => ((sequence >>> bit) & 1) === 1);

test.each([0, 1, 2, 0x80000000, 0xdeadbeef, 0xffffffff])("sequence %d survives the picture", (sequence) => {
	const cells = [true, false, ...bits(sequence)];
	expect(readMarker(draw(cells, [0, 255]))).toBe(sequence);
	// Limited range video and lossy coding bring the cells closer together.
	expect(readMarker(draw(cells, [40, 210]))).toBe(sequence);
});

test("a picture without the reference cells has no marker", () => {
	expect(readMarker(draw([], [0, 255]))).toBeUndefined();
	expect(readMarker(draw(new Array(34).fill(true), [0, 255]))).toBeUndefined();
});
