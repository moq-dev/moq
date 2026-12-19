import type { Caption, Channel, Color, Row, Span } from "./model.ts";

export type { Caption, Channel, Color, Span } from "./model.ts";

// Every channel, in order.
const CHANNELS: readonly Channel[] = ["CC1", "CC2", "CC3", "CC4"];

/** The {@link Channel} named exactly `value`, or undefined for any other string. */
export function channel(value: string): Channel | undefined {
	return CHANNELS.find((channel) => channel === value);
}

/**
 * The channel a `cea608` rendition carries: its `channel`, else undefined, for a track (such as one
 * converted from MSF) whose bytes are decoded unfiltered. `label` is only a display name.
 */
export function rendition(config: { channel?: string }): Channel | undefined {
	return channel(config.channel ?? "");
}

/** The grid every caption is laid out on. */
export const ROWS = 15;
export const COLUMNS = 32;

type Style = { color: Color; italic: boolean; underline: boolean };
type Cell = Style & { char: string };
type Memory = (Cell | undefined)[][];

// Where characters go: pop-on loads the hidden memory until EOC swaps it in, paint-on and roll-up
// write the displayed one, and text mode belongs to another service, so its characters are dropped.
type Mode =
	| { kind: "unsynced" }
	| { kind: "popon" }
	| { kind: "painton" }
	| { kind: "rollup"; depth: number }
	| { kind: "text" };

const COLORS: readonly Color[] = ["white", "green", "blue", "cyan", "red", "yellow", "magenta"];
const PLAIN: Style = { color: "white", italic: false, underline: false };

// Preamble address code rows for first bytes 0x10..0x17 (0x18..0x1F on data channel 2), by whether the second
// byte is in 0x40..0x5F or 0x60..0x7F (CEA-608-E Table 53). Zero marks a pair with no row.
const PAC_ROWS: readonly [number, number][] = [
	[11, 0],
	[1, 2],
	[3, 4],
	[12, 13],
	[14, 15],
	[5, 6],
	[7, 8],
	[9, 10],
];

// The basic character set is ASCII apart from these codes.
const BASIC = new Map<number, string>([
	[0x2a, "\u00e1"],
	[0x5c, "\u00e9"],
	[0x5e, "\u00ed"],
	[0x5f, "\u00f3"],
	[0x60, "\u00fa"],
	[0x7b, "\u00e7"],
	[0x7c, "\u00f7"],
	[0x7d, "\u00d1"],
	[0x7e, "\u00f1"],
	[0x7f, "\u2588"],
]);

// Special characters, second bytes 0x30..0x3F after 0x11. 0x39 is the transparent space.
const SPECIAL = "\u00ae\u00b0\u00bd\u00bf\u2122\u00a2\u00a3\u266a\u00e0\u00a0\u00e8\u00e2\u00ea\u00ee\u00f4\u00fb";

// Extended characters, second bytes 0x20..0x3F after 0x12 (Spanish, French, miscellaneous) and
// 0x13 (Portuguese, German, Danish).
const EXTENDED_12 =
	"\u00c1\u00c9\u00d3\u00da\u00dc\u00fc\u00b4\u00a1*\u2018-\u00a9\u2120\u00b7\u201c\u201d" +
	"\u00c0\u00c2\u00c7\u00c8\u00ca\u00cb\u00eb\u00ce\u00cf\u00ef\u00d4\u00d9\u00f9\u00db\u00ab\u00bb";
const EXTENDED_13 =
	"\u00c3\u00e3\u00cd\u00cc\u00ec\u00d2\u00f2\u00d5\u00f5{}\\^_|~" +
	"\u00c4\u00e4\u00d6\u00f6\u00df\u00a5\u00a4\u00a6\u00c5\u00e5\u00d8\u00f8\u250c\u2510\u2514\u2518";

// Strip the odd parity bit, or undefined when the byte fails it.
function parity(byte: number): number | undefined {
	let ones = 0;
	for (let bits = byte; bits; bits >>= 1) ones += bits & 1;
	return ones % 2 === 1 ? byte & 0x7f : undefined;
}

