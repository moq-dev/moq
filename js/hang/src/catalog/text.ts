import * as z from "zod/mini";
import type { Shape } from "../shape.ts";
import { type Container, ContainerSchema } from "./container.ts";
import { type U53, u53Schema } from "./integers.ts";
import { type RelativeBroadcast, RelativeBroadcastSchema } from "./path.ts";
import { countSchema, renditions } from "./section.ts";
import { ENTRY_VERSION } from "./version.ts";

/**
 * The cue serialization format of a text track, mirroring the Rust `TextFormat`.
 *
 * Known values are `"vtt"` (WebVTT), `"ttml"` (one complete TTML/IMSC1 document per frame, clipped
 * to the frame, whose `body` begins at the frame timestamp), `"utf8"` (raw text), `"transcript"` (a JSON segment
 * revision), and `"cea608"` (raw CEA-608 byte pairs for the one caption channel the rendition's `channel` names).
 * Any other string is an unrecognized format the consumer should ignore. The frame timestamp always carries
 * the cue's start time, so a relay never parses the payload.
 */
export const TextFormatSchema: z.ZodMiniType<string, string> = z.string();

/**
 * The accessibility role of a text track, mirroring the Rust `TextRole`.
 *
 * Known values are `"subtitle"` (dialogue only) and `"caption"` (all audio, i.e. SDH). It is a
 * plain string rather than an enum because the vocabulary is borrowed from
 * [draft-ietf-moq-msf](https://datatracker.ietf.org/doc/draft-ietf-moq-msf/) and is expected to
 * grow: an unrecognized role must leave the rendition listed (and republishable verbatim), not
 * drop the catalog's captions. Treat anything else as `"subtitle"`.
 */
export const TextRoleSchema: z.ZodMiniType<TextRole, TextRole> = z.string();

/**
 * Schema for a single text (caption/subtitle) rendition.
 *
 * Unlike audio and video there is no WebCodecs decoder for text: the consumer parses each cue's
 * payload directly (per {@link TextFormatSchema}) and renders it as an overlay.
 */
export const TextConfigSchema: z.ZodMiniType<TextConfig> = z
	.object({
		broadcast: z.optional(RelativeBroadcastSchema),
		track: z.optional(z.string()),
		start: z.optional(u53Schema),
		end: z.optional(u53Schema),
		timescale: z.optional(countSchema),

		format: TextFormatSchema,

		role: z._default(TextRoleSchema, "subtitle"),

		lang: z.optional(z.string()),

		label: z.optional(z.string()),

		channel: z.optional(z.string()),

		container: ContainerSchema,

		jitter: z.optional(
			z.pipe(
				u53Schema,
				z.transform((value) => (value === 0 ? undefined : value)),
			),
		),

		delay: z.optional(
			z.pipe(
				u53Schema,
				z.transform((value) => (value === 0 ? undefined : value)),
			),
		),
	} satisfies Shape<TextConfig>)
	.check(
		z.refine(
			(c) => c.end === undefined || c.start === undefined || c.end >= c.start,
			"rendition end precedes start",
		),
	);

/** Schema for the catalog text section: a map of rendition ID to rendition config. */
export const TextSchema: z.ZodMiniType<Text> = z.object({
	renditions: renditions(TextConfigSchema, "rendition", ENTRY_VERSION),
} satisfies Shape<Text>);

