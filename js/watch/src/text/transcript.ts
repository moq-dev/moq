import { type Transcript, TranscriptSchema } from "@moq/hang/catalog";
import { Stream } from "@moq/json";

// Allow late recognition results before the publisher has advertised its rendition delay.
const DEFAULT_DELAY_MS = 3000;

const decoder = new Stream.Decoder<Transcript>({ schema: TranscriptSchema });

type Segment = {
	revision: Pick<Transcript, "text" | "start" | "end" | "speaker" | "words">;
	start: number;
	arrival?: number;
	lagSeconds: number;
	node?: HTMLElement;
	words: { node: HTMLElement; start: number; end: number }[];
};

/** Draw timed transcript revisions as plain DOM text. @internal */
export class TranscriptOverlay {
	#segments = new Map<string, Segment>();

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

		const { text, end, speaker, words } = revision;
		this.#segments.set(key, {
			revision: { text, start: revision.start, end, speaker, words },
			start,
			arrival,
			lagSeconds,
			words: [],
		});
		if (this.#segments.size > this.#limit) {
			const oldest = this.#segments.keys().next().value;
			if (oldest !== undefined) this.#remove(oldest);
		}
	}

	#remove(key: string): void {
		this.#segments.get(key)?.node?.remove();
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
				segment.node?.remove();
				continue;
			}
			segment.node ??= this.#caption(segment);
			if (!segment.node.parentNode) this.#overlay.append(segment.node);
			for (const word of segment.words) {
				const active = now >= word.start + offset && now < word.end + offset;
				const color = active ? "yellow" : "";
				if (word.node.style.color !== color) word.node.style.color = color;
			}
		}
	}

	#caption(segment: Segment): HTMLElement {
		const { text, words, speaker } = segment.revision;
		const line = document.createElement("div");
		line.style.cssText =
			"width:fit-content;max-width:100%;margin:0 auto;background:#000c;color:white;white-space:pre-wrap";
		if (speaker !== undefined) line.append(`Speaker ${speaker + 1}: `);
		let at = 0;
		for (const word of words ?? []) {
			if (!word.text) continue;
			const index = text.indexOf(word.text, at);
			// The transcript text is authoritative when a backend supplies a different tokenization.
			if (index < 0) continue;
			line.append(text.slice(at, index));
			const node = document.createElement("span");
			node.textContent = word.text;
			line.append(node);
			segment.words.push({ node, start: word.start, end: word.end });
			at = index + word.text.length;
		}
		line.append(text.slice(at));
		return line;
	}
}
