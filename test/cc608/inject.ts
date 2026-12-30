/**
 * One-shot CEA-608 fixture generator: insert CC1 pop-on captions into an H.264 stream.
 *
 * Reads an H.264 Annex B elementary stream and writes it back with one ATSC A/53 caption SEI per
 * access unit: `user_data_registered_itu_t_t35` (payloadType 4), country 0xB5, provider 0x0031,
 * `GA94`, user_data_type_code 0x03, then `cc_data()`. Mux the output with codec copy, so the muxer
 * computes every NAL length and sample size; this tool never edits length-prefixed samples.
 *
 *   bun test/cc608/inject.ts input.h264 output.h264 [--script captions.txt] [--srt expected.srt]
 *
 * The input must have no B-frames (`-bf 0`, checked per slice): decode order then equals display
 * order, so access unit N is the picture at N frame durations, and each caption maps to access
 * units by that time. The frame rate comes from the SPS VUI timing info.
 *
 * Each SEI goes after any parameter sets and SEI already in its access unit, immediately before the
 * first slice, so a buffering-period SEI stays first and a picture's slices stay together. Every
 * NAL is written with a 4-byte start code.
 *
 * `cc_count` holds `cc_data` at 9600 bit/s (600 / fps pairs). The first pair is CC1 data or a null;
 * the rest are valid null pairs (0x80 0x80) on field 1.
 *
 * The script has one caption per line, `<start> <end> <text>`, with times in seconds (`12` or
 * `12.5`) and `|` starting a new row; `#` starts a comment. Without `--script` the built-in
 * {@link SCRIPT} is used. A caption is pop-on: RCL, a PAC per row and the text are loaded into
 * non-displayed memory in the frames before `<start>`, EOC shows it at `<start>`, and EDM erases it
 * at `<end>`, or nothing does when `<end>` is `-`, which only the last caption takes. A caption whose text starts with `>` is one roll-up row instead: RU2, CR and a PAC
 * for row 15 then its text, written straight to the screen and finishing at `<start>`, so the CR
 * scrolls the row above it up. A roll-up row whose `<end>` is the next roll-up row's `<start>`
 * stays on screen as that one rolls up beneath it; otherwise EDM erases the screen at `<end>`.
 * Control codes are sent twice in successive frames, and every byte has odd parity. `--srt` writes
 * the cues at the frame times a 608 decoder should report, for an oracle to compare against.
 *
 * @module
 */

import { readFileSync, writeFileSync } from "node:fs";

/** The default captions: the opening of the Gettysburg Address (1863, public domain). */
const SCRIPT = `2 5 Four score and seven years ago|our fathers brought forth
7 10 on this continent, a new nation,|conceived in Liberty,
12 15 and dedicated to the proposition|that all men are created equal.
17 19.5 Abraham Lincoln, 1863
22 25 >Now we are engaged
25 28 >in a great civil war,
`;

type Pair = [number, number];

// CEA-608 Table 52 commands on data channel 1, before parity.
const RCL: Pair = [0x14, 0x20];
const RU2: Pair = [0x14, 0x25];
const CR: Pair = [0x14, 0x2d];
const EDM: Pair = [0x14, 0x2c];
const EOC: Pair = [0x14, 0x2f];
const NULL: Pair = [0x00, 0x00];

// CEA-608 Table 53 preamble address code first bytes for rows 1 to 15, data channel 1.
const PAC_ROW = [0x11, 0x11, 0x12, 0x12, 0x15, 0x15, 0x16, 0x16, 0x17, 0x17, 0x10, 0x13, 0x13, 0x14, 0x14];

const ROWS = 15;
const COLUMNS = 32;

// The rest of printable ASCII is redefined by the 608 basic character set (0x27 is a right single
// quote, 0x2A is a-acute, and so on), so it would not round-trip.
const REDEFINED = "'*\\^_`{}~";

interface Caption {
	/** Display start, in milliseconds. */
	startMs: bigint;
	/** Display end, in milliseconds, or undefined when nothing erases it. */
	endMs: bigint | undefined;
	rows: string[];
	/** Whether this is a roll-up row rather than a pop-on caption. */
	rollUp: boolean;
	/** Whether the next caption rolls up beneath this one at its end, so no EDM is sent. */
	rolledOn: boolean;
}