/** The catalog text section: renditions keyed by rendition ID. */
export type Text = {
	/**
	 * A map of rendition ID (its track name unless the rendition sets `track`) to rendition configuration.
	 * This is not an array so it will work with JSON Merge Patch.
	 */
	renditions: Record<string, TextConfig>;
};
/** Config for a single text rendition. */
export type TextConfig = {
	/**
	 * Optional reference to another broadcast that publishes this track, expressed relative to the
	 * broadcast that served this catalog (e.g. "../source"). If unset, the track lives in the same
	 * broadcast as the catalog.
	 */
	broadcast?: RelativeBroadcast | undefined;
	/**
	 * The track's name in its broadcast, when it differs from this entry's ID (its key in the
	 * catalog). Absent means the ID is the track name. Resolve it with `track`.
	 */
	track?: string | undefined;
	/** Inclusive presentation start in `timescale` units. */
	start?: U53 | undefined;
	/** Exclusive presentation end in `timescale` units. */
	end?: U53 | undefined;
	/** Presentation units per second, defaulting to 1000 (milliseconds). */
	timescale?: U53 | undefined;
	/** The cue serialization format: "vtt" | "ttml" | "utf8" | "transcript" | "cea608" | (unknown). */
	format: string;
	/** The accessibility role, defaulting to "subtitle". */
	role: TextRole;
	/** The BCP-47 language tag (e.g. "en", "es-419"), if known. */
	lang?: string | undefined;
	/** A human-readable label for a track picker, when `lang` alone is ambiguous. */
	label?: string | undefined;
	/**
	 * The in-band caption channel this rendition carries: "CC1" to "CC4" for "cea608" (later
	 * "SERVICE1" to "SERVICE63" for "cea708"). `label` is for display only. Unknown values are kept.
	 */
	channel?: string | undefined;
	/** The container format, used to decode the timestamp and frame the payload. */
	container: Container;
	/**
	 * The largest media span the publisher hands to the transport behind a cue's timestamp, with
	 * the same meaning as a video rendition's `jitter`. A cue written in timestamp order adds nothing.
	 */
	jitter?: U53 | undefined;
	/**
	 * How far this rendition's frames persistently trail what the broadcast's other renditions
	 * already wrote: the least any frame trails within a window of a second or more, and the
	 * largest of those windows, in whole milliseconds rounded up. A player holds `delay + jitter`
	 * for it and never subtracts one rendition's `delay` from another's. Absent on a rendition that
	 * trails nothing. It only ever grows over the life of a stream.
	 */
	delay?: U53 | undefined;
};
/** The accessibility role of a text track. */
export type TextRole = string;

const seconds = z.number().check(z.nonnegative());
const confidence = z.optional(z.number().check(z.gte(0), z.lte(1)));
const index = z.int().check(z.nonnegative());
const word = z
	.object({
		/** The word as spoken. */
		text: z.string(),
		/** When the word starts, in seconds on the source broadcast clock. */
		start: seconds,
		/** When the word ends, in seconds on the source broadcast clock; never before `start`. */
		end: seconds,
		/** Who spoke the word, a number local to this recognition session. */
		speaker: z.optional(index),
		/** The recognizer's confidence, from 0 to 1. */
		confidence,
	})
	.check(z.refine((w) => w.end >= w.start, "word ends before it starts"));

/** One JSON revision of an utterance's segment. */
export const TranscriptSchema: z.ZodMiniType<Transcript, Transcript> = z
	.object({
		id: index,
		final: z.boolean(),
		text: z.string(),
		start: seconds,
		end: seconds,
		lang: z.optional(z.string()),
		speaker: z.optional(index),
		words: z.optional(z.array(word)),
		entities: z.optional(
			z.array(
				z.object({
					label: z.string(),
					value: z.string(),
					words: z.object({
						start: index,
						end: index,
					}),
					confidence,
				}),
			),
		),
	} satisfies Shape<Transcript>)
	.check(
		z.refine((s) => s.end >= s.start, "segment ends before it starts"),
		z.refine(
			({ entities, words, final }) =>
				!entities ||
				(final &&
					words !== undefined &&
					entities.every((e) => e.words.start < e.words.end && e.words.end <= words.length)),
			"invalid transcript entity range",
		),
	);

/** The newest text and timing for a segment within one utterance. */
export type Transcript = {
	/** The segment this revision replaces, unique within the utterance. */
	id: number;
	/** Whether this is the segment's last revision. */
	final: boolean;
	/** The segment's text. */
	text: string;
	/** When the segment starts, in seconds on the source broadcast clock. The frame timestamp carries it too. */
	start: number;
	/** When the segment ends, in seconds on the source broadcast clock; never before `start`. */
	end: number;
	/** The BCP-47 language tag, if known. */
	lang?: string | undefined;
	/** Who spoke the segment, a number local to this recognition session. */
	speaker?: number | undefined;
	/** Per-word timings. */
	words?:
		| {
				/** The word as spoken. */
				text: string;
				/** When the word starts, in seconds on the source broadcast clock. */
				start: number;
				/** When the word ends, in seconds on the source broadcast clock; never before `start`. */
				end: number;
				/** Who spoke the word, a number local to this recognition session. */
				speaker?: number | undefined;
				/** The recognizer's confidence, from 0 to 1. */
				confidence?: number | undefined;
		  }[]
		| undefined;
	/** Labeled spans of `words`, only on a final segment that has them. */
	entities?:
		| {
				/** What kind of entity this is, such as `phrase`. */
				label: string;
				/** The entity's text. */
				value: string;
				/** Half-open range `[start, end)` of indices into the segment's `words`, not seconds. */
				words: {
					/** The first word's index. */
					start: number;
					/** The index after the last word. */
					end: number;
				};
				/** The recognizer's confidence, from 0 to 1. */
				confidence?: number | undefined;
		  }[]
		| undefined;
};