function memory(): Memory {
	return Array.from({ length: ROWS }, () => new Array<Cell | undefined>(COLUMNS).fill(undefined));
}

/**
 * Decodes one CEA-608 service into a {@link Caption}.
 *
 * Feed it each byte pair of the service's field in presentation order: CC1 and CC2 are data
 * channels 1 and 2 of field 1, and CC3 and CC4 those of field 2. Built without a channel, it decodes
 * whichever data channel the pairs address, for a track that holds one channel's pairs but does not
 * say which. Pop-on, roll-up and paint-on captions are all resolved here, so the caller only renders what
 * {@link Decoder.caption} returns. It holds no timers and touches no DOM: timing is the caller's,
 * through the order of its pairs.
 */
export class Decoder {
	/** The service this decodes, or undefined to decode whichever data channel the pairs address. */
	readonly channel?: Channel;
	// The data channel of the service within its field, or undefined for any.
	readonly #data?: 1 | 2;

	#displayed = memory();
	#hidden = memory();
	#mode: Mode = { kind: "unsynced" };
	// The cursor, as a zero-based row and column. The column reaches COLUMNS once a character lands in
	// the last column, so an extended character or backspace after it still steps back onto that cell.
	#row = ROWS - 1;
	#column = 0;
	#style: Style = PLAIN;
	// The data channel the last control code addressed. Characters belong to it, so none count
	// until a control code says which service they are for.
	#channel?: 1 | 2;
	// The last control pair, whose repeat in the next pair is the redundant copy of it.
	#last?: [number, number];
	// Inside an XDS packet, whose bytes are not caption characters, until a control code or its end.
	#xds = false;

	constructor(channel?: Channel) {
		if (!channel) return;
		this.channel = channel;
		this.#data = channel === "CC1" || channel === "CC3" ? 1 : 2;
	}

