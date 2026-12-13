/**
 * The `vtt` decoder: one self-contained WebVTT segment into {@link Cue}s.
 *
 * media-captions parses the blocks, cue timings, settings and REGIONs; this maps them into the
 * shared model. Cue text is kept as plain text.
 *
 * @module
 */
import { Duration } from "@moq/clock";
import { type ParseError, parseText, type VTTCue, type VTTRegion } from "media-captions";
import type { Cue, Region, Style } from "./cue.ts";

/** The longest segment decoded, in UTF-16 code units; a longer one is refused before it is parsed. */
export const MAX_LENGTH = 256 * 1024;

/**
 * Decode one WebVTT segment. A missing header is tolerated; a malformed cue is skipped, and the
 * parser's reasons are appended to `errors` when given.
 *
 * @throws when the segment is longer than {@link MAX_LENGTH}.
 */
export async function decode(text: string, errors?: ParseError[]): Promise<Cue[]> {
	if (text.length > MAX_LENGTH) throw new Error(`WebVTT segment exceeds ${MAX_LENGTH} characters`);
	const { text: shifted, base } = rebase(text);
	const parsed = await parseText(shifted, { type: "vtt", errors: errors !== undefined });
	errors?.push(...parsed.errors);
	const regions = new Map<VTTRegion, Region>();
	const decoded: Cue[] = [];
	for (const cue of parsed.cues) {
		// The parser drops unparseable timings; a negative or reversed span still has no clock to sit on.
		if (!(cue.startTime >= 0) || !(cue.endTime >= cue.startTime)) continue;
		const out: Cue = {
			start: Duration.secs(cue.startTime + base),
			end: Duration.secs(cue.endTime + base),
			spans: [{ text: cue.text }],
		};
		if (cue.id) out.id = cue.id;
		const style = toStyle(cue);
		if (style) out.style = style;
		if (cue.region) {
			let region = regions.get(cue.region);
			if (!region) {
				region = toRegion(cue.region);
				regions.set(cue.region, region);
			}
			out.region = region;
		}
		decoded.push(out);
	}
	return decoded;
}

// A cue timing line, capturing each timestamp's hours (absent when the timestamp has none).
const TIMING = /^([ \t]*)(?:(\d{1,10}):)?(\d{2}:\d{2}(?:\.\d+)?[ \t]+-->[ \t]+)(?:(\d{1,10}):)?(?=\d{2}:\d{2})/gm;

// media-captions reads at most two hour digits, so it drops every cue past 99 hours. moq-mux writes
// each cue at its sample's timestamp, so a source timed from the unix epoch gives about 500,000
// hours. Shift the timing lines back by the segment's lowest whole hour, returned in seconds for
// the caller to add back. Inline timestamps in cue text are left alone.
function rebase(text: string): { text: string; base: number } {
	let lowest = Number.POSITIVE_INFINITY;
	let highest = 0;
	for (const [, , start, , end] of text.matchAll(TIMING)) {
		for (const hours of [Number(start ?? 0), Number(end ?? 0)]) {
			lowest = Math.min(lowest, hours);
			highest = Math.max(highest, hours);
		}
	}
	if (highest < 100) return { text, base: 0 };
	const hour = (hours: string | undefined) => `${String(Number(hours ?? 0) - lowest).padStart(2, "0")}:`;
	const shifted = text.replace(TIMING, (_, indent: string, start, middle: string, end) => {
		return indent + hour(start) + middle + hour(end);
	});
	return { text: shifted, base: lowest * 3600 };
}

// The cue's settings, leaving out every one at its WebVTT default.
function toStyle(cue: VTTCue): Style | undefined {
	const style: Style = {};
	if (cue.vertical !== "") style.vertical = cue.vertical;
	if (cue.line !== "auto") style.line = cue.line;
	if (!cue.snapToLines) style.snapToLines = false;
	if (cue.lineAlign !== "start") style.lineAlign = cue.lineAlign;
	if (cue.position !== "auto") style.position = cue.position;
	if (cue.positionAlign !== "auto") style.positionAlign = cue.positionAlign;
	if (cue.size !== 100) style.size = cue.size;
	if (cue.align !== "center") style.align = cue.align;
	return Object.keys(style).length > 0 ? style : undefined;
}

function toRegion(region: VTTRegion): Region {
	const out: Region = {
		id: region.id,
		width: region.width,
		lines: region.lines,
		regionAnchor: [region.regionAnchorX, region.regionAnchorY],
		viewportAnchor: [region.viewportAnchorX, region.viewportAnchorY],
	};
	if (region.scroll === "up") out.scroll = "up";
	return out;
}
