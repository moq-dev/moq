import { type Transcript, TranscriptSchema } from "@moq/hang/catalog";
import { Stream } from "@moq/json";

const decoder = new Stream.Decoder<Transcript>({ schema: TranscriptSchema });

type Segment = {
	revision: Transcript;
	start: number;
	end: number;
	offset: number;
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

	ingest(group: bigint, payload: Uint8Array, start: number, arrival?: number): void {
		const revision = decoder.decode(payload);
		const key = `${group}/${revision.id}`;
		this.#segments.get(key)?.node?.remove();
		this.#segments.delete(key);
		const duration = revision.end - revision.start;
		const show = arrival !== undefined && arrival >= start + duration ? arrival : start;
		this.#segments.set(key, {
			revision,
			start: show,
			end: show + duration,
			offset: show - revision.start,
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
			if (now >= segment.end) {
				this.#remove(key);
				continue;
			}
			if (now < segment.start) {
				segment.node?.remove();
				continue;
			}
			segment.node ??= this.#caption(segment);
			if (!segment.node.parentNode) this.#overlay.append(segment.node);
			for (const word of segment.words) {
				const active = now >= word.start + segment.offset && now < word.end + segment.offset;
				word.node.style.color = active ? "yellow" : "";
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
			if (index < 0) break;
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
