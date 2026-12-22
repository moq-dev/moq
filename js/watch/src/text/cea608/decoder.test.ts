import { describe, expect, it } from "bun:test";
import { type Caption, Decoder, type Span } from "./decoder.ts";
import { channel } from "./model.ts";

// Set bit 7 so the byte has odd parity, as CEA-608 sends it.
function odd(byte: number): number {
	let ones = 0;
	for (let bits = byte; bits; bits >>= 1) ones += bits & 1;
	return ones % 2 === 1 ? byte : byte | 0x80;
}

// A control code as an encoder sends it on field 1: twice, in successive frames.
function control(a: number, b: number): [number, number][] {
	return [
		[odd(a), odd(b)],
		[odd(a), odd(b)],
	];
}

// Text as basic character pairs, the last padded with a null.
function text(value: string): [number, number][] {
	const pairs: [number, number][] = [];
	for (let i = 0; i < value.length; i += 2) {
		pairs.push([odd(value.charCodeAt(i)), odd(i + 1 < value.length ? value.charCodeAt(i + 1) : 0)]);
	}
	return pairs;
}

const RCL = control(0x14, 0x20);
const BS = control(0x14, 0x21);
const DER = control(0x14, 0x24);
const RU2 = control(0x14, 0x25);
const RU3 = control(0x14, 0x26);
const RDC = control(0x14, 0x29);
const TR = control(0x14, 0x2a);
const EDM = control(0x14, 0x2c);
const CR = control(0x14, 0x2d);
const ENM = control(0x14, 0x2e);
const EOC = control(0x14, 0x2f);
// Row 15, column 0, white.
const PAC15 = control(0x14, 0x60);

// Feed every pair, returning whether any changed the display.
function feed(decoder: Decoder, ...groups: [number, number][][]): boolean {
	let changed = false;
	for (const [a, b] of groups.flat()) changed = decoder.push(a, b) || changed;
	return changed;
}

// Each displayed row as its row number and plain text.
function lines(caption: Caption): [number, string][] {
	return caption.rows.map((row) => [row.row, row.spans.map((span) => span.text).join("")]);
}

const white = (text: string): Span => ({ text, color: "white", italic: false, underline: false });

describe("cold join", () => {
	it("skips a partial pop-on swap and accepts the next cue without ENM or RCL", () => {
		const decoder = new Decoder("CC1");
		expect(feed(decoder, PAC15, text("SECOND ROW"), EOC)).toBe(false);
		expect(lines(decoder.caption())).toEqual([]);
		feed(decoder, PAC15, text("FULL"), EOC);
		expect(lines(decoder.caption())).toEqual([[15, "FULL"]]);
	});

	it("starts a clean pop-on cue at ENM or RCL", () => {
		for (const start of [ENM, RCL]) {
			const decoder = new Decoder("CC1");
			feed(decoder, PAC15, text("PARTIAL"), start, PAC15, text("NEW"), EOC);
			expect(lines(decoder.caption())).toEqual([[15, "NEW"]]);
		}
	});

	it("starts a fresh roll-up line at CR without a window command", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, PAC15, text("PARTIAL"), CR, text("ONE"), CR, text("TWO"));
		expect(lines(decoder.caption())).toEqual([
			[14, "ONE"],
			[15, "TWO"],
		]);
	});

	it("paints from RDC without saving earlier text for a later swap", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, PAC15, text("PARTIAL"), RDC, text("NEW"));
		expect(decoder.caption().rows).toEqual([{ row: 15, indent: 0, spans: [white("NEW")] }]);
		feed(decoder, EOC);
		expect(lines(decoder.caption())).toEqual([]);
	});
});

describe("pop-on", () => {
	it("loads off screen and shows on EOC", () => {
		const decoder = new Decoder("CC1");
		expect(feed(decoder, RCL, ENM, PAC15, text("HELLO"))).toBe(false);
		expect(decoder.caption()).toEqual({ rows: [] });

		expect(feed(decoder, EOC)).toBe(true);
		expect(decoder.caption()).toEqual({ rows: [{ row: 15, indent: 0, spans: [white("HELLO")] }] });
	});

	it("swaps the memories again on the next EOC, and EDM erases the display", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RCL, PAC15, text("ONE"), EOC);
		feed(decoder, RCL, ENM, PAC15, text("TWO"));
		expect(lines(decoder.caption())).toEqual([[15, "ONE"]]);
		feed(decoder, EOC);
		expect(lines(decoder.caption())).toEqual([[15, "TWO"]]);

		expect(feed(decoder, EDM)).toBe(true);
		expect(decoder.caption()).toEqual({ rows: [] });
	});
});