	// Whether characters now belong to the decoded service: some control code addressed it.
	#addressed(): boolean {
		return this.#channel !== undefined && (this.#data === undefined || this.#channel === this.#data);
	}

	/**
	 * Process one byte pair, parity bits included. Returns whether the displayed caption changed.
	 *
	 * A control code is sent twice in successive frames: a repeat right after an identical code is
	 * dropped, so a third copy counts again. Null padding between the copies does not separate them,
	 * since an encoder pads every frame without one. A control code with a parity error is dropped,
	 * which is what the redundant copy is for. A character byte with a parity error is dropped alone.
	 */
	push(first: number, second: number): boolean {
		const a = parity(first);
		const b = parity(second);
		if (a === 0 && b === 0) return false;
		const last = this.#last;
		this.#last = undefined;

		if ((first & 0x70) === 0x10) {
			if (a === undefined || b === undefined) return false;
			if (last && last[0] === a && last[1] === b) return false;
			this.#last = [a, b];
			this.#xds = false;
			return this.#control(a, b);
		}

		// XDS (field 2): 0x01..0x0E start or continue a packet, and 0x0F with its checksum ends it.
		if (a !== undefined && a > 0 && a < 0x10) {
			this.#xds = a !== 0x0f;
			return false;
		}
		if (this.#xds || !this.#addressed()) return false;
		let changed = false;
		for (const byte of [a, b]) {
			if (byte !== undefined && byte >= 0x20)
				changed = this.#write(BASIC.get(byte) ?? String.fromCharCode(byte)) || changed;
		}
		return changed;
	}

	/** The caption on display now. */
	caption(): Caption {
		const rows: Row[] = [];
		for (let row = 0; row < ROWS; row++) {
			const cells = this.#displayed[row];
			const first = cells.findIndex((cell) => cell !== undefined);
			if (first < 0) continue;
			const end = cells.findLastIndex((cell) => cell !== undefined) + 1;

			const spans: Span[] = [];
			let style: Style = PLAIN;
			for (let column = first; column < end; column++) {
				// A cell skipped by a tab offset shows as a space in the style before it.
				const cell = cells[column] ?? { ...style, char: " " };
				style = cell;
				const span = spans.at(-1);
				if (
					span &&
					span.color === cell.color &&
					span.italic === cell.italic &&
					span.underline === cell.underline
				) {
					span.text += cell.char;
				} else {
					spans.push({ text: cell.char, color: cell.color, italic: cell.italic, underline: cell.underline });
				}
			}
			if (spans.some((span) => /\S/.test(span.text))) rows.push({ row: row + 1, indent: first, spans });
		}
		return { rows };
	}

	/** Forget everything, as after a break in the stream. */
	reset(): void {
		this.#displayed = memory();
		this.#hidden = memory();
		this.#mode = { kind: "unsynced" };
		this.#row = ROWS - 1;
		this.#column = 0;
		this.#style = PLAIN;
		this.#channel = undefined;
		this.#last = undefined;
		this.#xds = false;
	}

	// A two-byte code whose first byte, parity stripped, is 0x10..0x1F.
	#control(a: number, b: number): boolean {
		if (b < 0x20) return false;
		this.#channel = a & 0x08 ? 2 : 1;
		if (!this.#addressed()) return false;
		const group = a & 0x07;

		if (b >= 0x40) return this.#preamble(group, b);
		if (group === 1 && b < 0x30) return this.#midRow(b);
		if (group === 1) return this.#write(SPECIAL[b - 0x30]);
		if (group === 2 || group === 3) {
			// An extended character replaces the basic one sent before it for older decoders.
			if (this.#column > 0) this.#column--;
			return this.#write((group === 2 ? EXTENDED_12 : EXTENDED_13)[b - 0x20]);
		}
		// Field 2 sends the miscellaneous commands with 0x15 in place of field 1's 0x14.
		if ((group === 4 || group === 5) && b < 0x30) return this.#command(b);
		if (group === 7 && b >= 0x21 && b <= 0x23) {
			// Past the last column, a tab keeps the cursor there rather than moving it back onto a cell.
			if (this.#column < COLUMNS) this.#column = Math.min(this.#column + b - 0x20, COLUMNS - 1);
			return false;
		}
		// Background attributes, and codes this decoder has no use for.
		return false;
	}

	#preamble(group: number, b: number): boolean {
		const row = PAC_ROWS[group][b & 0x20 ? 1 : 0];
		if (row === 0) return false;

		const attribute = b & 0x1f;
		if (attribute < 0x10) {
			const color = attribute >> 1;
			this.#style = { color: COLORS[color] ?? "white", italic: color === 7, underline: !!(attribute & 1) };
			this.#column = 0;
		} else {
			// Indent codes set white.
			this.#style = { ...PLAIN, underline: !!(attribute & 1) };
			this.#column = ((attribute - 0x10) >> 1) * 4;
		}

		let changed = false;
		const mode = this.#mode;
		// A roll-up base row sits low enough for the whole window to fit above it.
		const base = mode.kind === "rollup" ? Math.max(row - 1, mode.depth - 1) : row - 1;
		if (mode.kind === "rollup" && base !== this.#row) {
			// Moving the base row moves the whole roll-up window with it.
			changed = this.#move(base, mode.depth);
		}
		this.#row = base;
		return changed;
	}

	// A mid-row code takes one cell, shown as a space, and styles the characters after it. A color
	// turns italics off; the italics code keeps the color.
	#midRow(b: number): boolean {
		const code = (b - 0x20) >> 1;
		const underline = !!(b & 1);
		this.#style =
			code === 7
				? { ...this.#style, italic: true, underline }
				: { color: COLORS[code], italic: false, underline };
		return this.#write(" ");
	}

	// Miscellaneous control codes, second bytes 0x20..0x2F after 0x14 or 0x15 (CEA-608-E Table 52).
	#command(b: number): boolean {
		switch (b) {
			case 0x20: // RCL
				this.#mode = { kind: "popon" };
				return false;
			case 0x21: {
				// BS
				if (this.#column === 0) return false;
				this.#column--;
				const target = this.#target();
				if (!target) return false;
				target[this.#row][this.#cell()] = undefined;
				return target === this.#displayed;
			}
			case 0x24: {
				// DER
				const target = this.#target();
				if (!target) return false;
				target[this.#row].fill(undefined, this.#cell());
				return target === this.#displayed;
			}
			case 0x25:
			case 0x26:
			case 0x27: {
				// RU2, RU3, RU4: pop-on or paint-on captions in either memory are erased.
				const depth = b - 0x23;
				let changed = false;
				if (this.#mode.kind !== "rollup") {
					changed = this.#erase("displayed");
					this.#erase("hidden");
				}
				this.#mode = { kind: "rollup", depth };
				this.#row = Math.max(this.#row, depth - 1);
				this.#column = 0;
				return this.#move(this.#row, depth) || changed;
			}
			case 0x29: // RDC
				this.#mode = { kind: "painton" };
				return false;
			case 0x2a: // TR
			case 0x2b: // RTD
				this.#mode = { kind: "text" };
				return false;
			case 0x2c: // EDM
				return this.#erase("displayed");
			case 0x2d: // CR
				// A continuous roll-up stream may never repeat RU. Use the smallest window until it does.
				if (this.#mode.kind === "unsynced") {
					this.#mode = { kind: "rollup", depth: 2 };
					this.#row = Math.max(this.#row, 1);
					this.#column = 0;
					return false;
				}
				return this.#carriageReturn();
			case 0x2e: // ENM
				if (this.#mode.kind === "unsynced") this.#mode = { kind: "popon" };
				this.#erase("hidden");
				return false;
			case 0x2f: {
				// EOC ends a potentially partial cue on join. Start loading the next one without swapping.
				const swap = this.#mode.kind !== "unsynced";
				if (swap) [this.#displayed, this.#hidden] = [this.#hidden, this.#displayed];
				this.#mode = { kind: "popon" };
				this.#column = 0;
				return swap;
			}
			default: // FON, and the reserved codes
				return false;
		}
	}

	// In roll-up, scroll the window up a row and return the cursor to the start of the base row.
	#carriageReturn(): boolean {
		const mode = this.#mode;
		if (mode.kind !== "rollup") return false;
		const rows = this.#displayed;
		const top = Math.max(0, this.#row - mode.depth + 1);
		for (let row = top; row < this.#row; row++) rows[row] = rows[row + 1];
		rows[this.#row] = new Array<Cell | undefined>(COLUMNS).fill(undefined);
		this.#column = 0;
		return true;
	}

	// Place the roll-up window's rows so the base row lands on `base`, erasing every row outside it.
	#move(base: number, depth: number): boolean {
		const rows = this.#displayed;
		const shift = base - this.#row;
		const next = memory();
		let changed = shift !== 0;
		for (let row = 0; row < ROWS; row++) {
			if (!rows[row].some((cell) => cell !== undefined)) continue;
			const to = row + shift;
			if (to > base - depth && to <= base) next[to] = rows[row];
			else changed = true;
		}
		this.#displayed = next;
		return changed;
	}

	#erase(which: "displayed" | "hidden"): boolean {
		const rows = which === "displayed" ? this.#displayed : this.#hidden;
		const changed = rows.some((row) => row.some((cell) => cell !== undefined));
		if (which === "displayed") this.#displayed = memory();
		else this.#hidden = memory();
		return changed;
	}

	// A row address identifies the channel but can arrive midway through a caption.
	#target(): Memory | undefined {
		switch (this.#mode.kind) {
			case "popon":
				return this.#hidden;
			case "painton":
			case "rollup":
				return this.#displayed;
			case "unsynced":
			case "text":
				return undefined;
		}
	}

	// The cell under the cursor: the last column once the cursor passed it.
	#cell(): number {
		return Math.min(this.#column, COLUMNS - 1);
	}

	// Write a character at the cursor. Past the last column, each character overwrites it.
	#write(char: string): boolean {
		const target = this.#target();
		if (!target) return false;
		target[this.#row][this.#cell()] = { ...this.#style, char };
		this.#column = Math.min(this.#column + 1, COLUMNS);
		return target === this.#displayed;
	}
}
