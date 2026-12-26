import { type Caption, COLUMNS, type Color, ROWS } from "./cea608/decoder.ts";

// The CEA-608 palette, as CSS colors.
const CSS: Record<Color, string> = {
	white: "#fff",
	green: "#0f0",
	blue: "#00f",
	cyan: "#0ff",
	red: "#f00",
	yellow: "#ff0",
	magenta: "#f0f",
};

// The widest advance of a common monospace font, in ems (Menlo and DejaVu Sans Mono are 0.602).
const ADVANCE = 0.61;

// A row's glyphs fill about 80% of its height, leaving the gap 608 decoders draw between rows, unless
// 32 of them would overflow the grid's width.
const FONT_SIZE = `min(${80 / ROWS}cqh, ${100 / (COLUMNS * ADVANCE)}cqw)`;

/**
 * An overlay laid out as the CEA-608 grid: 15 rows inside a 10% safe margin, each 32 glyphs wide and
 * centered. Glyphs are sized from the overlay's height and width, so the caption scales with the
 * video and fits a portrait player.
 */
export function create(): HTMLDivElement {
	const grid = document.createElement("div");
	const style = grid.style;
	style.position = "absolute";
	style.inset = "10%";
	style.pointerEvents = "none";
	style.display = "grid";
	style.gridTemplateRows = `repeat(${ROWS}, 1fr)`;
	style.containerType = "size";
	style.fontFamily = "monospace";
	style.lineHeight = "1";
	return grid;
}

/**
 * Replace the grid's rows with `caption`'s. The text goes in through `textContent` only: it comes off
 * the wire, and no markup in it is ever interpreted.
 */
export function fill(grid: HTMLElement, caption: Caption): void {
	const rows = caption.rows.map((row) => {
		const line = document.createElement("div");
		line.style.gridRow = String(row.row);
		line.style.justifySelf = "start";
		line.style.whiteSpace = "pre";
		line.style.fontSize = FONT_SIZE;
		// Columns are glyph advances, so indented rows line up with the characters above them; the 32
		// columns sit centered in the grid.
		line.style.marginLeft = `calc((100cqw - ${COLUMNS}ch) / 2 + ${row.indent}ch)`;
		line.style.background = "rgba(0, 0, 0, 0.8)";
		for (const span of row.spans) {
			const text = document.createElement("span");
			text.textContent = span.text;
			text.style.color = CSS[span.color];
			if (span.italic) text.style.fontStyle = "italic";
			if (span.underline) text.style.textDecoration = "underline";
			line.appendChild(text);
		}
		return line;
	});
	grid.replaceChildren(...rows);
}
