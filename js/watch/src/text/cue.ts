/**
 * The cue model every text decoder produces (`vtt` here, and the stacked `ttml` decoder), and the
 * DOM it renders to.
 *
 * Decoders map their payload into {@link Cue}s; the renderer lays them out with media-captions and
 * builds each cue's text from its {@link Span}s with DOM calls only. Publisher text is never parsed
 * as markup, and publisher styles reach the page only as `element.style` properties.
 *
 * Positions and sizes are percentages: of the video unless a field says otherwise. Colors are CSS
 * color strings; a value the browser does not parse as a color is ignored.
 *
 * @module
 */
import type { Duration } from "@moq/clock";

/** One timed caption. */
export type Cue = {
	/** When the cue appears, on the media clock (the frame timestamp's timeline). */
	start: Duration;
	/** When the cue disappears, on the same clock. */
	end: Duration;
	/** Styled runs in display order. */
	spans: Span[];
	/** The publisher's cue identifier, display only. */
	id?: string;
	/** The region the cue draws into, shared by identity among the cues of one payload. */
	region?: Region;
	/** Cue box placement. */
	style?: Style;
};

/**
 * A run of text with inline styling: WebVTT `b`/`i`/`u`/`c`/`v`/`lang`/`ruby`, TTML span styling.
 *
 * A `"\n"` inside `text` is a forced line break.
 */
export type Span = {
	text: string;
	bold?: boolean;
	italic?: boolean;
	underline?: boolean;
	/** WebVTT `<c.a.b>` classes or TTML style ids. Kept for decoders; never applied as CSS selectors. */
	classes?: string[];
	/** The speaker, from WebVTT `<v Name>` or TTML `ttm:agent`. */
	voice?: string;
	/** A BCP-47 language tag. */
	lang?: string;
	/** Ruby annotation text drawn over `text`. */
	ruby?: string;
	/** CSS color of the text. */
	color?: string;
	/** CSS color behind the text. */
	backgroundColor?: string;
	/** Font size as a percentage of the video height (IMSC `rh`); the default text is 5. */
	fontSize?: number;
	/** An IMSC generic font family. */
	fontFamily?: FontFamily;
	/** An outline around each glyph. The renderer does not draw it yet. */
	textOutline?: TextOutline;
};

/** The IMSC generic font family names (IMSC 1.1, `tts:fontFamily`). */
export type FontFamily =
	| "default"
	| "monospace"
	| "sansSerif"
	| "serif"
	| "monospaceSansSerif"
	| "monospaceSerif"
	| "proportionalSansSerif"
	| "proportionalSerif";

/** A glyph outline, as TTML `tts:textOutline`. */
export type TextOutline = {
	/** CSS color of the outline. */
	color: string;
	/** Outline thickness as a percentage of the video height. */
	thickness: number;
};

/** Cue box placement: WebVTT cue settings, or a TTML region and alignment mapped onto them. */
export type Style = {
	vertical?: "rl" | "lr";
	/** A line number when `snapToLines`, else a percentage of the video. */
	line?: number;
	/** Whether `line` counts lines (true, the WebVTT default) or a percentage. */
	snapToLines?: boolean;
	lineAlign?: "start" | "center" | "end";
	/** Indent of the cue box, as a percentage of the region, or of the video without one. */
	position?: number;
	positionAlign?: "line-left" | "center" | "line-right";
	/** Cue box size, as a percentage of the video. */
	size?: number;
	align?: "start" | "center" | "end" | "left" | "right";
	/** Base text direction of the cue. */
	direction?: "ltr" | "rtl";
};

/**
 * A WebVTT REGION, or a region a TTML decoder maps onto the same shape.
 *
 * A region is sized by `lines`, by `height`, or both; at least one is required. For the stacked TTML
 * decoder, an IMSC region maps `tts:extent` to `width` and `height`. Its `regionAnchor` is `[0, y]`,
 * where y is 0, 50 or 100 for `tts:displayAlign` before, center or after, and `viewportAnchor` is
 * that point of the extent placed by `tts:origin`. `tts:textAlign` sets only `Style.align`, within
 * the region's width. TTML content with no region carries no Region.
 */
