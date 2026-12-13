/**
 * The one place decoded {@link Cue}s become media-captions cues and regions.
 *
 * Each cue reaches the library with empty text, because the library builds cue elements with
 * `innerHTML`; {@link Overlay} fills them from the cue's spans instead.
 *
 * @module
 */
import { CaptionsRenderer, VTTCue, VTTRegion } from "media-captions";
import { bound, type Cue, type Region, render, type Span } from "./cue.ts";

// One line of default text, as a percentage of the video: captions.css draws 5% text at 1.2 lines.
const LINE_HEIGHT = 6;

/** A media-captions cue that carries its spans, drawn by {@link Overlay}. */
export class SpanCue extends VTTCue {
	/** The cue's text, already bounded. */
	readonly spans: Span[];

	constructor(start: number, end: number, spans: Span[]) {
		super(start, end, "");
		this.spans = bound(spans);
	}
}

/** A media-captions region that keeps the model fields the library has no place for. */
class ModelRegion extends VTTRegion {
	readonly model: Region;

	constructor(model: Region) {
		super();
		this.model = model;
		this.id = model.id;
		this.width = model.width;
		this.lines = model.lines ?? Math.max(1, Math.floor((model.height ?? LINE_HEIGHT) / LINE_HEIGHT));
		[this.regionAnchorX, this.regionAnchorY] = model.regionAnchor;
		[this.viewportAnchorX, this.viewportAnchorY] = model.viewportAnchor;
		this.scroll = model.scroll ?? "";
	}
}

/** The media-captions cues for `cues`, in order, with one region object per model region. */
export function toVTTCues(cues: Cue[]): SpanCue[] {
	const regions = new Map<Region, ModelRegion>();
	return cues.map((cue) => {
		const vtt = new SpanCue(cue.start.asSecs(), cue.end.asSecs(), cue.spans);
		if (cue.id !== undefined) vtt.id = cue.id;
		const style = cue.style ?? {};
		if (style.vertical !== undefined) vtt.vertical = style.vertical;
		if (style.line !== undefined) vtt.line = style.line;
		if (style.snapToLines !== undefined) vtt.snapToLines = style.snapToLines;
		if (style.lineAlign !== undefined) vtt.lineAlign = style.lineAlign;
		if (style.position !== undefined) vtt.position = style.position;
		if (style.positionAlign !== undefined) vtt.positionAlign = style.positionAlign;
		if (style.size !== undefined) vtt.size = style.size;
		if (style.align !== undefined) vtt.align = style.align;
		// The library applies these to the cue box with `style.setProperty`.
		if (style.direction !== undefined) vtt.style = { direction: style.direction };
		if (cue.region) {
			let region = regions.get(cue.region);
			if (!region) {
				region = new ModelRegion(cue.region);
				regions.set(cue.region, region);
			}
			vtt.region = region;
		}
		return vtt;
	});
}

/**
 * Replace the text media-captions put in a cue element: a {@link SpanCue}'s spans, or nothing for
 * any other cue, so library-built `innerHTML` never shows. Exported for tests.
 *
 * @internal
 */
export function fillCue(el: Pick<Element, "replaceChildren"> | null, cue: VTTCue): void {
	if (!el) return;
	if (cue instanceof SpanCue) el.replaceChildren(...render(cue.spans));
	else el.replaceChildren();
}

const DISPLAY_ALIGN = { before: "flex-start", center: "center", after: "flex-end" } as const;

/**
 * The names of the library's cue and region element builders, private and so not in its types.
 *
 * media-captions 0.0.18 (pinned) ships a development build, picked by the `development` and `test`
 * export conditions, and a production build that shortens private names. Exported for tests.
 *
 * @internal
 */
export const BUILDERS = [
	{ cue: "_createCueElement", region: "_createRegionElement" },
	{ cue: "L", region: "M" },
] as const;

/** The builders' names in the loaded build of the library, or undefined if it has neither. @internal */
export function builders(proto: object): (typeof BUILDERS)[number] | undefined {
	const at = proto as Record<string, unknown>;
	return BUILDERS.find((names) => typeof at[names.cue] === "function" && typeof at[names.region] === "function");
}

/**
 * media-captions' renderer, drawing each cue's text from its spans with DOM calls.
 *
 * Wraps the library's cue and region element builders, so the spans are in place before the
 * library measures the cue for layout. A library build with neither set of names fails
 * construction rather than drawing no text.
 */
export class Overlay extends CaptionsRenderer {
	constructor(overlay: HTMLElement) {
		super(overlay);
		const names = builders(CaptionsRenderer.prototype);
		if (!names) throw new Error("media-captions no longer has the element builders text/layout.ts wraps");
		const createCue: (this: CaptionsRenderer, cue: VTTCue) => HTMLElement = Reflect.get<object, string>(
			this,
			names.cue,
		);
		const createRegion: (this: CaptionsRenderer, region: VTTRegion) => HTMLElement = Reflect.get<object, string>(
			this,
			names.region,
		);

		Reflect.set(this, names.cue, (cue: VTTCue) => {
			const display = createCue.call(this, cue);
			// The library puts the cue element, holding the text, inside the positioned box.
			fillCue(display.firstElementChild, cue);
			return display;
		});
		Reflect.set(this, names.region, (region: VTTRegion) => {
			const el = createRegion.call(this, region);
			if (!(region instanceof ModelRegion)) return el;
			const { displayAlign, backgroundColor } = region.model;
			if (displayAlign) el.style.justifyContent = DISPLAY_ALIGN[displayAlign];
			if (backgroundColor) el.style.backgroundColor = backgroundColor;
			return el;
		});
	}
}
