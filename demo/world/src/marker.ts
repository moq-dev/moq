/**
 * The input sequence a producer may draw into the top left corner of the picture.
 *
 * 34 cells in 17 columns: white, black, then the 32 bits of the sequence, lowest first. It names no
 * viewer, so only a session known to have one viewer can read it.
 *
 * @module
 */

const CELL = 6;
const COLUMNS = 17;

/** The marker's width in pixels. */
export const MARKER_WIDTH: number = CELL * COLUMNS;
/** The marker's height in pixels. */
export const MARKER_HEIGHT: number = CELL * 2;

/** Read the sequence from the RGBA pixels of the marker's corner, or `undefined` without a marker. */
export function readMarker(data: Uint8ClampedArray): number | undefined {
	const intensity = (index: number) => {
		const x = (index % COLUMNS) * CELL + CELL / 2;
		const y = Math.floor(index / COLUMNS) * CELL + CELL / 2;
		return data[(y * MARKER_WIDTH + x) * 4];
	};
	// Lossy video blurs the reference cells, but never toward each other.
	if (intensity(0) < 190 || intensity(1) > 65) return undefined;
	let sequence = 0;
	for (let bit = 0; bit < 32; bit += 1) {
		if (intensity(bit + 2) > 128) sequence += 2 ** bit;
	}
	return sequence;
}
