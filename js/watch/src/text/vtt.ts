import { parseText, type VTTCue } from "media-captions";

// The WebVTT tags kept as styling. Everything else (`v`, `lang`, karaoke timestamps, unknown names)
// is dropped and only its text shows.
const TAGS = new Set(["b", "i", "u", "c", "ruby", "rt"]);

// Prefix the WebVTT colors so media-captions emits classes instead of inline styles.
const COLORS = new Set(["white", "lime", "cyan", "red", "yellow", "magenta", "blue", "black"]);

/** The CSP-safe class name for a WebVTT default color, styled by {@link COLOR_CSS}. @internal */
export function colorClass(color: string, background = false): string {
	return background ? `moq-c-bg-${color}` : `moq-c-${color}`;
}

export const COLOR_CSS = [...COLORS]
	.map(
		(color) =>
			`.${colorClass(color)} { color: ${color}; } .${colorClass(color, true)} { background-color: ${color}; }`,
	)
	.join("\n");

function colorClasses(classes: string[]): string {
	// Match media-captions: the last color of each kind wins, regardless of CSS rule order.
	let foreground = "";
	let background = "";
	for (const name of classes) {
		if (COLORS.has(name)) foreground = `.${colorClass(name)}`;
		else if (name.startsWith("bg_") && COLORS.has(name.slice(3)))
			background = `.${colorClass(name.slice(3), true)}`;
	}
	return foreground + background;
}

// The library builds nested tags recursively, so unbounded nesting overflows the stack. No real cue
// comes near this.
const MAX_DEPTH = 32;

// A cue timing line up to its end time, capturing the hours of each. The hours are optional.
const TIMING = /^(?:(\d+):)?(\d{2}:\d{2}(?:\.\d{1,3})?[ \t]*-->[ \t]+)(?:(\d+):)?(?=\d{2}:\d{2})/gm;

/**
 * Rebuild untrusted WebVTT cue text so media-captions can only build allowlisted elements from it.
 *
 * The library tokenizes the text, decodes entities once, and assigns the result to `innerHTML`, so
 * `&lt;img onerror=...&gt;` would become a live element. Every tag here is written from {@link TAGS}
 * and {@link COLORS}, never copied. In the text between, `&` is escaped once, so the library's decode
 * restores the publisher's own entity for the browser to read as a character, and `>` and `"` are
 * escaped twice, so they are still escaped when they reach `innerHTML`. No `<` is left to escape.
 *
 * @internal
 */
export function sanitizeVtt(text: string): string {
	const open: string[] = [];
	let out = "";
	for (const [, data, tag] of text.matchAll(/([^<]+)|<([^>]*)>?/g)) {
		if (data !== undefined) {
			out += data.replaceAll("&", "&amp;").replaceAll(">", "&amp;gt;").replaceAll('"', "&amp;quot;");
			continue;
		}

		const [name, ...classes] = tag.split(/\s/, 1)[0].split(".");
		if (name.startsWith("/")) {
			// The library pops on any closing tag, so only emit one that matches. `</ruby>` also ends its `<rt>`.
			if (name === "/ruby" && open.at(-1) === "rt") {
				open.pop();
				out += "</rt>";
			}
			if (open.at(-1) !== name.slice(1)) continue;
			open.pop();
			out += `<${name}>`;
		} else if (TAGS.has(name) && open.length < MAX_DEPTH && (name !== "rt" || open.at(-1) === "ruby")) {
			open.push(name);
			out += `<${name}${colorClasses(classes)}>`;
		}
	}
	return out;
}

/**
 * Parse a self-contained WebVTT segment into cues that are safe to render.
 *
 * The library reads at most two hour digits, but a source timed from the unix epoch has cues near
 * hour 499,000, so the segment is parsed relative to its earliest hour.
 *
 * @internal
 */
export async function parseVtt(text: string): Promise<VTTCue[]> {
	let base: number | undefined;
	for (const [, start = "0"] of text.matchAll(TIMING)) base = Math.min(base ?? Number(start), Number(start));
	const shift = base ?? 0;

	const hours = (value = "0") => String(Number(value) - shift).padStart(2, "0");
	const relative = text.replace(TIMING, (_, start, rest, end) => `${hours(start)}:${rest}${hours(end)}:`);
	const { cues } = await parseText(relative, { type: "vtt" });
	for (const cue of cues) {
		cue.startTime += shift * 3600;
		cue.endTime += shift * 3600;
		cue.text = sanitizeVtt(cue.text);
	}
	return cues;
}
