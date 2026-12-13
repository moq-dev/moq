/**
 * The `vtt` decoder: one self-contained WebVTT segment into {@link Cue}s.
 *
 * media-captions parses the blocks, cue timings, settings and REGIONs; this maps them into the
 * shared model and tokenizes cue text into spans itself. Only the WebVTT elements `b`, `i`, `u`, `c`,
 * `v`, `lang`, `ruby` and `rt` style text; any other tag is dropped and its text kept, as WebVTT
 * parsing does, and inline timestamps are dropped. Unlike WebVTT parsing, a `<` with no later `>`
 * shows as text rather than swallowing the rest of the cue. Ruby base text split by markup takes
 * the style of its first run. Tokenizing stops once the cue holds more than `bound` keeps. STYLE
 * blocks are ignored.
 *
 * @module
 */
import { Duration } from "@moq/clock";
import { type ParseError, parseText, type VTTCue, type VTTRegion } from "media-captions";
import { type Cue, MAX_SPANS, MAX_TEXT, type Region, type Span, type Style } from "./cue.ts";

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
			spans: tokenize(cue.text),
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

// The WebVTT default color classes (W3C WebVTT, "Default classes").
const COLORS = new Set(["white", "lime", "cyan", "red", "yellow", "magenta", "blue", "black"]);

// Bounds on what one cue's markup can build, since nesting copies every open tag's classes into each span.
const MAX_DEPTH = 32;
const MAX_CLASSES = 16;

type Tag = { name: "b" | "i" | "u" | "c" | "v" | "lang" | "ruby" | "rt"; classes: string[]; annotation: string };
const TAGS = new Set<string>(["b", "i", "u", "c", "v", "lang", "ruby", "rt"]);

// The named references WebVTT cue text uses in practice; anything else stays as written.
const ENTITIES: Record<string, string> = {
	amp: "&",
	lt: "<",
	gt: ">",
	quot: '"',
	apos: "'",
	nbsp: "\u00a0",
	lrm: "\u200e",
	rlm: "\u200f",
};

function decodeEntities(text: string): string {
	return text.replace(/&(#x[0-9a-f]{1,6}|#[0-9]{1,7}|[a-z]+);/gi, (whole, ref: string) => {
		if (ref[0] !== "#") return Object.hasOwn(ENTITIES, ref) ? ENTITIES[ref] : whole;
		const code =
			ref[1] === "x" || ref[1] === "X" ? Number.parseInt(ref.slice(2), 16) : Number.parseInt(ref.slice(1), 10);
		return code > 0 && code <= 0x10ffff && !(code >= 0xd800 && code <= 0xdfff) ? String.fromCodePoint(code) : whole;
	});
}

// Split cue text into styled spans, following the WebVTT cue text tokenizer for the allowlisted tags.
function tokenize(text: string): Span[] {
	const spans: Span[] = [];
	const open: Tag[] = [];
	// Start tags dropped at the depth cap, by name, so their end tags do not close an ancestor.
	const dropped = new Map<string, number>();
	// The ruby base text waiting for its `rt`, which lands on it as the annotation.
	let base: Span | undefined;
	// The text emitted so far; past MAX_SPANS spans or MAX_TEXT characters, bound drops the rest.
	let length = 0;
	// The open tags' merged styling, rebuilt only when a tag opens or closes.
	let style: Omit<Span, "text"> | undefined;

	const merged = (): Omit<Span, "text"> => {
		if (style) return style;
		const out: Omit<Span, "text"> = {};
		const classes: string[] = [];
		for (const tag of open) {
			if (tag.name === "b") out.bold = true;
			else if (tag.name === "i") out.italic = true;
			else if (tag.name === "u") out.underline = true;
			else if (tag.name === "v" && tag.annotation) out.voice = tag.annotation;
			else if (tag.name === "lang" && tag.annotation) out.lang = tag.annotation;
			for (const name of tag.classes) {
				if (classes.length < MAX_CLASSES) classes.push(name);
				if (COLORS.has(name)) out.color = name;
				else if (name.startsWith("bg_") && COLORS.has(name.slice(3))) out.backgroundColor = name.slice(3);
			}
		}
		if (classes.length > 0) out.classes = classes;
		style = out;
		return out;
	};

	const emit = (raw: string) => {
		if (raw.length === 0) return;
		const value = decodeEntities(raw);
		length += value.length;
		if (open.some((tag) => tag.name === "rt")) {
			if (base) base.ruby = (base.ruby ?? "") + value;
			return;
		}
		const { classes, ...rest } = merged();
		const span: Span = { text: value, ...rest };
		if (classes) span.classes = [...classes];
		if (!open.some((tag) => tag.name === "ruby")) {
			spans.push(span);
		} else if (base) {
			// Base text before its `rt` is one run, whatever markup splits it.
			base.text += value;
		} else {
			base = span;
			spans.push(span);
		}
	};

	let at = 0;
	while (at < text.length && spans.length <= MAX_SPANS && length <= MAX_TEXT) {
		const lt = text.indexOf("<", at);
		const gt = lt < 0 ? -1 : text.indexOf(">", lt);
		if (lt < 0 || gt < 0) {
			emit(text.slice(at));
			break;
		}
		emit(text.slice(at, lt));
		at = gt + 1;
		const inner = text.slice(lt + 1, gt);

		if (inner.startsWith("/")) {
			const name = inner.slice(1).trim();
			const top = open.at(-1);
			const skipped = dropped.get(name) ?? 0;
			if (skipped > 0) {
				dropped.set(name, skipped - 1);
			} else if (top?.name === name) {
				open.pop();
				style = undefined;
				// The annotation ends its base; the next base text starts a new run.
				if (name === "rt" || name === "ruby") base = undefined;
			} else if (name === "ruby" && top?.name === "rt" && open.at(-2)?.name === "ruby") {
				open.length -= 2;
				style = undefined;
				base = undefined;
			}
			continue;
		}
		// An inline timestamp: karaoke timing is not drawn, so the tag goes and its text stays.
		if (/^[0-9]/.test(inner)) continue;

		const space = inner.search(/[ \t\n\f\r]/);
		const head = space < 0 ? inner : inner.slice(0, space);
		const [name, ...classes] = head.split(".");
		if (!TAGS.has(name)) continue;
		if (open.length === MAX_DEPTH) {
			dropped.set(name, (dropped.get(name) ?? 0) + 1);
			continue;
		}
		// An `rt` annotates only inside a `ruby`.
		if (name === "rt" && open.at(-1)?.name !== "ruby") continue;
		const annotation = space < 0 ? "" : inner.slice(space + 1).trim();
		open.push({
			name: name as Tag["name"],
			classes: classes.filter(Boolean).slice(0, MAX_CLASSES),
			annotation: decodeEntities(annotation),
		});
		style = undefined;
	}
	return spans;
}