export type Region = {
	id: string;
	/** Width, as a percentage of the video. */
	width: number;
	/** The point of the region pinned to `viewportAnchor`, as percentages of the region. */
	regionAnchor: [number, number];
	/** Where `regionAnchor` sits, as percentages of the video. */
	viewportAnchor: [number, number];
	/** WebVTT `scroll:up`: new lines push earlier ones up. */
	scroll?: "up";
	/** TTML `tts:displayAlign`. WebVTT regions fill from the bottom ("after"). */
	displayAlign?: "before" | "center" | "after";
	/** CSS color filling the region. */
	backgroundColor?: string;
} & (
	| {
			/** Height, in lines of text. */
			lines: number;
			/** Height, as a percentage of the video. */
			height?: number;
	  }
	| { lines?: number; height: number }
);

/** The most spans one cue keeps; later ones are dropped. */
export const MAX_SPANS = 256;

/** The most characters of text (UTF-16 code units, ruby included) one cue keeps; the rest is cut. */
export const MAX_TEXT = 4096;

/** The cue's spans cut to {@link MAX_SPANS} and {@link MAX_TEXT}, since a payload is untrusted. */
export function bound(spans: Span[]): Span[] {
	const kept: Span[] = [];
	let budget = MAX_TEXT;
	for (const span of spans) {
		if (kept.length === MAX_SPANS || budget === 0) break;
		const text = span.text.slice(0, budget);
		budget -= text.length;
		const { ruby: whole, ...rest } = span;
		const ruby = whole?.slice(0, budget);
		budget -= ruby?.length ?? 0;
		// An annotation cut to nothing would draw an empty `rt`, so it goes.
		kept.push(ruby ? { ...rest, text, ruby } : { ...rest, text });
	}
	return kept;
}

/** The CSS for each IMSC generic family, from IMSC 1.1's font family table. */
const FONT_FAMILY: Record<FontFamily, string | undefined> = {
	default: undefined,
	monospace: "monospace",
	sansSerif: "sans-serif",
	serif: "serif",
	monospaceSansSerif: "ui-monospace, monospace",
	monospaceSerif: "'Courier New', monospace",
	proportionalSansSerif: "sans-serif",
	proportionalSerif: "serif",
};

/**
 * The DOM for one cue's text: a text node per plain span, elements for styled ones.
 *
 * Text only ever becomes text nodes, and other span values only `element.style` properties or the
 * `title` and `lang` properties, so no span value can become markup. Pass the result to
 * `replaceChildren`.
 */
export function render(spans: Span[]): (Node | string)[] {
	return spans.map(renderSpan);
}

function renderSpan(span: Span): Node | string {
	let node: Node | string = span.text;
	if (span.ruby !== undefined) {
		const rt = document.createElement("rt");
		rt.append(span.ruby);
		const ruby = document.createElement("ruby");
		ruby.append(node, rt);
		node = ruby;
	}
	for (const [on, tag] of [
		[span.underline, "u"],
		[span.italic, "i"],
		[span.bold, "b"],
	] as const) {
		if (!on) continue;
		const el = document.createElement(tag);
		el.append(node);
		node = el;
	}

	const family = span.fontFamily && FONT_FAMILY[span.fontFamily];
	const size = span.fontSize !== undefined && Number.isFinite(span.fontSize) && span.fontSize > 0;
	if (!span.voice && !span.lang && !span.color && !span.backgroundColor && !family && !size) return node;

	const el = document.createElement("span");
	if (span.voice) {
		el.setAttribute("part", "voice");
		el.title = span.voice;
	}
	if (span.lang) el.lang = span.lang;
	if (span.color) el.style.color = span.color;
	if (span.backgroundColor) el.style.backgroundColor = span.backgroundColor;
	if (family) el.style.fontFamily = family;
	// The overlay's height, which media-captions sets on it, keeps the size relative to the video.
	if (size) el.style.fontSize = `calc(var(--overlay-height) * ${span.fontSize} / 100)`;
	el.append(node);
	return el;
}
