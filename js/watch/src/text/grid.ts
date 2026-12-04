import { type Caption, COLUMNS, type Color, ROWS } from "./cea608/index.ts";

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

/**
 * An overlay laid out as the CEA-608 grid: 15 rows of 32 columns inside a 10% safe margin. Each row
 * is sized from the overlay's height, so the caption scales with the video.
 */
export function create(): HTMLDivElement {
	const grid = document.createElement("div");
	const style = grid.style;
	style.position = "absolute";
	style.inset = "10%";
	style.pointerEvents = "none";
	style.display = "grid";
	style.gridTemplateRows = `repeat(${ROWS}, 1fr)`;
	style.gridTemplateColumns = `repeat(${COLUMNS}, 1fr)`;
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
		line.style.gridColumn = `${row.indent + 1} / -1`;
		line.style.justifySelf = "start";
		line.style.whiteSpace = "pre";
		// A row holds about 80% of its cell, leaving the gap 608 decoders draw between rows.
		line.style.fontSize = `${80 / ROWS}cqh`;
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
