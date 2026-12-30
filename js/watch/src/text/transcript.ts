import { type Transcript, TranscriptSchema } from "@moq/hang/catalog";
import { Stream } from "@moq/json";
import { DEFAULT_DELAY_MS } from "./source.ts";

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

// Whether `text[i]` may end a page.
function space(text: string, i: number): boolean {
	return /\s/.test(text[i]);
}

/**
 * Where a revision's timed words sit in its text, and what to show and highlight at a time.
 *
 * Lookups binary-search running maxima of the word times, so one frame costs O(log n) however many
 * words a revision carries. With word times in order, as in any real transcript, the highlight is
 * exactly the words playing; otherwise it stays bounded and merely approximate. Text that no word
 * times, such as a revision without `words` or a tail its words miss, plays at an even pace across
 * the rest of the revision.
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
	// The text after the last matched word, which plays evenly from its end until the revision's.
	readonly #tail: { from: number; start: number; end: number };

	// `from` is where the page was asked to start, before skipping whitespace to `start`.
	#page: { from: number; start: number; end: number };

	constructor(revision: Pick<Transcript, "text" | "words" | "start" | "end">) {
		const { text, words = [] } = revision;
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
		this.#tail = { from: at, start: count > 0 ? end[count - 1] : revision.start, end: revision.end };
		this.#page = this.#turn(0);
	}

	/** The characters to show at `t` on the revision's own clock. */
	view(t: number): View {
		// The last word to have started, and the first still playing.
		const last = upper(this.#start, t) - 1;
		const first = Math.min(upper(this.#end, t), last + 1);
		let focusStart: number;
		let focusEnd: number;
		const tail = this.#tail;
		if (first === this.#from.length && t >= tail.start && tail.from < this.text.length) {
			// Past every timed word: read the rest of the text at an even pace.
			const pace = tail.end > tail.start ? (t - tail.start) / (tail.end - tail.start) : 1;
			const at = Math.floor(tail.from + Math.min(pace, 1) * (this.text.length - tail.from));
			focusStart = Math.min(at, this.text.length - 1);
			focusEnd = focusStart + 1;
		} else {
			const focus = Math.min(first, last);
			focusStart = focus < 0 ? 0 : this.#from[focus];
			focusEnd = last < 0 ? 0 : this.#to[last];
		}
		const page = this.#page;
		// A focus longer than a page needs only its start on screen.
		if (focusStart < page.from || Math.min(focusEnd, focusStart + PAGE_CHARS) > page.end) {
			// Read on from the page's end when the focus fits there, so no text between pages goes unseen.
			const next = focusStart >= page.start ? this.#turn(page.end) : undefined;
			this.#page = next && focusStart >= next.from && focusEnd <= next.end ? next : this.#turn(focusStart);
		}

		const { start, end } = this.#page;
		const clamp = (offset: number) => Math.min(Math.max(offset, start), end);
		if (first > last) return { start, end, markStart: start, markEnd: start };
		return { start, end, markStart: clamp(this.#from[first]), markEnd: clamp(this.#to[last]) };
	}

	// The page from `at`, past any leading whitespace, ending before the first word that does not fit.
	#turn(at: number): { from: number; start: number; end: number } {
		const text = this.text;
		let start = at;
		while (start < text.length && start < at + PAGE_CHARS && space(text, start)) start++;
		const limit = start + PAGE_CHARS;
		if (limit >= text.length) return { from: at, start, end: text.length };

		// End before the first matched word that runs past the limit, or else at the last whitespace.
		const next = upper(this.#to, limit);
		const floor = Math.max(start, next > 0 ? this.#to[next - 1] : start);
		const fits = next < this.#to.length && this.#from[next] <= limit;
		let end = fits ? this.#from[next] : floor;
		if (!fits) {
			for (let i = limit; i > floor; i--) {
				if (space(text, i)) {
					end = i;
					break;
				}
			}
		}
		// A word longer than a page is cut at the limit.
		return { from: at, start, end: end > start ? end : limit };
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
			timeline: new Timeline(revision),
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

	/** Remove every queued revision, such as when the selected rendition reaches its catalog end. */
	clear(): void {
		for (const key of [...this.#segments.keys()]) this.#remove(key);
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