function main(argv: string[]): void {
	const usage = "usage: inject.ts input.h264 output.h264 [--script captions.txt] [--srt expected.srt]";
	const positional: string[] = [];
	let scriptPath: string | undefined;
	let srtPath: string | undefined;
	for (let i = 0; i < argv.length; i++) {
		const arg = argv[i];
		if (arg === "--script" || arg === "--srt") {
			const value = argv[++i];
			if (value === undefined) throw new Error(usage);
			if (arg === "--script") scriptPath = value;
			else srtPath = value;
		} else {
			positional.push(arg);
		}
	}
	const [inputPath, outPath] = positional;
	if (positional.length !== 2 || inputPath === undefined || outPath === undefined) throw new Error(usage);

	const captions = parseScript(scriptPath === undefined ? SCRIPT : readFileSync(scriptPath, "utf8"));
	const input = new Uint8Array(readFileSync(inputPath));
	const units = accessUnits(nalUnits(input));
	const sps = units.flat().find((nal) => (nal[0] & 0x1f) === 7);
	if (sps === undefined) throw new Error("input has no SPS");
	const rate = FrameRate.fromSps(sps);

	const pairs = schedule(captions, rate, units.length);
	const ccCount = rate.ccCount();

	const out: Uint8Array[] = [];
	let seiBytes = 0;
	units.forEach((unit, frame) => {
		const sei = captionSei(pairs[frame], ccCount);
		const firstSlice = unit.findIndex(isVcl);
		if (firstSlice < 0) throw new Error("access unit has no slice");
		unit.forEach((nal, i) => {
			if (i === firstSlice) {
				writeNal(out, sei);
				seiBytes += 4 + sei.length;
			}
			writeNal(out, nal);
		});
	});
	writeFileSync(outPath, Buffer.concat(out));

	if (srtPath !== undefined) writeFileSync(srtPath, srt(captions, rate));

	const seconds = Number(rate.timeNs(BigInt(units.length))) / 1e9;
	const perSecond = seiBytes / seconds;
	console.error(
		`wrote ${outPath}: ${units.length} access units at ${(Number(rate.scale) / Number(rate.units)).toFixed(3)} fps, ` +
			`${captions.length} captions, cc_count ${ccCount}, ${seiBytes} SEI bytes with start codes ` +
			`(${perSecond.toFixed(0)} B/s, ${((perSecond * 8) / 1000).toFixed(2)} kbit/s)`,
	);
}

function parseScript(script: string): Caption[] {
	const captions: Caption[] = [];
	script.split("\n").forEach((raw, i) => {
		const line = (raw.split("#")[0] ?? "").trim();
		if (line === "") return;
		const where = `script line ${i + 1}`;
		const [startText, endText, text] = splitFields(line);
		const startMs = parseTime(startText, where);
		if (endText === undefined) throw new Error(`${where}: missing end time`);
		const endMs = endText === "-" ? undefined : parseTime(endText, where);
		if (text === undefined) throw new Error(`${where}: missing text`);
		const rollUp = text.startsWith(">");
		const rows = (rollUp ? text.slice(1) : text).split("|").map((row) => row.trim());
		if (rollUp && rows.length !== 1) throw new Error(`${where}: a roll-up caption is one row`);

		if (endMs !== undefined && startMs >= endMs) throw new Error(`${where}: start must be before end`);
		const prev = captions.at(-1);
		const rolledOn = prev?.rollUp === true && rollUp && prev.endMs === startMs;
		if (prev !== undefined && prev.endMs === undefined) {
			throw new Error(`${where}: only the last caption goes without an end`);
		}
		if (prev?.endMs !== undefined && prev.endMs >= startMs && !rolledOn) {
			throw new Error(`${where}: captions must be in order and not overlap`);
		}
		if (prev !== undefined) prev.rolledOn = rolledOn;
		if (rows.length > ROWS) throw new Error(`${where}: at most ${ROWS} rows`);
		for (const row of rows) {
			if (Buffer.byteLength(row) > COLUMNS)
				throw new Error(`${where}: a row holds at most ${COLUMNS} characters`);
			for (const c of row) {
				const code = c.codePointAt(0) ?? 0;
				const graphic = code >= 0x21 && code <= 0x7e;
				if ((!graphic && c !== " ") || REDEFINED.includes(c)) {
					throw new Error(
						`${where}: ${JSON.stringify(c)} is not in the round-trip subset of the 608 basic characters`,
					);
				}
			}
		}
		captions.push({ startMs, endMs, rows, rollUp, rolledOn: false });
	});
	if (captions.length === 0) throw new Error("script has no captions");
	return captions;
}

