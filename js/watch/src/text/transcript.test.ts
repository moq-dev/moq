import { describe, expect, test } from "bun:test";
import { PAGE_CHARS, Timeline, type View } from "./transcript.ts";

// A seeded generator, so a failure reproduces.
function random(seed: number): () => number {
	return () => {
		seed = (seed * 1103515245 + 12345) % 2147483648;
		return seed / 2147483648;
	};
}

type Word = { text: string; start: number; end: number };

function build(next: () => number, count: number, ordered: boolean): { text: string; words: Word[]; at: number[] } {
	const words: Word[] = [];
	const at: number[] = [];
	let text = "";
	let start = 0;
	let end = 0;
	for (let i = 0; i < count; i++) {
		if (i > 0) text += next() < 0.1 ? ", " : " ";
		at.push(text.length);
		const word = "w".repeat(1 + Math.floor(next() * 12)) + i;
		text += word;
		if (ordered) {
			// Starts and ends both ascend, but a word may still overlap the ones after it.
			start += next() * 0.4;
			end = Math.max(end, start + next() * 0.6);
			words.push({ text: word, start, end });
		} else {
			const a = next() * count;
			words.push({ text: word, start: a, end: a + next() * 5 });
		}
	}
	return { text, words, at };
}

function bounded(view: View, text: string): void {
	expect(view.start).toBeLessThanOrEqual(view.markStart);
	expect(view.markStart).toBeLessThanOrEqual(view.markEnd);
	expect(view.markEnd).toBeLessThanOrEqual(view.end);
	expect(view.end).toBeLessThanOrEqual(text.length);
	expect(view.end - view.start).toBeLessThanOrEqual(PAGE_CHARS);
}

describe("Timeline", () => {
	test("highlights exactly the words playing, matching a linear scan", () => {
		const next = random(7);
		const { text, words, at } = build(next, 2000, true);
		const timeline = new Timeline(text, words);
		const last = words[words.length - 1].end;
		// A forward sweep, then seeks in both directions.
		const times = [
			...Array.from({ length: 10_000 }, (_, i) => (i / 10_000) * (last + 1) - 0.5),
			...Array.from({ length: 2000 }, () => next() * (last + 1) - 0.5),
		];
		for (const t of times) {
			const view = timeline.view(t);
			bounded(view, text);
			const playing = words.flatMap((w, i) => (w.start <= t && t < w.end ? [i] : []));
			if (playing.length === 0) {
				expect(view.markEnd).toBe(view.markStart);
				continue;
			}
			const first = playing[0];
			const final = playing[playing.length - 1];
			expect([view.markStart, view.markEnd]).toEqual([at[first], at[final] + words[final].text.length]);
		}
	});

	test("pages through every word of a long revision in order", () => {
		const words = Array.from({ length: 10_000 }, (_, i) => ({ text: `word${i}`, start: i, end: i + 0.5 }));
		const timeline = new Timeline(words.map((w) => w.text).join(" "), words);
		let pages = 0;
		let previous = -1;
		for (const [i, word] of words.entries()) {
			const view = timeline.view(i + 0.25);
			expect(timeline.text.slice(view.markStart, view.markEnd)).toBe(word.text);
			if (view.start !== previous) pages++;
			previous = view.start;
		}
		// Each page holds as many whole words as fit, so it turns rarely.
		expect(pages).toBeLessThan((timeline.text.length / PAGE_CHARS) * 1.1 + 1);
	});

	test("stays bounded on unordered times, oversized words, and mismatched tokenization", () => {
		const next = random(11);
		const { text, words } = build(next, 3000, false);
		const giant = "x".repeat(PAGE_CHARS * 3);
		const cases: [string, Word[]][] = [
			[text, words],
			[`${giant} tail`, [{ text: giant, start: 0, end: 1 }]],
			// Every word mismatches: the text still shows from its start.
			[text, words.map((w) => ({ ...w, text: `${w.text}?` }))],
		];
		for (const [text, words] of cases) {
			const timeline = new Timeline(text, words);
			for (let i = 0; i < 2000; i++) bounded(timeline.view(next() * 3010 - 5), text);
		}
		const view = new Timeline(`${giant} tail`, [{ text: giant, start: 0, end: 1 }]).view(0.5);
		expect([view.start, view.markStart, view.markEnd, view.end]).toEqual([0, 0, PAGE_CHARS, PAGE_CHARS]);
	});

	test("skips a word the text spells differently and keeps matching after it", () => {
		const timeline = new Timeline("I have 20 dogs", [
			{ text: "I", start: 0, end: 1 },
			{ text: "have", start: 1, end: 2 },
			{ text: "twenty", start: 2, end: 3 },
			{ text: "dogs", start: 3, end: 4 },
		]);
		const marked = (t: number) => {
			const view = timeline.view(t);
			return timeline.text.slice(view.markStart, view.markEnd);
		};
		expect([marked(0.5), marked(1.5), marked(2.5), marked(3.5), marked(4.5)]).toEqual([
			"I",
			"have",
			"",
			"dogs",
			"",
		]);
	});
});