describe("roll-up", () => {
	it("scrolls within the window on each CR", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RU2, CR, text("AB"));
		expect(lines(decoder.caption())).toEqual([[15, "AB"]]);

		feed(decoder, RU2, CR, text("CD"));
		expect(lines(decoder.caption())).toEqual([
			[14, "AB"],
			[15, "CD"],
		]);

		// Two rows deep, so the oldest row scrolls off.
		feed(decoder, RU2, CR, text("EF"));
		expect(lines(decoder.caption())).toEqual([
			[14, "CD"],
			[15, "EF"],
		]);
	});

	it("erases rows outside a shallower window, and pop-on captions on entry", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RCL, PAC15, text("POP"), EOC);
		feed(decoder, RU3);
		expect(decoder.caption()).toEqual({ rows: [] });

		feed(decoder, text("A"), CR, text("B"), CR, text("C"));
		expect(lines(decoder.caption())).toEqual([
			[13, "A"],
			[14, "B"],
			[15, "C"],
		]);
		feed(decoder, RU2);
		expect(lines(decoder.caption())).toEqual([
			[14, "B"],
			[15, "C"],
		]);
	});

	it("moves the window with a PAC to another base row", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RU2, text("A"), CR, text("B"));
		// Row 5, column 0.
		feed(decoder, control(0x15, 0x40));
		expect(lines(decoder.caption())).toEqual([
			[4, "A"],
			[5, "B"],
		]);
	});

	it("keeps the base row low enough for the whole window", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RU2, text("A"), CR, text("B"));
		// Row 1, column 0: a two-row window's base is row 2 at the highest.
		feed(decoder, control(0x11, 0x40));
		expect(lines(decoder.caption())).toEqual([
			[1, "A"],
			[2, "B"],
		]);
	});
});

describe("paint-on", () => {
	it("writes straight to the display", () => {
		const decoder = new Decoder("CC1");
		// Row 1, indent 4.
		expect(feed(decoder, RDC, control(0x11, 0x52), text("HI"))).toBe(true);
		expect(decoder.caption()).toEqual({ rows: [{ row: 1, indent: 4, spans: [white("HI")] }] });

		// BS and DER edit the displayed row in place.
		feed(decoder, BS);
		expect(lines(decoder.caption())).toEqual([[1, "H"]]);
		feed(decoder, control(0x11, 0x52), DER);
		expect(decoder.caption()).toEqual({ rows: [] });
	});
});

describe("preamble address codes", () => {
	it("place the cursor on every row", () => {
		// First bytes for rows 1..15, and whether the second byte is in 0x60..0x7F.
		const codes: [number, boolean][] = [
			[0x11, false],
			[0x11, true],
			[0x12, false],
			[0x12, true],
			[0x15, false],
			[0x15, true],
			[0x16, false],
			[0x16, true],
			[0x17, false],
			[0x17, true],
			[0x10, false],
			[0x13, false],
			[0x13, true],
			[0x14, false],
			[0x14, true],
		];
		const decoder = new Decoder("CC1");
		feed(decoder, RDC);
		codes.forEach(([first, high], i) => {
			feed(decoder, control(first, high ? 0x60 : 0x40), text(String.fromCharCode(0x41 + i)));
		});
		expect(lines(decoder.caption())).toEqual(codes.map((_, i) => [i + 1, String.fromCharCode(0x41 + i)]));
	});

	it("set indents, colors, underline and italics", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RDC);
		// Row 1 indent 28 underlined, row 2 cyan, row 3 white italics underlined.
		feed(decoder, control(0x11, 0x5f), text("X"));
		feed(decoder, control(0x11, 0x66), text("Y"));
		feed(decoder, control(0x12, 0x4f), text("Z"));
		expect(decoder.caption().rows).toEqual([
			{ row: 1, indent: 28, spans: [{ text: "X", color: "white", italic: false, underline: true }] },
			{ row: 2, indent: 0, spans: [{ text: "Y", color: "cyan", italic: false, underline: false }] },
			{ row: 3, indent: 0, spans: [{ text: "Z", color: "white", italic: true, underline: true }] },
		]);
	});
});