/** Splits `line` at its first two spaces, keeping the rest of the line as the third field. */
function splitFields(line: string): [string, string | undefined, string | undefined] {
	const first = line.indexOf(" ");
	if (first < 0) return [line, undefined, undefined];
	const second = line.indexOf(" ", first + 1);
	if (second < 0) return [line.slice(0, first), line.slice(first + 1), undefined];
	return [line.slice(0, first), line.slice(first + 1, second), line.slice(second + 1)];
}

/** Parses `12` or `12.5` seconds, to the millisecond. */
function parseTime(text: string, where: string): bigint {
	const match = /^(\d+)(?:\.(\d*))?$/.exec(text);
	if (match === null) throw new Error(`${where}: time ${JSON.stringify(text)}`);
	const frac = match[2] ?? "";
	if (frac.length > 3) throw new Error(`${where}: time ${JSON.stringify(text)} is finer than a millisecond`);
	return BigInt(match[1]) * 1000n + BigInt(frac.padEnd(3, "0"));
}

/** The frame duration, `units / scale` seconds. */
class FrameRate {
	readonly units: bigint;
	readonly scale: bigint;

	constructor(units: bigint, scale: bigint) {
		this.units = units;
		this.scale = scale;
	}

	static fromSps(nal: Uint8Array): FrameRate {
		const timing = spsTiming(nal);
		if (timing === undefined) throw new Error("SPS has no VUI timing info, so the frame rate is unknown");
		if (timing.numUnitsInTick === 0 || timing.timeScale === 0) throw new Error("SPS timing info is zero");
		// A frame is two field ticks (H.264 E.2.1).
		return new FrameRate(2n * BigInt(timing.numUnitsInTick), BigInt(timing.timeScale));
	}

	/** The frame shown at `ms`, to the nearest frame. */
	frame(ms: bigint): number {
		const nanos = ms * 1_000_000n * this.scale;
		const unit = this.units * 1_000_000_000n;
		return Number((nanos + unit / 2n) / unit);
	}

	timeNs(frame: bigint): bigint {
		return (frame * this.units * 1_000_000_000n) / this.scale;
	}

	/** The pairs per frame that carry 9600 bit/s, the fixed `cc_data` rate. */
	ccCount(): number {
		const count = Number((600n * this.units) / this.scale);
		return Math.min(Math.max(count, 1), 31);
	}
}

/** Assigns each frame its CC1 byte pair, null where nothing is sent. */
function schedule(captions: Caption[], rate: FrameRate, frames: number): Pair[] {
	const slots: (Pair | undefined)[] = new Array(frames).fill(undefined);
	const place = (frame: number, pair: Pair, what: string) => {
		if (frame >= frames) throw new Error(`${what} lands on frame ${frame}, past the last frame ${frames - 1}`);
		if (slots[frame] !== undefined) {
			throw new Error(
				`${what} lands on frame ${frame}, which another caption already uses; space the captions further apart`,
			);
		}
		slots[frame] = pair;
	};

	captions.forEach((caption, i) => {
		const what = `caption ${i + 1}`;
		const start = rate.frame(caption.startMs);
		const end = caption.endMs === undefined ? undefined : rate.frame(caption.endMs);
		if (caption.rollUp) {
			const write = rollUp(caption);
			const begin = start - write.length + 1;
			if (begin < 0)
				throw new Error(`${what} needs ${write.length} frames before frame ${start}; start it later`);
			for (const [offset, pair] of write.entries()) place(begin + offset, pair, what);
			if (!caption.rolledOn && end !== undefined) {
				place(end, EDM, what);
				place(end + 1, EDM, what);
			}
			return;
		}
		const load: Pair[] = [RCL, RCL];
		const firstRow = ROWS - caption.rows.length + 1;
		caption.rows.forEach((text, r) => {
			const code = pac(firstRow + r);
			load.push(code, code, ...characters(text));
		});

		if (end !== undefined && end < start + 2)
			throw new Error(`${what} is shorter than the two frames its EOC takes`);
		const begin = start - load.length;
		if (begin < 0) {
			throw new Error(`${what} needs ${load.length} frames to load before frame ${start}; start it later`);
		}
		for (const [offset, pair] of load.entries()) place(begin + offset, pair, what);
		place(start, EOC, what);
		place(start + 1, EOC, what);
		if (end === undefined) return;
		place(end, EDM, what);
		place(end + 1, EDM, what);
	});
	return slots.map((slot) => slot ?? NULL);
}

