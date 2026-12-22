/**
 * The caption model a CEA-608 decoder produces: rows on the 15 x 32 grid, each a list of styled spans.
 *
 * @module
 */
/** A CEA-608 caption service: CC1 and CC2 ride in field 1, CC3 and CC4 in field 2. */
export type Channel = "CC1" | "CC2" | "CC3" | "CC4";

// Every channel, in order.
const CHANNELS: readonly Channel[] = ["CC1", "CC2", "CC3", "CC4"];

/** The {@link Channel} named exactly `value`, or undefined for any other string. */
export function channel(value: string): Channel | undefined {
	return CHANNELS.find((channel) => channel === value);
}

/**
 * The channel a `cea608` rendition carries: its `channel`, else undefined, for a track (such as one
 * converted from MSF) whose bytes are decoded unfiltered. `label` is only a display name.
 */
export function rendition(config: { channel?: string }): Channel | undefined {
	return channel(config.channel ?? "");
}

/** A CEA-608 foreground color. */
export type Color = "white" | "green" | "blue" | "cyan" | "red" | "yellow" | "magenta";

/** A run of characters sharing one style. */
export type Span = { text: string; color: Color; italic: boolean; underline: boolean };

/** One displayed row of the 15 x 32 caption grid. */
export type Row = {
	/** The row, from 1 (top) to 15 (bottom). */
	row: number;
	/** The column of the first character, from 0 to 31. */
	indent: number;
	/** The row's text from `indent` on, split where the style changes. */
	spans: Span[];
};

/** What the decoder displays: the rows holding text, top to bottom. Empty when nothing shows. */
export type Caption = { rows: Row[] };
