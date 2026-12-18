import * as z from "zod/mini";
import { ContainerSchema } from "./container.ts";
import { u53Schema } from "./integers.ts";
import { RelativeBroadcastSchema } from "./path.ts";
import { renditions } from "./section.ts";

/**
 * The cue serialization format of a text track, mirroring the Rust `TextFormat`.
 *
 * Known values are `"vtt"` (WebVTT), `"ttml"` (one complete TTML/IMSC1 document per frame, clipped
 * to the frame, whose `body` begins at the frame timestamp), `"utf8"` (raw text), `"transcript"` (a JSON segment
 * revision), and `"cea608"` (raw CEA-608 byte pairs for the one caption channel the rendition's `channel` names).
 * Any other string is an unrecognized format the consumer should ignore. The frame timestamp always carries
 * the cue's start time, so a relay never parses the payload.
 */
export const TextFormatSchema = z.string();

/**
 * The accessibility role of a text track, mirroring the Rust `TextRole`.
 *
 * Known values are `"subtitle"` (dialogue only) and `"caption"` (all audio, i.e. SDH). It is a
 * plain string rather than an enum because the vocabulary is borrowed from
 * [draft-ietf-moq-msf](https://datatracker.ietf.org/doc/draft-ietf-moq-msf/) and is expected to
 * grow: an unrecognized role must leave the rendition listed (and republishable verbatim), not
 * drop the catalog's captions. Treat anything else as `"subtitle"`.
 */
export const TextRoleSchema = z.string();

/**
 * Schema for a single text (caption/subtitle) rendition.
 *
 * Unlike audio and video there is no WebCodecs decoder for text: the consumer parses each cue's
 * payload directly (per {@link TextFormatSchema}) and renders it as an overlay.
 */
export const TextConfigSchema = z.object({
	/**
	 * Optional reference to another broadcast that publishes this track, expressed relative to the
	 * broadcast that served this catalog (e.g. "../source"). If unset, the track lives in the same
	 * broadcast as the catalog.
	 */
	broadcast: z.optional(RelativeBroadcastSchema),
	/**
	 * The track's name in its broadcast, when it differs from this entry's ID (its key in the
	 * catalog). Absent means the ID is the track name. Resolve it with `track`.
	 */
	track: z.optional(z.string()),

	/** The cue serialization format: "vtt" | "ttml" | "utf8" | "transcript" | "cea608" | (unknown). */
	format: TextFormatSchema,

	/** The accessibility role, defaulting to "subtitle". */
	role: z._default(TextRoleSchema, "subtitle"),

	/** The BCP-47 language tag (e.g. "en", "es-419"), if known. */
	lang: z.optional(z.string()),

	/** A human-readable label for a track picker, when `lang` alone is ambiguous. */
	label: z.optional(z.string()),

	/**
	 * The in-band caption channel this rendition carries: "CC1" to "CC4" for "cea608" (later
	 * "SERVICE1" to "SERVICE63" for "cea708"). `label` is for display only. Unknown values are kept.
	 */
	channel: z.optional(z.string()),

	/** The container format, used to decode the timestamp and frame the payload. */
	container: ContainerSchema,

	/**
	 * The largest media span the publisher hands to the transport behind a cue's timestamp, with
	 * the same meaning as a video rendition's `jitter`. A cue written in timestamp order adds nothing.
	 */
	jitter: z.optional(
		z.pipe(
			u53Schema,
			z.transform((value) => (value === 0 ? undefined : value)),
		),
	),

	/**
	 * How far this rendition's frames persistently trail what the broadcast's other renditions
	 * already wrote: the least any frame trails within a window of a second or more, and the
	 * largest of those windows, in whole milliseconds rounded up. A player holds `delay + jitter`
	 * for it and never subtracts one rendition's `delay` from another's. Absent on a rendition that
	 * trails nothing. It only ever grows over the life of a stream.
	 */
	delay: z.optional(
		z.pipe(
			u53Schema,
			z.transform((value) => (value === 0 ? undefined : value)),
		),
	),
});

/** Schema for the catalog text section: a map of rendition ID to rendition config. */
export const TextSchema = z.object({
	/**
	 * A map of rendition ID (its track name unless the rendition sets `track`) to rendition configuration.
	 * This is not an array so it will work with JSON Merge Patch.
	 */
	renditions: renditions(TextConfigSchema),
});

/** The catalog text section: renditions keyed by rendition ID. */
export type Text = z.infer<typeof TextSchema>;
/** Config for a single text rendition. */
export type TextConfig = z.infer<typeof TextConfigSchema>;
/** The accessibility role of a text track. */
export type TextRole = z.infer<typeof TextRoleSchema>;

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
export const TranscriptSchema = z
	.object({
		/** The segment this revision replaces, unique within the utterance. */
		id: index,
		/** Whether this is the segment's last revision. */
		final: z.boolean(),
		/** The segment's text. */
		text: z.string(),
		/** When the segment starts, in seconds on the source broadcast clock. The frame timestamp carries it too. */
		start: seconds,
		/** When the segment ends, in seconds on the source broadcast clock; never before `start`. */
		end: seconds,
		/** The BCP-47 language tag, if known. */
		lang: z.optional(z.string()),
		/** Who spoke the segment, a number local to this recognition session. */
		speaker: z.optional(index),
		/** Per-word timings. */
		words: z.optional(z.array(word)),
		/** Labeled spans of `words`, only on a final segment that has them. */
		entities: z.optional(
			z.array(
				z.object({
					/** What kind of entity this is, such as `phrase`. */
					label: z.string(),
					/** The entity's text. */
					value: z.string(),
					/** Half-open range `[start, end)` of indices into the segment's `words`, not seconds. */
					words: z.object({
						/** The first word's index. */
						start: index,
						/** The index after the last word. */
						end: index,
					}),
					/** The recognizer's confidence, from 0 to 1. */
					confidence,
				}),
			),
		),
	})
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
export type Transcript = z.infer<typeof TranscriptSchema>;