/** A roll-up row's pairs: RU2, CR, a PAC for row 15, then its text, the commands each sent twice. */
function rollUp(caption: Caption): Pair[] {
	const row = pac(ROWS);
	return [RU2, RU2, CR, CR, row, row, ...characters(caption.rows[0])];
}

/** The frame a roll-up row's CR scrolls the screen at, which a 608 decoder reports it from. */
function scrolled(caption: Caption, rate: FrameRate): number {
	return rate.frame(caption.startMs) - rollUp(caption).length + 1 + 2;
}

/** `text` as basic character pairs, the last padded with a null. */
function characters(text: string): Pair[] {
	const pairs: Pair[] = [];
	for (let c = 0; c < text.length; c += 2) {
		pairs.push([text.charCodeAt(c), c + 1 < text.length ? text.charCodeAt(c + 1) : 0]);
	}
	return pairs;
}

/** The preamble address code for column 0 of `row` (1 to 15), white, no underline. */
function pac(row: number): Pair {
	// Table 53: odd rows and rows 11, 12 and 14 take 0x40 to 0x5F, the others 0x60 to 0x7F.
	const second = [1, 3, 5, 7, 9, 11, 12, 14].includes(row) ? 0x40 : 0x60;
	return [PAC_ROW[row - 1], second];
}

/** Sets bit 7 so the byte has odd parity (CEA-608 §8.3). */
function oddParity(byte: number): number {
	let value = byte & 0x7f;
	let ones = 0;
	for (let bits = value; bits !== 0; bits >>= 1) ones += bits & 1;
	if (ones % 2 === 0) value |= 0x80;
	return value;
}

/** A complete SEI NAL unit (header included, escaped) carrying one frame of `cc_data`. */
function captionSei(pair: Pair, ccCount: number): Uint8Array {
	const nul = oddParity(0);
	const payload = [0xb5, 0x00, 0x31, 0x47, 0x41, 0x39, 0x34, 0x03];
	// reserved 1, process_cc_data_flag 1, zero_bit 0, cc_count; then reserved 0xFF.
	payload.push(0xc0 | ccCount, 0xff);
	// one_bit 1, reserved 1111, cc_valid 1, cc_type 00 (field 1).
	payload.push(0xfc, oddParity(pair[0]), oddParity(pair[1]));
	for (let i = 1; i < ccCount; i++) payload.push(0xfc, nul, nul);
	payload.push(0xff); // marker_bits

	const rbsp: number[] = [];
	writeFfCoded(rbsp, 4); // payloadType: user_data_registered_itu_t_t35
	writeFfCoded(rbsp, payload.length);
	rbsp.push(...payload, 0x80); // rbsp_trailing_bits

	const nal = [0x06]; // nal_ref_idc 0, nal_unit_type 6 (SEI)
	escapeRbsp(nal, rbsp);
	return Uint8Array.from(nal);
}

/** Writes an SEI payloadType or payloadSize: a 0xFF per 255, then the remainder. */
function writeFfCoded(out: number[], value: number): void {
	let rest = value;
	while (rest >= 0xff) {
		out.push(0xff);
		rest -= 0xff;
	}
	out.push(rest);
}

/** Appends `rbsp` with emulation prevention: a 0x03 after any two zero bytes that precede a byte of 3 or less. */
function escapeRbsp(out: number[], rbsp: number[]): void {
	let zeros = 0;
	for (const byte of rbsp) {
		if (zeros >= 2 && byte <= 3) {
			out.push(0x03);
			zeros = 0;
		}
		out.push(byte);
		zeros = byte === 0 ? zeros + 1 : 0;
	}
}

