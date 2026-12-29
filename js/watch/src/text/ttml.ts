/**
 * The `ttml` decoder: one TTML document (the IMSC1 Text profile) into media-captions cues.
 *
 * Each frame of a `ttml` track is a complete document in the `media` time base, its times absolute
 * on the media clock and its `body` clipped to the frame. The decoder takes the subset of IMSC1 Text
 * it can draw with public media-captions fields: `p`, `span` and `br` content, `par` timing, regions
 * by `tts:origin`, `tts:extent` and `tts:displayAlign`, writing modes, `tts:display` and
 * `tts:visibility`, bold and italic, and color, background, font size, font family, alignment and
 * direction. A style a whole cue shares draws on the cue box; a color or background that differs
 * within a cue draws only when it is one of the WebVTT color classes. It ignores other styling, and
 * refuses what it cannot time or place: another root, another time base, `seq` timing, a style
 * cycle, a cross-axis `rh` or `rw` without a root `tts:extent`, malformed XML, or a document over its
 * bounds.
 *
 * @module
 */
import { Duration } from "@moq/clock";
import { VTTCue, VTTRegion } from "media-captions";
import * as Xml from "./ttml/xml.ts";
import { colorClass } from "./vtt.ts";

const TTML = "http://www.w3.org/ns/ttml";
const PARAMETER = "http://www.w3.org/ns/ttml#parameter";
const STYLING = "http://www.w3.org/ns/ttml#styling";

// The styling attributes the decoder reads. Resolution keeps only these, so per-element style work
// is bounded by this list, whatever else a document's styles carry.
const READ = new Set(
	[
		"origin",
		"extent",
		"displayAlign",
		"writingMode",
		"display",
		"visibility",
		"fontSize",
		"fontFamily",
		"direction",
		"color",
		"backgroundColor",
		"fontStyle",
		"fontWeight",
		"textAlign",
	].map((name) => `{${STYLING}}${name}`),
);

/** The longest document decoded, in UTF-16 code units; a longer one is refused before it is parsed. */
export const MAX_LENGTH = 256 * 1024;

/** The most cues one document yields; a document asking for more is refused. */
export const MAX_CUES = 256;

/** The most regions presented at one time (IMSC 1.1 §7.12.1.3); a document presenting more is refused. */
export const MAX_REGIONS = 4;

/** The most styled runs one cue keeps; later ones are dropped. */
export const MAX_RUNS = 256;

/** The most characters of text (UTF-16 code units) one cue keeps; the rest is cut. */
export const MAX_TEXT = 4096;

// Total segment inspections allowed across all timed-paragraph intervals in one document, so a
// paragraph with hundreds of timed spans and thousands of segments stays bounded on the main thread.
const MAX_INTERVAL_STEPS = 2 * MAX_CUES * (2 * MAX_CUES);

/**
 * The longest styling or style-reference value read, in characters; a longer one is ignored. An
 * element that sets styling of its own re-parses the values it resolves, so this bounds the total
 * style work by the element limit times the attributes read times this.
 */
export const MAX_STYLE_VALUE = 256;

// The size unsized text draws at, as a percentage of the video height: the renderer's default, not
// IMSC's one cell (6.67% at 15 rows), so a TTML caption sits with WebVTT ones; a percentage size
// scales it, and an explicit cell size keeps its IMSC meaning.
const DEFAULT_SIZE = 5;

// How long a cue with no end anywhere in its document shows; the renderer clamps it further.
const UNBOUNDED = 30;

const LIMITS: Xml.Limits = { elements: 4096, depth: 64, attributes: 64 };

/**
 * One decoded document: the span its `body` covers on the media clock, and the cues it shows. A
 * `ttml` frame's body is clipped to the frame, so `end` is where the next frame takes over; it is
 * absent for a body with no end.
 */
export type Document = {
	/** Where the body begins, or absent when the document has no body that ever shows. */
	start?: Duration;
	end?: Duration;
	cues: VTTCue[];
};

/**
 * Decode one TTML document into its cues and the span it covers.
 *
 * @throws when the document is outside the supported profile or its bounds.
 */
export function document(text: string): Document {
	if (text.length > MAX_LENGTH) throw new Error(`TTML document exceeds ${MAX_LENGTH} characters`);
	const root = Xml.parse(text, LIMITS);
	return decode(root);
}

/**
 * Decode an already parsed `tt` root. Exported for tests, which reach shapes past the parser's caps.
 *
 * @internal
 */
export function decode(root: Xml.Element): Document {
	return new Decoder(root).document();
}

/** The IMSC generic font family names (IMSC 1.1, `tts:fontFamily`), as CSS. */
const FONT_FAMILY = {
	default: undefined,
	monospace: "monospace",
	sansSerif: "sans-serif",
	serif: "serif",
	monospaceSansSerif: "ui-monospace, monospace",
	monospaceSerif: "'Courier New', monospace",
	proportionalSansSerif: "sans-serif",
	proportionalSerif: "serif",
} as const;

type FontFamily = keyof typeof FONT_FAMILY;

// The styling the decoder resolves, before it is drawn as a cue's text, style and alignment.
type Look = {
	color?: string;
	fontSize?: number;
	fontFamily?: FontFamily;
	backgroundColor?: string;
	fontStyle?: "normal" | "italic";
	fontWeight?: "normal" | "bold";
	textAlign?: VTTCue["align"];
	visibility?: "visible" | "hidden";
	direction?: "ltr" | "rtl";
	vertical?: "rl" | "lr";
};