describe("mid-row codes", () => {
	it("take a cell and restyle what follows", () => {
		const decoder = new Decoder("CC1");
		// Red, then italics underlined, which keeps the red, then green, which ends the italics.
		feed(decoder, RDC, PAC15, text("A"), control(0x11, 0x28), text("B"));
		feed(decoder, control(0x11, 0x2f), text("C"), control(0x11, 0x22), text("D"));
		expect(decoder.caption().rows).toEqual([
			{
				row: 15,
				indent: 0,
				spans: [
					white("A"),
					{ text: " B", color: "red", italic: false, underline: false },
					{ text: " C", color: "red", italic: true, underline: true },
					{ text: " D", color: "green", italic: false, underline: false },
				],
			},
		]);
	});
});

describe("characters", () => {
	it("map the basic, special and extended sets", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RDC, PAC15, [[odd(0x2a), odd(0x7e)]]);
		// A music note, then extended characters, each replacing the basic fallback sent before it.
		feed(decoder, control(0x11, 0x37), text("E"), control(0x12, 0x21), text("s"), control(0x13, 0x34));
		expect(lines(decoder.caption())).toEqual([[15, "\u00e1\u00f1\u266a\u00c9\u00df"]]);
	});

	it("replace or erase the last column's character once the cursor passed it", () => {
		const decoder = new Decoder("CC1");
		const full = "0123456789ABCDEFGHIJKLMNOPQRSTUV";
		// An extended character replaces the fallback written in column 32, not the one before it.
		feed(decoder, RDC, PAC15, text(full.slice(0, 31)), text("E"), control(0x12, 0x21));
		expect(lines(decoder.caption())).toEqual([[15, `${full.slice(0, 31)}\u00c9`]]);
		// A backspace erases column 32, and a character after it lands there again.
		feed(decoder, BS);
		expect(lines(decoder.caption())).toEqual([[15, full.slice(0, 31)]]);
		feed(decoder, text("V"));
		expect(lines(decoder.caption())).toEqual([[15, full]]);
		// Further characters overwrite column 32.
		feed(decoder, text("XY"));
		expect(lines(decoder.caption())).toEqual([[15, `${full.slice(0, 31)}Y`]]);
	});

	it("keep a tab past the last column from moving the cursor back onto it", () => {
		const decoder = new Decoder("CC1");
		const full = "0123456789ABCDEFGHIJKLMNOPQRSTUV";
		// TO1 after a full row, then a backspace: it erases column 32, as without the tab.
		feed(decoder, RDC, PAC15, text(full), control(0x17, 0x21), BS);
		expect(lines(decoder.caption())).toEqual([[15, full.slice(0, 31)]]);
	});

	it("tab offsets leave a gap shown as spaces", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RDC, PAC15, text("A"), control(0x17, 0x23), text("B"));
		expect(lines(decoder.caption())).toEqual([[15, "A   B"]]);
	});

	it("are dropped in text mode", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, TR, text("XDS-ish text"));
		feed(decoder, RDC, PAC15, text("OK"));
		expect(lines(decoder.caption())).toEqual([[15, "OK"]]);
	});
});