const START_CODE = Uint8Array.of(0, 0, 0, 1);

function writeNal(out: Uint8Array[], nal: Uint8Array): void {
	out.push(START_CODE, nal);
}

/** Splits Annex B into NAL units, dropping start codes and trailing zero bytes. */
function nalUnits(stream: Uint8Array): Uint8Array[] {
	const starts: number[] = [];
	for (let i = 0; i + 3 <= stream.length; ) {
		if (stream[i] === 0 && stream[i + 1] === 0 && stream[i + 2] === 1) {
			starts.push(i + 3);
			i += 3;
		} else {
			i += 1;
		}
	}
	const nals: Uint8Array[] = [];
	starts.forEach((start, i) => {
		let end = i + 1 < starts.length ? starts[i + 1] - 3 : stream.length;
		while (end > start && stream[end - 1] === 0) end--;
		if (end > start) nals.push(stream.subarray(start, end));
	});
	return nals;
}

function isVcl(nal: Uint8Array): boolean {
	const type = nal[0] & 0x1f;
	return type >= 1 && type <= 5;
}

/**
 * Groups NAL units into access units (H.264 §7.4.1.2.3). A unit ends before an AUD, SPS, PPS, SEI
 * or types 14 to 18 that follow its slices, or before the next picture's first slice.
 */
function accessUnits(nals: Uint8Array[]): Uint8Array[][] {
	const units: Uint8Array[][] = [];
	let current: Uint8Array[] = [];
	let hasSlice = false;
	for (const nal of nals) {
		let startsPicture: boolean;
		if (isVcl(nal)) {
			const bits = new Bits(nal);
			const firstMb = bits.ue();
			const sliceType = bits.ue();
			// slice_type 1 and 6 are B slices; with them, decode order is not display order.
			if (sliceType % 5 === 1) throw new Error("input has B slices; encode it with -bf 0");
			startsPicture = firstMb === 0;
		} else {
			const type = nal[0] & 0x1f;
			startsPicture = (type >= 6 && type <= 9) || (type >= 14 && type <= 18);
		}
		if (hasSlice && startsPicture) {
			units.push(current);
			current = [];
			hasSlice = false;
		}
		hasSlice ||= isVcl(nal);
		current.push(nal);
	}
	if (current.length > 0) units.push(current);
	if (units.length === 0) throw new Error("input has no access units");
	return units;
}

/** Reads the SPS (header included) as far as its VUI timing info, if it has any. */
function spsTiming(nal: Uint8Array): { numUnitsInTick: number; timeScale: number } | undefined {
	const r = new Bits(nal);
	const profile = r.u(8);
	r.u(16); // constraint_set flags and level_idc
	r.ue(); // seq_parameter_set_id
	if ([100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].includes(profile)) {
		const chroma = r.ue();
		if (chroma === 3) r.u(1); // separate_colour_plane_flag
		r.ue(); // bit_depth_luma_minus8
		r.ue(); // bit_depth_chroma_minus8
		r.u(1); // qpprime_y_zero_transform_bypass_flag
		if (r.u(1)) {
			for (let i = 0; i < (chroma === 3 ? 12 : 8); i++) {
				if (r.u(1)) skipScalingList(r, i < 6 ? 16 : 64);
			}
		}
	}
	r.ue(); // log2_max_frame_num_minus4
	const pocType = r.ue();
	if (pocType === 0) {
		r.ue(); // log2_max_pic_order_cnt_lsb_minus4
	} else if (pocType === 1) {
		r.u(1); // delta_pic_order_always_zero_flag
		r.se(); // offset_for_non_ref_pic
		r.se(); // offset_for_top_to_bottom_field
		const cycle = r.ue();
		for (let i = 0; i < cycle; i++) r.se();
	}
	r.ue(); // max_num_ref_frames
	r.u(1); // gaps_in_frame_num_value_allowed_flag
	r.ue(); // pic_width_in_mbs_minus1
	r.ue(); // pic_height_in_map_units_minus1
	if (!r.u(1)) r.u(1); // frame_mbs_only_flag, mb_adaptive_frame_field_flag
	r.u(1); // direct_8x8_inference_flag
	if (r.u(1)) for (let i = 0; i < 4; i++) r.ue(); // frame_cropping offsets
	if (!r.u(1)) return undefined; // vui_parameters_present_flag

	if (r.u(1) && r.u(8) === 255) r.u(32); // aspect_ratio_idc, then Extended_SAR's sar_width and sar_height
	if (r.u(1)) r.u(1); // overscan_info_present_flag, overscan_appropriate_flag
	if (r.u(1)) {
		r.u(4); // video_format, video_full_range_flag
		if (r.u(1)) r.u(24); // colour_primaries, transfer_characteristics, matrix_coefficients
	}
	if (r.u(1)) {
		r.ue(); // chroma_sample_loc_type_top_field
		r.ue(); // chroma_sample_loc_type_bottom_field
	}
	if (!r.u(1)) return undefined; // timing_info_present_flag
	return { numUnitsInTick: r.u(32), timeScale: r.u(32) };
}