// A style as an element specifies it: the font size stays text until the size it scales is known.
type Specified = Look & { size?: string };

type Inherited = {
	// Scale applied by relative font sizes above a paragraph, before its region is known.
	scale?: number;
	style: Look;
	region: string | undefined;
	begin: number;
	end: number;
	preserve: boolean;
	// The element's own background, which its content paints but does not inherit.
	background?: string;
};

// A run of text with its own interval, before the document's cue boundaries cut it. `preserve` is
// the `xml:space` of the element the text came from.
type Segment = { text: string; style?: Look; begin: number; end: number; preserve: boolean };

// A run of text as one cue draws it.
type Run = {
	text: string;
	bold?: boolean;
	italic?: boolean;
	color?: string;
	backgroundColor?: string;
	fontSize?: number;
	fontFamily?: FontFamily;
	// Its spaces are kept as written (`xml:space="preserve"`).
	preserve?: boolean;
};

// A cue before it becomes a VTTCue, with its times in seconds.
type Box = { x: number; y: number; width: number; height: number };

type Pending = {
	verticalBox?: Box;
	start: number;
	end: number;
	runs: Run[];
	region: VTTRegion | undefined;
	align?: VTTCue["align"];
	direction?: "ltr" | "rtl";
	vertical?: "rl" | "lr";
};

class Decoder {
	#root: Xml.Element;
	#clock: Clock;
	#extent: [number, number] | undefined;
	#styles = new Map<string, Xml.Element>();
	// Each style's styling attributes with its referenced styles applied, resolved once.
	#chains = new Map<string, Map<string, string>>();
	#resolving = new Set<string>();
	// An element's attributes and specified style by its `style` value, when it sets no styling of its
	// own, so the many elements of a document that share a reference list resolve it once.
	#styledBy = new Map<string, { attrs: Map<string, string>; spec: Specified }>();
	#families = new Map<string, FontFamily | undefined>();
	// A region tts:display="none" removes stays here, undisplayed, so its content draws nowhere.
	#regions = new Map<string, { region: VTTRegion; look: Look; displayed: boolean; box: Box }>();
	#cues: Pending[] = [];
	#intervalSteps = 0;
	// Columns and rows of the root grid, for cell-based coordinates and font sizes.
	#cells: [number, number];

	constructor(root: Xml.Element) {
		this.#root = root;
		const base = parameter(root, "timeBase") ?? "media";
		if (base !== "media") throw new Error(`TTML time base ${base} is not supported`);
		this.#clock = new Clock(root);
		const extent = attribute(root, STYLING, "extent");
		this.#extent = extent ? pixels(extent) : undefined;
		const cells = (parameter(root, "cellResolution") ?? "32 15").trim().split(/\s+/).map(Number);
		if (cells.length !== 2 || !cells.every((n) => Number.isInteger(n) && n > 0)) {
			throw new Error("TTML cell resolution is malformed");
		}
		this.#cells = [cells[0], cells[1]];
	}

