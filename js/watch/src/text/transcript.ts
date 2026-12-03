import { type Transcript, TranscriptSchema } from "@moq/hang/catalog";
import { Stream } from "@moq/json";

// Allow late recognition results before the publisher has advertised its rendition delay.
const DEFAULT_DELAY_MS = 3000;

/**
 * The most characters one caption shows at a time. A longer revision pages through its text as its
 * words play, so a caption costs a constant number of DOM nodes however many words it carries.
 *
 * @internal
 */
export const PAGE_CHARS = 500;

// How far past the previous match a word may sit in the text. Bounding the search keeps matching
// linear in the payload, even when a backend's tokenization differs from its text throughout.
const MATCH_SLACK = 256;

// The most payload bytes the retained segments hold together, evicting the oldest first. The newest
// revision always stays, so a frame larger than this still displays alone.
const RETAINED_BYTES = 1024 * 1024;

const decoder = new Stream.Decoder<Transcript>({ schema: TranscriptSchema });

/** The characters of a revision on screen, and the highlighted range within them. @internal */
export type View = {
	start: number;
	end: number;
	markStart: number;
	markEnd: number;
};

// The first index whose value exceeds `t`, in an array sorted ascending.
function upper(values: ArrayLike<number>, t: number): number {
	let lo = 0;
	let hi = values.length;
	while (lo < hi) {
		const mid = (lo + hi) >>> 1;
		if (values[mid] <= t) lo = mid + 1;
		else hi = mid;
	}
	return lo;
}

/**
 * Where a revision's timed words sit in its text, and what to show and highlight at a time.
 *
 * Lookups binary-search running maxima of the word times, so one frame costs O(log n) however many
 * words a revision carries. With word times in order, as in any real transcript, the highlight is
 * exactly the words playing; otherwise it stays bounded and merely approximate.
 *
 * @internal
 */
export class Timeline {
	readonly text: string;

	// Character offsets of each matched word, ascending.
	readonly #from: Uint32Array;
	readonly #to: Uint32Array;
	// Running maxima of the matched words' start and end times, so both sort ascending.
	readonly #start: Float64Array;
	readonly #end: Float64Array;

	#page: { start: number; end: number };

	constructor(text: string, words: readonly { text: string; start: number; end: number }[] = []) {
		this.text = text;
		const from = new Uint32Array(words.length);
		const to = new Uint32Array(words.length);
		const start = new Float64Array(words.length);
		const end = new Float64Array(words.length);
		let count = 0;
		let at = 0;
		for (const word of words) {
			if (!word.text) continue;
			const index = text.slice(at, at + MATCH_SLACK + word.text.length).indexOf(word.text);
			// The transcript text is authoritative when a backend supplies a different tokenization.
			if (index < 0) continue;
			from[count] = at + index;
			to[count] = at + index + word.text.length;
			start[count] = Math.max(word.start, count > 0 ? start[count - 1] : word.start);
			end[count] = Math.max(word.end, count > 0 ? end[count - 1] : word.end);
			at = to[count++];
		}
		this.#from = from.slice(0, count);
		this.#to = to.slice(0, count);
		this.#start = start.slice(0, count);
		this.#end = end.slice(0, count);
		this.#page = this.#turn(-1);
	}