function skipScalingList(r: Bits, size: number): void {
	let last = 8;
	let next = 8;
	for (let j = 0; j < size; j++) {
		if (next !== 0) next = (last + r.se() + 256) % 256;
		last = next === 0 ? last : next;
	}
}

/** An MSB-first reader over a NAL unit's RBSP: the one-byte header skipped, emulation prevention removed. */
class Bits {
	#rbsp: number[] = [];
	#pos = 0;

	constructor(nal: Uint8Array) {
		let zeros = 0;
		for (const byte of nal.subarray(1)) {
			if (zeros >= 2 && byte === 0x03) {
				zeros = 0;
				continue;
			}
			this.#rbsp.push(byte);
			zeros = byte === 0 ? zeros + 1 : 0;
		}
	}

	/** Reads `n` bits (at most 32) as an unsigned number. */
	u(n: number): number {
		let value = 0;
		for (let i = 0; i < n; i++) {
			const byte = this.#rbsp[this.#pos >> 3];
			if (byte === undefined) throw new Error("NAL unit ends inside a header field");
			value = value * 2 + ((byte >> (7 - (this.#pos & 7))) & 1);
			this.#pos++;
		}
		return value;
	}

	/** Reads an Exp-Golomb `ue(v)`. */
	ue(): number {
		let zeros = 0;
		while (this.u(1) === 0) {
			if (++zeros > 31) throw new Error("Exp-Golomb code longer than 32 bits");
		}
		return 2 ** zeros - 1 + this.u(zeros);
	}

	/** Reads an Exp-Golomb `se(v)`. */
	se(): number {
		const k = this.ue();
		return k % 2 === 1 ? (k + 1) / 2 : -k / 2;
	}
}

/** The expected cues as SubRip, at the frame times of each EOC and EDM. */
function srt(captions: Caption[], rate: FrameRate): string {
	const stamp = (ns: bigint) => {
		const ms = Number(ns / 1_000_000n);
		const pad = (n: number, width = 2) => String(n).padStart(width, "0");
		return `${pad(Math.floor(ms / 3_600_000))}:${pad(Math.floor(ms / 60_000) % 60)}:${pad(Math.floor(ms / 1000) % 60)},${pad(ms % 1000, 3)}`;
	};
	return captions
		.map((caption, i) => {
			// A roll-up row shows from its CR, until the next row's CR scrolls it up.
			const next = captions[i + 1];
			const first = caption.rollUp ? scrolled(caption, rate) : rate.frame(caption.startMs);
			if (caption.endMs === undefined) throw new Error("--srt needs an end for every caption");
			const last = caption.rolledOn && next ? scrolled(next, rate) : rate.frame(caption.endMs);
			const start = rate.timeNs(BigInt(first));
			const end = rate.timeNs(BigInt(last));
			// A roll-up row shows beneath the one it rolled on from.
			const above = captions[i - 1];
			const rows = above?.rolledOn ? [...above.rows, ...caption.rows] : caption.rows;
			return `${i + 1}\n${stamp(start)} --> ${stamp(end)}\n${rows.join("\n")}\n\n`;
		})
		.join("");
}

try {
	main(process.argv.slice(2));
} catch (err) {
	console.error(`error: ${err instanceof Error ? err.message : String(err)}`);
	process.exit(1);
}