	document(): Document {
		const at = (seconds: number) => Duration.secs(Math.max(0, seconds));
		const root = this.#root;
		const head = child(root, "head");
		if (head) {
			for (const style of children(child(head, "styling"), "style")) {
				const id = xmlId(style);
				if (id) this.#styles.set(id, style);
			}
			for (const region of children(child(head, "layout"), "region")) this.#region(region);
		}
		const body = child(root, "body");
		const scope =
			body &&
			this.#scope(body, {
				style: {},
				region: undefined,
				begin: 0,
				end: Number.POSITIVE_INFINITY,
				preserve: root.attributes.get(`{${Xml.XML_NAMESPACE}}space`) === "preserve",
			});
		if (!body || !scope) return { cues: [] };
		this.#contents(body, scope);
		this.#mergeVertical();
		this.#presented();
		// media-captions inserts active paragraphs in time order. Within a region, the flex
		// items must keep document order even when a later paragraph starts or ends first.
		const order = new Map<VTTRegion, number>();
		const cues = this.#cues.map((pending) => {
			const end = Number.isFinite(pending.end) ? pending.end : pending.start + UNBOUNDED;
			const cue = toCue({ ...pending, end });
			if (cue.region) {
				const index = order.get(cue.region) ?? 0;
				if (index) cue.style = { ...cue.style, order: String(index) };
				order.set(cue.region, index + 1);
			}
			return cue;
		});
		return { start: at(scope.begin), end: Number.isFinite(scope.end) ? at(scope.end) : undefined, cues };
	}

	// A vertical region advances paragraphs in columns. media-captions positions each vertical cue
	// independently, so simultaneous paragraphs would otherwise receive the same authored region box
	// and cover one another. Split at every paragraph edge, then join the active paragraphs in document
	// order with line breaks, which the vertical cue renderer lays out as separate columns.
	#mergeVertical(): void {
		const groups = new Map<VTTRegion, Pending[]>();
		for (const cue of this.#cues) {
			if (!cue.vertical || !cue.verticalBox || !cue.region) continue;
			const group = groups.get(cue.region);
			if (group) group.push(cue);
			else groups.set(cue.region, [cue]);
		}
		if ([...groups.values()].every((cues) => cues.length < 2)) return;

		const replacements = new Map<Pending, Pending[]>();
		let total = this.#cues.length;
		for (const cues of groups.values()) {
			if (cues.length < 2) continue;
			const edges = [...new Set(cues.flatMap((cue) => [cue.start, cue.end]))].sort((a, b) => a - b);
			const merged: Pending[] = [];
			for (let i = 0; i + 1 < edges.length; i++) {
				const [start, end] = [edges[i], edges[i + 1]];
				const active = cues.filter((cue) => cue.start <= start && end <= cue.end);
				if (active.length === 0) continue;
				const first = active[0];
				const runs = active.flatMap((cue, index) =>
					index === 0 ? cue.runs : [{ text: "\n", preserve: true }, ...cue.runs],
				);
				merged.push({
					...first,
					start,
					end,
					runs: bound(trim(runs)),
				});
			}
			total += merged.length - cues.length;
			if (total > MAX_CUES) throw new Error(`TTML document has more than ${MAX_CUES} cues`);
			for (const cue of cues) replacements.set(cue, merged);
		}

		const emitted = new Set<Pending[]>();
		this.#cues = this.#cues.flatMap((cue) => {
			const replacement = replacements.get(cue);
			if (!replacement) return [cue];
			if (emitted.has(replacement)) return [];
			emitted.add(replacement);
			return replacement;
		});
	}

	// IMSC limits the regions presented at one time, so count them per interval between cue edges.
	#presented(): void {
		const placed = this.#cues.filter((cue) => cue.region);
		const edges = [...new Set(placed.flatMap((cue) => [cue.start, cue.end]))].sort((a, b) => a - b);
		for (let i = 0; i + 1 < edges.length; i++) {
			const at = edges[i];
			const shown = new Set(placed.filter((cue) => cue.start <= at && at < cue.end).map((cue) => cue.region));
			if (shown.size > MAX_REGIONS)
				throw new Error(`TTML document presents more than ${MAX_REGIONS} regions at once`);
		}
	}

	#region(element: Xml.Element): void {
		const id = xmlId(element);
		// A region without an xml:id cannot be referenced, so nothing draws into it; content the
		// document leaves unplaced draws into the default region, a cue with no region.
		if (!id) return;
		const attrs = this.#attributes(element, children(element, "style"));
		const style = this.#resolve(own(attrs, this.#families), DEFAULT_SIZE);
		const origin = this.#point(attrs.get(`{${STYLING}}origin`)) ?? [0, 0];
		const extent = this.#point(attrs.get(`{${STYLING}}extent`)) ?? [100 - origin[0], 100 - origin[1]];
		const align = attrs.get(`{${STYLING}}displayAlign`);
		// media-captions sizes a region to its text, so pin the edge tts:displayAlign grows from: the
		// region anchor is [0, y], where y is 0, 50 or 100 for before, center or after, and the
		// viewport anchor is that point of the extent placed by tts:origin.
		const anchor = align === "after" ? 100 : align === "center" ? 50 : 0;
		const region = new VTTRegion();
		region.width = extent[0];
		// TTML clips a region by its extent, not by paragraph count, and media-captions shows only a
		// region's last `lines` cues, so allow every cue a document can hold.
		region.lines = MAX_CUES;
		region.regionAnchorX = 0;
		region.regionAnchorY = anchor;
		region.viewportAnchorX = origin[0];
		region.viewportAnchorY = origin[1] + (extent[1] * anchor) / 100;
		// TTML region ids are scoped to their document, and media-captions keys region elements by
		// id, so key purely by geometry: documents repeating a layout share one element, a reused id
		// with another layout gets its own, and no untrusted xml:id string reaches VTTRegion.id.
		region.id = `r@${[extent[0], extent[1], origin[0], origin[1], anchor].join(",")}`;
		// The writing mode is a region's, and sets the direction and orientation of the text in it.
		const mode = writing(attrs.get(`{${STYLING}}writingMode`));
		this.#regions.set(id, {
			region,
			box: { x: origin[0], y: origin[1], width: extent[0], height: extent[1] },
			displayed: attrs.get(`{${STYLING}}display`) !== "none",
			look: {
				visibility: style.visibility,
				color: style.color,
				fontSize: style.fontSize,
				fontFamily: style.fontFamily,
				fontStyle: style.fontStyle,
				fontWeight: style.fontWeight,
				textAlign: style.textAlign,
				direction: style.direction ?? mode.direction,
				vertical: mode.vertical,
			},
		});
	}

	// body and div: blocks that time, style, and place the paragraphs they hold.
	#block(element: Xml.Element, parent: Inherited): void {
		const scope = this.#scope(element, parent);
		if (scope) this.#contents(element, scope);
	}

	#contents(element: Xml.Element, scope: Inherited): void {
		for (const node of element.children) {
			if (typeof node === "string" || node.namespace !== TTML) continue;
			if (node.name === "div") this.#block(node, scope);
			else if (node.name === "p") this.#paragraph(node, scope);
		}
	}

	#paragraph(element: Xml.Element, parent: Inherited): void {
		// ffmpeg often names the region on a span. Resolve the paragraph's style under it too.
		const name = element.attributes.get("region") ?? parent.region ?? descendantRegion(element);
		const scope = this.#scope(element, { ...parent, region: name });
		if (!scope) return;
		const region = this.#placed(scope.region);
		if (!region) return;

		const segments: Segment[] = [];
		this.#inline(element, scope, segments);

		// A span with its own timing cuts the paragraph into intervals, each a cue of what shows then.
		const edges = new Set([scope.begin, scope.end]);
		for (const segment of segments) edges.add(segment.begin).add(segment.end);
		const sorted = [...edges].filter((t) => t >= scope.begin && t <= scope.end).sort((a, b) => a - b);
		// Each interval scans every segment, so bound both interval count and total work before cutting.
		const intervals = sorted.length - 1;
		if (intervals > 2 * MAX_CUES) throw new Error(`TTML paragraph has more than ${2 * MAX_CUES} intervals`);
		this.#intervalSteps += intervals * segments.length;
		if (this.#intervalSteps > MAX_INTERVAL_STEPS) {
			throw new Error(`TTML document exceeds ${MAX_INTERVAL_STEPS} interval segment steps`);
		}
		const { textAlign, direction, vertical } = scope.style;
		// A paragraph's background paints behind its text, under any span's own.
		const background = scope.background;
		for (let i = 0; i + 1 < sorted.length; i++) {
			const [start, end] = [sorted[i], sorted[i + 1]];
			const runs = merge(segments, start, end, background);
			if (!runs.some((run) => run.text.trim())) continue;
			if (this.#cues.length >= MAX_CUES) throw new Error(`TTML document has more than ${MAX_CUES} cues`);
			this.#cues.push({
				start,
				end,
				runs: bound(trim(runs)),
				region: region === "default" ? undefined : region,
				align: textAlign,
				direction,
				vertical,
				verticalBox: vertical && name ? this.#regions.get(name)?.box : undefined,
			});
		}
	}

	// The text runs of a p or span, in order.
	#inline(element: Xml.Element, scope: Inherited, out: Segment[]): void {
		for (const node of element.children) {
			if (typeof node === "string") {
				// tts:visibility inherits: hidden text keeps its timing but draws nothing.
				if (scope.style.visibility === "hidden") continue;
				const text = scope.preserve ? node : node.replace(/[ \t\r\n]+/g, " ");
				const style = defined(span(scope.style));
				if (text) out.push({ text, style, begin: scope.begin, end: scope.end, preserve: scope.preserve });
				continue;
			}
			if (node.namespace !== TTML) continue;
			if (node.name === "br") {
				// A break carries its paragraph's styling, so it joins the text around it. Hidden content
				// keeps its breaks: tts:visibility hides glyphs, not their layout.
				const style = defined(span(scope.style));
				out.push({ text: "\n", style, begin: scope.begin, end: scope.end, preserve: scope.preserve });
			} else if (node.name === "span") {
				const inner = this.#scope(node, scope);
				if (!inner) continue;
				const background = inner.background;
				const start = out.length;
				this.#inline(node, inner, out);
				if (background)
					// Background is not inherited, so a nested span's own value wins.
					for (const segment of out.slice(start))
						segment.style = { backgroundColor: background, ...segment.style };
			}
		}
	}

	// The interval, style, and region an element passes to its content, or nothing when it never shows.
	#scope(element: Xml.Element, parent: Inherited): Inherited | undefined {
		if (element.attributes.get("timeContainer") === "seq") {
			throw new Error("TTML seq timing is not supported");
		}
		const beginAttr = element.attributes.get("begin");
		const begin = parent.begin + (beginAttr === undefined ? 0 : this.#clock.parse(beginAttr));
		const endAttr = element.attributes.get("end");
		const durAttr = element.attributes.get("dur");
		let end = parent.end;
		if (endAttr !== undefined) end = Math.min(end, parent.begin + this.#clock.parse(endAttr));
		if (durAttr !== undefined) end = Math.min(end, begin + this.#clock.parse(durAttr));
		if (!(begin < end)) return undefined;

		const { attrs, spec } = this.#styled(element);
		// tts:display is not inherited: display="none" removes the element and its content.
		if (attrs.get(`{${STYLING}}display`) === "none") return undefined;
		const region = element.attributes.get("region") ?? parent.region;
		const regionStyle = this.#regions.get(region ?? "")?.look;
		const inherited = { ...regionStyle, ...defined(parent.style) };
		// A relative ancestor size scales the paragraph's region, even if the ancestor did not
		// name it. Absolute sizes break the chain, and inner spans scale the resolved size.
		if (parent.scale !== undefined) inherited.fontSize = (regionStyle?.fontSize ?? DEFAULT_SIZE) * parent.scale;
		const specified = this.#resolve(spec, inherited.fontSize ?? DEFAULT_SIZE);
		let scale = parent.scale;
		if (specified.fontSize !== undefined) {
			const relative = /(?:%|em)$/.test(spec.size?.trim() ?? "");
			scale =
				relative && (parent.scale !== undefined || parent.style.fontSize === undefined)
					? (parent.scale ?? 1) * (this.#resolve(spec, 1).fontSize ?? 1)
					: undefined;
		}
		const space = element.attributes.get(`{${Xml.XML_NAMESPACE}}space`);
		return {
			begin,
			end,
			region,
			scale,
			// Content inherits from its region below what it or its ancestors specify.
			style: { ...inherited, ...defined(inheritable(specified)) },
			background: specified.backgroundColor,
			preserve: space === undefined ? parent.preserve : space === "preserve",
		};
	}

	// The region a paragraph draws into, or nothing when a document with regions leaves it unplaced.
	#placed(id: string | undefined): VTTRegion | "default" | undefined {
		// A document with no regions draws into the default one, which a cue leaves to the renderer.
		if (this.#regions.size === 0) return id === undefined ? "default" : undefined;
		const entry = id === undefined ? undefined : this.#regions.get(id);
		return entry?.displayed ? entry.region : undefined;
	}

	#styled(element: Xml.Element): { attrs: Map<string, string>; spec: Specified } {
		const key = element.attributes.get("style");
		const plain = key !== undefined && ![...element.attributes.keys()].some((k) => READ.has(k));
		const memo = plain ? this.#styledBy.get(key) : undefined;
		if (memo) return memo;
		const attrs = this.#attributes(element);
		const styled = { attrs, spec: own(attrs, this.#families) };
		if (plain) this.#styledBy.set(key, styled);
		return styled;
	}

	// The styling attributes an element specifies: its referenced styles in order, then its own.
	#attributes(element: Xml.Element, nested: Xml.Element[] = []): Map<string, string> {
		const out = new Map<string, string>();
		for (const ref of refs(element)) for (const [k, v] of this.#chain(ref)) out.set(k, v);
		// A region's nested style children sit between its referenced styles and its own attributes.
		for (const style of nested) for (const [k, v] of this.#attributes(style)) out.set(k, v);
		for (const [k, v] of element.attributes) if (READ.has(k) && v.length <= MAX_STYLE_VALUE) out.set(k, v);
		return out;
	}

	// One style's attributes with its chain applied, memoized so each style is resolved once per
	// document whatever references it; a document with a cycle is refused. An explicit stack, not
	// recursion, so a long chain fits any engine's call stack.
	#chain(id: string): Map<string, string> {
		if (!this.#styles.has(id)) return new Map();
		const unresolved = (ref: string) => (this.#chains.has(ref) ? undefined : this.#styles.get(ref));
		const stack = [id];
		while (stack.length > 0) {
			const top = stack[stack.length - 1];
			const style = unresolved(top);
			if (!style) {
				stack.pop();
				continue;
			}
			const pending = refs(style).filter((ref) => unresolved(ref) !== undefined);
			if (pending.length === 0) {
				// Every referenced style is memoized, so this reads them without recursing.
				this.#chains.set(top, this.#attributes(style));
				stack.pop();
				continue;
			}
			// A cycle makes the result depend on which style is read first, so it is refused.
			if (this.#resolving.has(top)) throw new Error(`TTML style ${top} is part of a cycle`);
			this.#resolving.add(top);
			stack.push(...pending);
		}
		return this.#chains.get(id) ?? new Map();
	}

	// A specified style with its font size as a percentage of the video height. `parent` is the font
	// size a percentage or `em` size scales. Unsupported font-size styling is ignored rather than
	// refusing the whole document.
	#resolve(spec: Specified, parent: number): Look {
		const { size, ...look } = spec;
		if (size !== undefined) {
			// A second value is the height; IMSC sizes glyphs by it.
			const parts = size.trim().split(/\s+/);
			if (parts.length <= 2) {
				const resolved = this.#length(parts[parts.length - 1], parent);
				if (resolved !== undefined) look.fontSize = resolved;
			}
		}
		return look;
	}

	// A TTML font-size length as a percentage of the video height, or `undefined` when unsupported;
	// `%` and `em` scale `relative`.
	#length(value: string, relative: number): number | undefined {
		const match = /^(\d+(?:\.\d+)?)(px|c|rh|%|em)$/.exec(value);
		if (!match) return undefined;
		const n = Number(match[1]);
		switch (match[2]) {
			case "c":
				return (n * 100) / this.#cells[1];
			case "rh":
				return n;
			case "%":
				return (n * relative) / 100;
			case "em":
				return n * relative;
			default:
				return this.#extent ? (100 * n) / this.#extent[1] : undefined;
		}
	}

	// A `tts:origin` or `tts:extent` value as percentages, or nothing for `auto`.
	#point(value: string | undefined): [number, number] | undefined {
		if (value === undefined || value.trim() === "auto") return undefined;
		const parts = value.trim().split(/\s+/);
		if (parts.length !== 2) throw new Error(`TTML length pair ${value} is malformed`);
		const out = parts.map((part, axis) => {
			// IMSC 1.1's rw and rh are percentages of the root container's width and height, whichever
			// coordinate they give; crossing axes needs the root extent's aspect ratio.
			const relative = /^(\d+(?:\.\d+)?)(%|rw|rh|c)$/.exec(part);
			if (relative) {
				const [n, unit] = [Number(relative[1]), relative[2]];
				if (unit === "c") return (100 * n) / this.#cells[axis];
				if (unit === "%" || unit === (axis === 0 ? "rw" : "rh")) return n;
				if (!this.#extent) throw new Error(`TTML length ${part} needs a root tts:extent`);
				const [width, height] = this.#extent;
				return axis === 0 ? (n * height) / width : (n * width) / height;
			}
			const px = /^(\d+(?:\.\d+)?)px$/.exec(part);
			if (px && this.#extent) return (100 * Number(px[1])) / this.#extent[axis];
			throw new Error(`TTML length ${part} is not supported`);
		});
		return [out[0], out[1]];
	}
}

// Time expressions, in seconds, under the document's frame and tick rates.
class Clock {
	#frameRate: number;
	#tickRate: number;

	constructor(root: Xml.Element) {
		const rate = Number(parameter(root, "frameRate") ?? "30");
		const [num, den] = (parameter(root, "frameRateMultiplier") ?? "1 1").trim().split(/\s+/).map(Number);
		if (!(rate > 0) || !(num > 0) || !(den > 0)) throw new Error("TTML frame rate is malformed");
		this.#frameRate = (rate * num) / den;
		const ticks = parameter(root, "tickRate");
		// Without ttp:tickRate, ticks count effective frames when a frame rate is given.
		this.#tickRate =
			ticks !== undefined ? Number(ticks) : parameter(root, "frameRate") !== undefined ? this.#frameRate : 1;
		if (!(this.#tickRate > 0)) throw new Error("TTML tick rate is malformed");
	}

	parse(value: string): number {
		const text = value.trim();
		const clock = /^(\d{2,}):(\d{2}):(\d{2})(?:\.(\d+)|:(\d{2,}))?$/.exec(text);
		if (clock) {
			const [, h, m, s, fraction, frames] = clock;
			let seconds = Number(h) * 3600 + Number(m) * 60 + Number(s);
			if (fraction) seconds += Number(`0.${fraction}`);
			if (frames) seconds += Number(frames) / this.#frameRate;
			return seconds;
		}
		const offset = /^(\d+(?:\.\d+)?)(h|ms|m|s|f|t)$/.exec(text);
		if (offset) {
			const count = Number(offset[1]);
			switch (offset[2]) {
				case "h":
					return count * 3600;
				case "m":
					return count * 60;
				case "s":
					return count;
				case "ms":
					return count / 1000;
				case "f":
					return count / this.#frameRate;
				default:
					return count / this.#tickRate;
			}
		}
		throw new Error(`TTML time expression ${value} is not supported`);
	}
}

const NAMED: Record<string, string> = {
	transparent: "transparent",
	black: "#000000",
	silver: "#c0c0c0",
	gray: "#808080",
	white: "#ffffff",
	maroon: "#800000",
	red: "#ff0000",
	purple: "#800080",
	fuchsia: "#ff00ff",
	magenta: "#ff00ff",
	green: "#008000",
	lime: "#00ff00",
	olive: "#808000",
	yellow: "#ffff00",
	navy: "#000080",
	blue: "#0000ff",
	teal: "#008080",
	aqua: "#00ffff",
	cyan: "#00ffff",
};

// The WebVTT default color classes by the TTML color each one draws, for a color that differs
// within a cue, which only cue text can carry.
const CLASSES: Record<string, string> = {
	"#ffffff": "white",
	"#00ff00": "lime",
	"#00ffff": "cyan",
	"#ff0000": "red",
	"#ffff00": "yellow",
	"#ff00ff": "magenta",
	"#0000ff": "blue",
	"#000000": "black",
};

// A color `color()` returned, as `#rrggbb` when it is fully opaque, so the WebVTT class lookup
// matches every way TTML can write one color. A color with any transparency is returned as it is,
// and so matches no class.
function opaque(css: string): string {
	if (/^#[0-9a-f]{8}$/.test(css)) return css.endsWith("ff") ? css.slice(0, 7) : css;
	const rgb = /^rgba?\((\d+), (\d+), (\d+)(?:, ([\d.]+))?\)$/.exec(css);
	if (!rgb || (rgb[4] !== undefined && Number(rgb[4]) !== 1)) return css;
	return `#${rgb
		.slice(1, 4)
		.map((channel) => Number(channel).toString(16).padStart(2, "0"))
		.join("")}`;
}

// A TTML color as a CSS color, or nothing when it is not one TTML defines.
function color(value: string | undefined): string | undefined {
	if (value === undefined) return undefined;
	const text = value.trim();
	if (/^#[0-9a-fA-F]{6}([0-9a-fA-F]{2})?$/.test(text)) return text.toLowerCase();
	const rgb = /^rgb(a?)\(\s*(\d{1,3})\s*,\s*(\d{1,3})\s*,\s*(\d{1,3})\s*(?:,\s*(\d{1,3})\s*)?\)$/.exec(text);
	if (rgb && (rgb[1] === "a") === (rgb[5] !== undefined)) {
		const channels = rgb.slice(2, rgb[1] ? 6 : 5).map(Number);
		if (channels.some((channel) => channel > 255)) return undefined;
		const [r, g, b, a] = channels;
		return a === undefined ? `rgb(${r}, ${g}, ${b})` : `rgba(${r}, ${g}, ${b}, ${+(a / 255).toFixed(3)})`;
	}
	return Object.hasOwn(NAMED, text) ? NAMED[text] : undefined;
}

// The style resolved `tts:` attributes set.
function own(attrs: Map<string, string>, families: Map<string, FontFamily | undefined>): Specified {
	const element = { attributes: attrs } as Xml.Element;
	const fontStyle = attribute(element, STYLING, "fontStyle");
	const fontWeight = attribute(element, STYLING, "fontWeight");
	const textAlign = attribute(element, STYLING, "textAlign");
	const direction = attribute(element, STYLING, "direction");
	const visibility = attribute(element, STYLING, "visibility");
	return {
		visibility: visibility === "hidden" || visibility === "visible" ? visibility : undefined,
		size: attribute(element, STYLING, "fontSize"),
		fontFamily: family(attribute(element, STYLING, "fontFamily"), families),
		direction: direction === "ltr" || direction === "rtl" ? direction : undefined,
		color: color(attribute(element, STYLING, "color")),
		backgroundColor: color(attribute(element, STYLING, "backgroundColor")),
		fontStyle:
			fontStyle === "italic" || fontStyle === "oblique"
				? "italic"
				: fontStyle === "normal"
					? "normal"
					: undefined,
		fontWeight: fontWeight === "bold" || fontWeight === "normal" ? fontWeight : undefined,
		textAlign:
			textAlign === "left" ||
			textAlign === "center" ||
			textAlign === "right" ||
			textAlign === "start" ||
			textAlign === "end"
				? textAlign
				: undefined,
	};
}

// The first IMSC generic family a `tts:fontFamily` list names; a named font is not loaded. Memoized
// by value in `families`, since many elements of a document share one list.
function family(value: string | undefined, families: Map<string, FontFamily | undefined>): FontFamily | undefined {
	if (value === undefined) return undefined;
	if (families.has(value)) return families.get(value);
	let found: FontFamily | undefined;
	for (const name of value.split(",")) {
		const generic = name.trim();
		if (Object.hasOwn(FONT_FAMILY, generic)) {
			found = generic as FontFamily;
			break;
		}
	}
	families.set(value, found);
	return found;
}

// A region's `tts:writingMode` as the text direction and orientation it sets.
function writing(mode: string | undefined): Pick<Look, "direction" | "vertical"> {
	switch (mode) {
		case "rltb":
		case "rl":
			return { direction: "rtl" };
		case "tbrl":
		case "tb":
			return { vertical: "rl" };
		case "tblr":
			return { vertical: "lr" };
		case "lrtb":
		case "lr":
			return { direction: "ltr" };
		default:
			return {};
	}
}

// The inheritable part of a style: background color applies only where it is specified.
function inheritable(style: Look): Look {
	const { backgroundColor: _, ...rest } = style;
	return rest;
}

// The part of a style a run draws itself; alignment belongs to the paragraph.
function span(style: Look): Look {
	const { textAlign: _, ...rest } = style;
	return rest;
}

// A style without its absent fields, or nothing when every field is absent.
function defined(style: Look): Look | undefined {
	const out = Object.fromEntries(Object.entries(style).filter(([, value]) => value !== undefined)) as Look;
	return Object.keys(out).length ? out : undefined;
}

// Draw segments active over `[start, end)` as runs, joining neighbors that draw the same, so a cue
// holds as few runs as its styling needs. `background` paints behind a run without its own. Caps
// merged text early (with headroom for whitespace trimming) so oversized segments are bounded before
// `trim` and `bound`.
function merge(segments: Segment[], start: number, end: number, background: string | undefined): Run[] {
	const out: Run[] = [];
	const maxChars = 2 * MAX_TEXT;
	let chars = 0;
	for (const segment of segments) {
		if (segment.begin > start || segment.end < end) continue;
		const { style, preserve } = segment;
		let text = segment.text;
		if (chars >= maxChars) break;
		if (chars + text.length > maxChars) text = text.slice(0, maxChars - chars);
		chars += text.length;
		const next = flat(text, style, background);
		if (preserve) next.preserve = true;
		const last = out.at(-1);
		if (last && same(last, next)) last.text += text;
		else out.push(next);
	}
	return out;
}

function flat(text: string, look: Look | undefined, background: string | undefined): Run {
	const run: Run = { text };
	if (look?.fontWeight === "bold") run.bold = true;
	if (look?.fontStyle === "italic") run.italic = true;
	if (look?.color) run.color = look.color;
	if (look?.fontSize !== undefined) run.fontSize = look.fontSize;
	if (look?.fontFamily && look.fontFamily !== "default") run.fontFamily = look.fontFamily;
	const fill = look?.backgroundColor ?? background;
	if (fill) run.backgroundColor = fill;
	return run;
}

function same(a: Run, b: Run): boolean {
	return (
		a.bold === b.bold &&
		a.italic === b.italic &&
		a.color === b.color &&
		a.backgroundColor === b.backgroundColor &&
		a.fontSize === b.fontSize &&
		a.fontFamily === b.fontFamily &&
		a.preserve === b.preserve
	);
}

// Drop the whitespace that collapsing leaves at each line's edges, as a TTML presenter does. A run
// under `xml:space="preserve"` keeps every space as written, whatever its neighbors do.
function trim(runs: Run[]): Run[] {
	const out = runs.map((r) => (r.preserve ? { ...r } : { ...r, text: r.text.replace(/ *\n */g, "\n") }));
	// Collapsing ran per text node, so a space run can still straddle two of them, or a span's end.
	for (const r of out) if (!r.preserve) r.text = r.text.replace(/ {2,}/g, " ");
	let prev: Run | undefined;
	for (const cur of out) {
		if (!cur.text) continue;
		if (prev) {
			if (!cur.preserve && /[ \n]$/.test(prev.text)) cur.text = cur.text.replace(/^ +/, "");
			if (!cur.text) continue;
			if (!prev.preserve && cur.text.startsWith("\n")) prev.text = prev.text.replace(/ +$/, "");
		}
		if (cur.text) prev = cur;
	}
	const nonempty = out.filter((r) => r.text);
	const [first, last] = [nonempty[0], nonempty.at(-1)];
	if (first && !first.preserve) first.text = first.text.replace(/^ +/, "");
	if (last && !last.preserve) last.text = last.text.replace(/ +$/, "");
	return nonempty.filter((r) => r.text);
}

// A cue's runs cut to MAX_RUNS and MAX_TEXT, since a document is untrusted.
function bound(runs: Run[]): Run[] {
	const kept: Run[] = [];
	let budget = MAX_TEXT;
	for (const run of runs) {
		if (kept.length === MAX_RUNS || budget === 0) break;
		const text = run.text.slice(0, budget);
		budget -= text.length;
		kept.push({ ...run, text });
	}
	return kept;
}

// Whether every visible (non-whitespace) run has the same value for one field, and that value when
// it does. Ignoring whitespace-only runs (such as `<br/>` between styled spans) keeps cue-box
// styles intact across multi-line captions.
type Shared<T> = { same: true; value: T } | { same: false };

function shared<K extends keyof Run>(runs: Run[], key: K): Shared<Run[K]> {
	const visible = runs.filter((run) => run.text.trim().length > 0);
	const first = visible[0]?.[key];
	return visible.every((run) => run[key] === first) ? { same: true, value: first } : { same: false };
}

// Escape decoded text so it stays text in cue markup. media-captions decodes entities in cue text
// once after tokenizing it, then assigns the result to `innerHTML`, so each character is escaped one
// level deeper than usual, as the renderer does for `utf8` cues. No raw `<` is left to start a tag.
function escapeText(text: string): string {
	return text
		.replaceAll("&", "&amp;amp;")
		.replaceAll("<", "&amp;lt;")
		.replaceAll(">", "&amp;gt;")
		.replaceAll('"', "&amp;quot;");
}

/**
 * The media-captions cue for one pending cue.
 *
 * A color, background, font size or family every run shares goes on the cue box through
 * `VTTCue.style`, which the library applies with `style.setProperty`. Bold and italic, and a color
 * or background that differs within the cue and is a WebVTT color class, go in the cue text as
 * WebVTT tags written here, never copied from the document; any other differing value is dropped,
 * so that text draws in the cue's default. The text between the tags is escaped with {@link escapeText}.
 */
function toCue(pending: Pending): VTTCue {
	const { runs } = pending;
	const fg = shared(runs, "color");
	const bg = shared(runs, "backgroundColor");
	const size = shared(runs, "fontSize");
	const font = shared(runs, "fontFamily");

	let text = "";
	for (const run of runs) {
		let body = escapeText(run.text);
		if (run.italic) body = `<i>${body}</i>`;
		if (run.bold) body = `<b>${body}</b>`;
		const color = !fg.same && run.color ? CLASSES[opaque(run.color)] : undefined;
		const fill = !bg.same && run.backgroundColor ? CLASSES[opaque(run.backgroundColor)] : undefined;
		const classes = [color && colorClass(color), fill && colorClass(fill, true)].filter(Boolean);
		if (classes.length) body = `<c.${classes.join(".")}>${body}</c>`;
		text += body;
	}

	const cue = new VTTCue(pending.start, pending.end, text);
	const style: Record<string, string> = {};
	if (fg.same && fg.value) style["--cue-color"] = fg.value;
	if (bg.same && bg.value) style["--cue-bg-color"] = bg.value;
	if (size.same && size.value !== undefined && Number.isFinite(size.value) && size.value >= 0) {
		// The overlay's height, which media-captions sets on it, keeps the size relative to the video.
		style["font-size"] = `calc(var(--overlay-height) * ${size.value} / 100)`;
		style["--cue-line-height"] = "1.2em";
	}
	const css = font.same && font.value ? FONT_FAMILY[font.value] : undefined;
	if (css) style["font-family"] = css;
	if (pending.direction) style.direction = pending.direction;
	if (pending.align) cue.align = pending.align;
	if (pending.vertical) cue.vertical = pending.vertical;
	if (pending.verticalBox) {
		// media-captions ignores VTTRegion on vertical cues. Position the cue itself, with
		// physical percentages that stay relative to the overlay when it resizes.
		const { x, y, width, height } = pending.verticalBox;
		style.left = `${x}%`;
		style.top = `${y}%`;
		style.width = `${width}%`;
		style.height = `${height}%`;
		style.display = "flex";
		style["flex-direction"] = "column";
		style["align-items"] =
			pending.align === "center"
				? "center"
				: pending.align === "right" || pending.align === "end"
					? "flex-end"
					: "flex-start";
		// `column` follows the block axis. Its flex start and end therefore match TTML's before and
		// after edges in either vertical writing direction.
		style["justify-content"] =
			pending.region?.regionAnchorY === 50
				? "center"
				: pending.region?.regionAnchorY === 100
					? "flex-end"
					: "flex-start";
	} else if (pending.region) cue.region = pending.region;
	if (Object.keys(style).length) cue.style = style;
	return cue;
}

// The first region a descendant TTML element names, in document order. A paragraph whose spans name
// different regions draws in the first one only, a simplification: ffmpeg writes one region.
function descendantRegion(element: Xml.Element): string | undefined {
	for (const node of element.children) {
		if (typeof node === "string" || node.namespace !== TTML) continue;
		const region = node.attributes.get("region") ?? descendantRegion(node);
		if (region !== undefined) return region;
	}
	return undefined;
}

// The ids an element's `style` attribute references, in order. A value over MAX_STYLE_VALUE is
// ignored, like a styling value, so the styles each element merges are bounded.
function refs(element: Xml.Element): string[] {
	const value = element.attributes.get("style") ?? "";
	if (value.length > MAX_STYLE_VALUE) return [];
	return value.split(/\s+/).filter(Boolean);
}

function parameter(root: Xml.Element, name: string): string | undefined {
	return attribute(root, PARAMETER, name);
}

function attribute(element: Xml.Element, namespace: string, name: string): string | undefined {
	return element.attributes.get(`{${namespace}}${name}`);
}

function xmlId(element: Xml.Element): string | undefined {
	return element.attributes.get(`{${Xml.XML_NAMESPACE}}id`);
}

function child(element: Xml.Element | undefined, name: string): Xml.Element | undefined {
	return children(element, name)[0];
}

function children(element: Xml.Element | undefined, name: string): Xml.Element[] {
	if (!element) return [];
	return element.children.filter(
		(node): node is Xml.Element => typeof node !== "string" && node.namespace === TTML && node.name === name,
	);
}

// A root `tts:extent` in pixels, which pixel lengths elsewhere are measured against.
function pixels(value: string): [number, number] | undefined {
	const match = /^(\d+(?:\.\d+)?)px\s+(\d+(?:\.\d+)?)px$/.exec(value.trim());
	if (!match) return undefined;
	const [w, h] = [Number(match[1]), Number(match[2])];
	return w > 0 && h > 0 ? [w, h] : undefined;
}