	/** The characters to show at `t` on the revision's own clock. */
	view(t: number): View {
		// The last word to have started, and the first still playing.
		const last = upper(this.#start, t) - 1;
		const first = Math.min(upper(this.#end, t), last + 1);
		const focus = first <= last ? first : last;
		const focusStart = focus < 0 ? 0 : this.#from[focus];
		const focusEnd = last < 0 ? 0 : this.#to[last];
		if (focusStart < this.#page.start || focusEnd > this.#page.end) this.#page = this.#turn(focus);

		const { start, end } = this.#page;
		const clamp = (offset: number) => Math.min(Math.max(offset, start), end);
		if (first > last) return { start, end, markStart: start, markEnd: start };
		return { start, end, markStart: clamp(this.#from[first]), markEnd: clamp(this.#to[last]) };
	}

	// The page starting at word `index`, or at the text's start before the first word.
	#turn(index: number): { start: number; end: number } {
		const start = index <= 0 ? 0 : this.#from[index];
		const limit = start + PAGE_CHARS;
		if (limit >= this.text.length) return { start, end: this.text.length };
		// The page ends just before the first word that does not fit, unless that is its first word.
		const next = upper(this.#to, limit);
		const end = next < this.#to.length && next > index ? Math.min(this.#from[next], limit) : limit;
		return { start, end: end > start ? end : limit };
	}
}

type Caption = {
	line: HTMLElement;
	before: Text;
	mark: HTMLElement;
	after: Text;
	view?: View;
};

type Segment = {
	revision: Pick<Transcript, "start" | "end" | "speaker">;
	timeline: Timeline;
	bytes: number;
	start: number;
	arrival?: number;
	lagSeconds: number;
	caption?: Caption;
};

/** Draw timed transcript revisions as plain DOM text. @internal */
export class TranscriptOverlay {
	#segments = new Map<string, Segment>();
	#bytes = 0;

	readonly #overlay: HTMLElement;
	readonly #limit: number;

	constructor(overlay: HTMLElement, limit: number) {
		this.#overlay = overlay;
		this.#limit = limit;
	}

	ingest(group: bigint, payload: Uint8Array, start: number, arrival?: number, delayMs = DEFAULT_DELAY_MS): void {
		const revision = decoder.decode(payload);
		const key = `${group}/${revision.id}`;
		this.#remove(key);
		const lagSeconds = delayMs / 1000;
		if (arrival !== undefined && arrival - revision.end > lagSeconds) return;

		this.#segments.set(key, {
			revision: { start: revision.start, end: revision.end, speaker: revision.speaker },
			timeline: new Timeline(revision.text, revision.words),
			bytes: payload.byteLength,
			start,
			arrival,
			lagSeconds,
		});
		this.#bytes += payload.byteLength;
		while (this.#segments.size > 1 && (this.#segments.size > this.#limit || this.#bytes > RETAINED_BYTES)) {
			const oldest = this.#segments.keys().next().value;
			if (oldest === undefined) break;
			this.#remove(oldest);
		}
	}

	#remove(key: string): void {
		const segment = this.#segments.get(key);
		if (!segment) return;
		segment.caption?.line.remove();
		this.#bytes -= segment.bytes;
		this.#segments.delete(key);
	}

	render(now: number): void {
		for (const [key, segment] of this.#segments) {
			// A revision received before audio/video anchors the clock uses its first playhead.
			segment.arrival ??= now;
			const { revision, arrival } = segment;
			const start = arrival >= revision.end ? arrival : segment.start;
			const offset = start - revision.start;
			if (arrival - revision.end > segment.lagSeconds || now >= revision.end + offset) {
				this.#remove(key);
				continue;
			}
			if (now < start) {
				segment.caption?.line.remove();
				continue;
			}
			segment.caption ??= this.#caption(segment.revision.speaker);
			const { caption } = segment;
			if (!caption.line.parentNode) this.#overlay.append(caption.line);
			this.#draw(caption, segment.timeline, now - offset);
		}
	}

	#draw(caption: Caption, timeline: Timeline, t: number): void {
		const view = timeline.view(t);
		const shown = caption.view;
		if (
			shown?.start === view.start &&
			shown.end === view.end &&
			shown.markStart === view.markStart &&
			shown.markEnd === view.markEnd
		) {
			return;
		}
		caption.view = view;
		const { text } = timeline;
		caption.before.data = (view.start > 0 ? "…" : "") + text.slice(view.start, view.markStart);
		caption.mark.textContent = text.slice(view.markStart, view.markEnd);
		caption.after.data = text.slice(view.markEnd, view.end) + (view.end < text.length ? "…" : "");
	}

	#caption(speaker: number | undefined): Caption {
		const line = document.createElement("div");
		line.style.cssText =
			"width:fit-content;max-width:100%;margin:0 auto;background:#000c;color:white;white-space:pre-wrap";
		if (speaker !== undefined) line.append(`Speaker ${speaker + 1}: `);
		const before = document.createTextNode("");
		const mark = document.createElement("span");
		mark.style.color = "yellow";
		const after = document.createTextNode("");
		line.append(before, mark, after);
		return { line, before, mark, after };
	}
}