describe("transmission", () => {
	it("drops the redundant copy of a control code, so three CRs act as two", () => {
		const two = new Decoder("CC1");
		feed(two, RU2, CR, text("A"), CR);
		expect(lines(two.caption())).toEqual([[14, "A"]]);

		const three = new Decoder("CC1");
		feed(three, RU2, CR, text("A"), CR, [CR[0]]);
		expect(three.caption()).toEqual({ rows: [] });
	});

	it("counts a repeat again once another pair came between", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RU2, CR, text("A"));
		feed(decoder, [CR[0]], text("B"), [CR[0]]);
		expect(lines(decoder.caption())).toEqual([[14, "B"]]);
	});

	it("ignores null padding, which does not separate the two copies", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RCL, PAC15, text("HI"));
		const nulls: [number, number][] = new Array(19).fill([0x80, 0x80]);
		// Each copy of EOC in its own frame, padded as an encoder pads field 1.
		expect(feed(decoder, [EOC[0]], nulls, [EOC[1]], nulls)).toBe(true);
		expect(lines(decoder.caption())).toEqual([[15, "HI"]]);
	});

	it("drops a control code with a parity error and keeps its copy", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RCL, PAC15, text("HI"));
		// The first EOC lost its parity bit, so nothing shows; the second copy still flips the memories.
		const [eoc] = EOC;
		expect(feed(decoder, [[eoc[0] ^ 0x80, eoc[1]]])).toBe(false);
		expect(decoder.caption()).toEqual({ rows: [] });
		expect(feed(decoder, [eoc])).toBe(true);
		expect(lines(decoder.caption())).toEqual([[15, "HI"]]);
	});

	it("drops a character byte with a parity error and keeps the other", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RDC, PAC15, [[odd(0x41) ^ 0x80, odd(0x42)]]);
		expect(lines(decoder.caption())).toEqual([[15, "B"]]);
	});

	it("ignores CC2, and characters until a control code names CC1", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, text("STRAY"));
		feed(decoder, RCL, PAC15, text("CC1"), EOC);

		// The same commands on data channel 2, whose first bytes have 0x08 set.
		feed(decoder, control(0x1c, 0x20), control(0x1c, 0x2e), control(0x1c, 0x60), text("CC2"), control(0x1c, 0x2f));
		feed(decoder, control(0x1c, 0x2c));
		expect(lines(decoder.caption())).toEqual([[15, "CC1"]]);
	});

	it("forgets everything on reset", () => {
		const decoder = new Decoder("CC1");
		feed(decoder, RDC, PAC15, text("GONE"));
		decoder.reset();
		expect(decoder.caption()).toEqual({ rows: [] });
		// Characters wait for a control code again.
		feed(decoder, text("STRAY"));
		expect(decoder.caption()).toEqual({ rows: [] });
	});
});

describe("channels", () => {
	// A pop-on caption on data channel `data` of a field, whose misc commands start `misc`.
	function popOn(misc: number, data: 1 | 2, value: string): [number, number][][] {
		const dc = data === 2 ? 0x08 : 0;
		return [
			control(misc | dc, 0x20),
			control(misc | dc, 0x2e),
			control(0x14 | dc, 0x60),
			text(value),
			control(misc | dc, 0x2f),
		];
	}

	it("decode CC2 on data channel 2 of field 1, and not CC1's text", () => {
		const cc2 = new Decoder("CC2");
		feed(cc2, ...popOn(0x14, 1, "ONE"), ...popOn(0x14, 2, "TWO"));
		expect(lines(cc2.caption())).toEqual([[15, "TWO"]]);
	});

	it("decode CC3 and CC4 from field 2 commands, which start 0x15", () => {
		const cc3 = new Decoder("CC3");
		const cc4 = new Decoder("CC4");
		const field2 = [...popOn(0x15, 1, "TRES"), ...popOn(0x15, 2, "CUATRO")];
		feed(cc3, ...field2);
		feed(cc4, ...field2);
		expect(lines(cc3.caption())).toEqual([[15, "TRES"]]);
		expect(lines(cc4.caption())).toEqual([[15, "CUATRO"]]);
	});

	it("skip XDS packets on field 2, and resume captions at the next control code", () => {
		const cc3 = new Decoder("CC3");
		feed(cc3, control(0x15, 0x29), control(0x14, 0x60), text("A"));
		// Start of a current-class program name packet, its text, then the end code and checksum.
		feed(cc3, [[odd(0x01), odd(0x03)]], text("NEWS"), [[odd(0x0f), odd(0x1d)]]);
		expect(lines(cc3.caption())).toEqual([[15, "A"]]);
		feed(cc3, [[odd(0x01), odd(0x03)]], text("XX"), control(0x14, 0x60), text("B"));
		expect(lines(cc3.caption())).toEqual([[15, "B"]]);
	});

	it("are named exactly CC1 to CC4", () => {
		for (const name of ["CC1", "CC2", "CC3", "CC4"] as const) expect(channel(name)).toBe(name);
		for (const name of ["", "cc1", "CC5", "CC1 ", "SERVICE1", "eng"]) expect(channel(name)).toBeUndefined();
	});
});
