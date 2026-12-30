import { Duration } from "@moq/clock";
import * as Json from "@moq/json";
import type * as Moq from "@moq/net";
import { Path } from "@moq/net";
import * as z from "zod/mini";
import type { Shape } from "../shape.ts";
import { type Audio, AudioSchema } from "./audio.ts";
import { type Binary, BinarySchema } from "./binary.ts";
import { type Echo, EchoSchema } from "./echo.ts";
import { TRACK } from "./format.ts";
import { type Include, IncludeSchema } from "./include.ts";
import { JsonSchema, type Json as JsonSection } from "./json.ts";
import type { RelativeBroadcast } from "./path.ts";
import { PRIORITY } from "./priority.ts";
import { countSchema, renditions, SKIPPED } from "./section.ts";
import { type Stats, StatsSchema } from "./stats.ts";
import { type Text, TextSchema } from "./text.ts";
import { type Thumbnail, ThumbnailSchema } from "./thumbnail.ts";
import { type Timeline, TimelineSchema } from "./timeline.ts";
import { track } from "./track.ts";
import { ENTRY_VERSION, UnsupportedVersion, VERSION, VersionSchema } from "./version.ts";
import { FramerateSchema, type Video, VideoSchema } from "./video.ts";

export { UnsupportedVersion, VERSION } from "./version.ts";

const PidSchema = z.number().check(z.int(), z.gte(1), z.lte(0x1ffe));

/** The track carrying a whole MPEG-2 transport stream as raw 188-byte packets. */
export const PassthroughTrackSchema: z.ZodMiniType<PassthroughTrack> = z.looseObject({
	track: z.string(),
	randomAccess: z._default(z.boolean(), false),
	pcrPid: z.optional(PidSchema),
} satisfies Shape<PassthroughTrack>);

/** A Hang MPEG-TS passthrough track and its pacing PID. */
export type PassthroughTrack = {
	[key: string]: unknown;
	/** The track name. */
	track: string;
	/**
	 * True while the PAT lists one program with at most one video stream and every group so far began
	 * at a `random_access_indicator`. It does not promise that tables, codec configuration, or a clock
	 * reference have arrived by a group's start.
	 */
	randomAccess: boolean;
	/** The PID whose PCR paces the multiplex, 1 to 8190; absent uses the first program's `PCR_PID`. */
	pcrPid?: number | undefined;
};

// Thrown rather than reported as an issue, so it surfaces as itself and before any section, which
// the newer draft may have reshaped.
const RootVersionSchema = VersionSchema.check(
	z.refine((version) => {
		if (Number.isInteger(version) && version > VERSION) throw new UnsupportedVersion(version);
		return true;
	}),
);

const BaseSchema = z
	.looseObject({
		// First, so it is checked before any section.
		version: z.optional(RootVersionSchema),
		video: z.optional(VideoSchema),
		audio: z.optional(AudioSchema),
		sync: z.optional(TimelineSchema),
		stats: z.optional(StatsSchema),
		echo: z.optional(EchoSchema),
		text: z.optional(TextSchema),
		thumbnail: z.optional(ThumbnailSchema),
		json: z.optional(JsonSchema),
		binary: z.optional(BinarySchema),
		include: z.optional(renditions(IncludeSchema, "include")),
		mpegts: z.optional(
			z.looseObject({
				passthrough: z.optional(PassthroughTrackSchema),
			}),
		),
	} satisfies Shape<Root>)
	.check(z.refine((root) => validMpegts(root), "invalid MPEG-TS metadata or conflicting track"));

/**
 * The root catalog: the base sections every hang broadcast carries.
 *
 * The media sections are `video`, `audio`, `text`, and `thumbnail`, alongside `sync`, the broadcast's timeline:
 * its `clock` (the one wall-clock mapping) and its join `interval`. `json` and `binary` list application data tracks that aren't media. A section is omitted
 * when it holds no tracks. `stats` names the publisher's media snapshot track, `echo`
 * solicits viewer feedback under a relative broadcast prefix, and `include` lists whole
 * broadcasts without opening them; each shares this catalog's PTS timeline and root settings.
 *
 * This is a *loose* object: unknown root sections pass through validation untouched, so an
 * application can add its own sections (e.g. `com.example.scte35`) without modifying hang. A base consumer
 * ignores the extra sections; an extended consumer validates them with its own schema,
 * built by {@link extend}. An application names its own sections with a
 * namespaced key (`com.example.telemetry`): every section defined here must have its shape when
 * present, or parsing refuses the whole catalog, the same as Rust. The `mpegts` section
 * (draft-lcurley-moq-mpegts) is an extension with a typed passthrough entry. Other MPEG-TS
 * metadata is checked for valid PIDs, SI keys, and carriage, then preserved unchanged.
 *
 * The root `version` is the oldest moq-hang draft that reads the catalog correctly, absent while
 * that is 3, and parsing throws {@link UnsupportedVersion} when it is above {@link VERSION}. Each
 * entry (rendition, data track, include) carries its own `version` the same way, and parsing skips
 * an entry whose `version` is above the section's supported version; {@link skipped} reports it. A publisher writes
 * the entry versions with {@link encode}.
 */
export const RootSchema: z.ZodMiniType<Root> = BaseSchema;

/**
 * {@link RootSchema} with an application's own root `sections` validated and typed, each by the
 * `zod/mini` schema under its key:
 *
 * ```ts
 * const Schema = Catalog.extend({ "com.example.scte35": z.optional(z.object({ spliceId: z.number() })) });
 * type Root = z.infer<typeof Schema>;
 * ```
 *
 * Every other root section still passes through untouched. A malformed section refuses the whole
 * catalog, so make one optional unless every broadcast carries it. Throws when a key names a section
 * hang defines.
 */
export function extend<S extends z.core.$ZodLooseShape>(
	sections: S,
): z.ZodMiniType<Root & z.output<z.ZodMiniObject<S>>> {
	return z.extend(BaseSchema, sections) as z.ZodMiniType<Root & z.output<z.ZodMiniObject<S>>>;
}

/** The root catalog object: the media sections, `sync`, the data track sections, plus any app extensions. */
export type Root = {
	[key: string]: unknown;
	/** The catalog format version; one newer than this build supports refuses the catalog. */
	version?: number | undefined;
	/** The video renditions. */
	video?: Video | undefined;
	/** The audio renditions. */
	audio?: Audio | undefined;
	/** The broadcast's timeline, omitted when it holds nothing. */
	sync?: Timeline | undefined;
	/** The broadcast's stats track. */
	stats?: Stats | undefined;
	/**
	 * Where viewers may publish feedback to the broadcast.
	 *
	 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
	 */
	echo?: Echo | undefined;
	/** The caption and subtitle renditions. */
	text?: Text | undefined;
	/** Still images for a preview without subscribing to video. */
	thumbnail?: Thumbnail | undefined;
	/** JSON data tracks. */
	json?: JsonSection | undefined;
	/** Opaque binary data tracks. */
	binary?: Binary | undefined;
	/** Whole broadcasts listed alongside this one, keyed by ID, such as transcoded renditions of the source. */
	include?: Record<string, Include> | undefined;
	/** The MPEG-TS extension section. */
	mpegts?:
		| {
				[key: string]: unknown;
				/** The track carrying the whole transport stream unmodified. */
				passthrough?: PassthroughTrack | undefined;
		  }
		| undefined;
};

// Validate the extension without replacing its opaque metadata on a round trip.
const SiPid = z.string().check(
	z.regex(/^[1-9][0-9]{0,3}$/),
	z.refine((key) => Number(key) <= 8190),
);
const TableId = z.string().check(
	z.regex(/^(0|[1-9][0-9]{0,2})$/),
	z.refine((key) => Number(key) <= 255),
);
// z.record skips an own "__proto__" key. Inspect every JSON member, as for rendition IDs.
const MapSchema = z.custom<Record<string, unknown>>(
	(value) => typeof value === "object" && value !== null && !Array.isArray(value),
);
const Metadata = z.object({
	passthrough: z.optional(PassthroughTrackSchema),
	program: z.optional(z.object({ pmtPid: PidSchema })),
	tracks: z.optional(MapSchema),
	si: z.optional(MapSchema),
});
const StreamType = z.number().check(z.int(), z.gte(0), z.lte(255));
const Stream = z.object({
	pid: PidSchema,
	verbatim: z.optional(z.object({ streamType: StreamType, framing: z.literal("section") })),
	pesPacket: z.optional(z.object({ streamType: StreamType })),
});
const Table = z.object({ track: z.string() });
// Published catalogs before table IDs carried inline sections.
const Inline = z.strictObject({ sections: z.array(z.string()), interval: z.optional(z.number()) });

function validMpegts(root: Root, base?: Moq.Path.Valid): boolean {
	if (!root.mpegts) return true;
	const metadata = Metadata.safeParse(root.mpegts);
	if (!metadata.success) return false;
	const { tracks, si, passthrough } = metadata.data;
	for (const [pid, tables] of Object.entries(si ?? {})) {
		const map = MapSchema.safeParse(tables);
		if (!SiPid.safeParse(pid).success || !map.success) return false;
		if (Object.hasOwn(map.data, "sections")) {
			if (!Inline.safeParse(tables).success) return false;
			continue;
		}
		for (const [key, value] of Object.entries(map.data)) {
			const entry = Table.safeParse(value);
			if (!TableId.safeParse(key).success || !entry.success || entry.data.track === passthrough?.track)
				return false;
		}
	}
	const undecoded = new Set<string>();
	for (const [name, value] of Object.entries(tracks ?? {})) {
		const entry = Stream.safeParse(value);
		if (!entry.success || name === passthrough?.track) return false;
		const { verbatim, pesPacket } = entry.data;
		if (verbatim && pesPacket) return false;
		if (verbatim || pesPacket) undecoded.add(name);
	}
	if (!undecoded.size && !passthrough) return true;
	for (const section of [root.video, root.audio, root.text]) {
		for (const [id, config] of Object.entries(section?.renditions ?? {})) {
			// Export indexes both media and undecoded streams by ID.
			if (undecoded.has(id)) return false;
			if (config.broadcast && (base === undefined || Path.tryResolve(base, config.broadcast) !== base)) continue;
			const name = track(config, id);
			if (name === passthrough?.track || undecoded.has(name)) return false;
		}
	}
	return true;
}

/** The catalog entries a reader skipped because a newer moq-hang draft defines them. */
export interface Skipped {
	/** The draft a reader needs to read every skipped entry. */
	version: number;
	/** Skipped video renditions, mapping each ID to its `version`. */
	video: Record<string, number>;
	/** Skipped audio renditions. */
	audio: Record<string, number>;
	/** Skipped text renditions. */
	text: Record<string, number>;
	/** Skipped still image renditions. */
	thumbnail: Record<string, number>;
	/** Skipped JSON tracks. */
	json: Record<string, number>;
	/** Skipped binary tracks. */
	binary: Record<string, number>;
	/** Skipped includes. */
	include: Record<string, number>;
}

/**
 * The entries parsing `root` skipped because a newer moq-hang draft defines them, or undefined if
 * it read them all. The rest of the catalog reads as if they were absent, so a player plays what
 * it can and may tell its user to upgrade for the rest.
 *
 * Reads what {@link RootSchema} recorded on each parsed map, so pass the parsed value itself, not
 * a copy. Mirrors Rust's `Catalog::skipped`.
 */
export function skipped(root: Root): Skipped | undefined {
	const of = (map: object | undefined) => (map && SKIPPED.get(map)) ?? {};
	const sections = {
		video: of(root.video?.renditions),
		audio: of(root.audio?.renditions),
		text: of(root.text?.renditions),
		thumbnail: of(root.thumbnail?.renditions),
		json: of(root.json?.tracks),
		binary: of(root.binary?.tracks),
		include: of(root.include),
	};
	const versions = Object.values(sections).flatMap((section) => Object.values(section));
	if (versions.length === 0) return undefined;
	return { version: Math.max(...versions), ...sections };
}

/**
 * The oldest moq-hang draft that reads an entry correctly given its ID, or undefined while that is
 * 3. Only a field an older reader would misread raises it; one it would merely ignore does not.
 */
function entryVersion(id: string, entry: { track?: string; start?: number; end?: number }): number | undefined {
	if (entry.start !== undefined || entry.end !== undefined) return ENTRY_VERSION;
	// moq-hang-04: a reader that ignores `track` subscribes to the ID, a different track.
	return trackEntryVersion(id, entry);
}

function trackEntryVersion(id: string, entry: { track?: string }): number | undefined {
	return track(entry, id) !== id ? 4 : undefined;
}

/** Rewrite a map's entries with their computed `version` first, dropping any they carried. */
function versioned<T extends object>(
	entries: Record<string, T>,
	version: (id: string, entry: T) => number | undefined,
	windowed = false,
): Record<string, T> {
	return Object.fromEntries(
		Object.entries(entries).map(([id, entry]) => {
			const { version: _, ...rest } = entry as T & { version?: unknown };
			if (windowed) {
				const timescale = (rest as { timescale?: unknown }).timescale;
				if (timescale === undefined || timescale === 1000) delete (rest as Record<string, unknown>).timescale;
			}
			const computed = version(id, entry);
			return [id, computed === undefined ? rest : { version: computed, ...rest }];
		}),
	) as Record<string, T>;
}

/**
 * Write each unknown `container` and `projection` back as the object it was parsed from, not the
 * `{ kind: "unknown", raw }` wrapper, so a republisher passes a future kind through unchanged.
 */
function unwrapped<T extends { container?: Unwrappable; projection?: Unwrappable }>(
	entries: Record<string, T>,
): Record<string, T> {
	const raw = (field: Unwrappable) => (field.kind === "unknown" ? field.raw : field);
	return Object.fromEntries(
		Object.entries(entries).map(([id, entry]) => {
			const out: Record<string, unknown> = { ...entry };
			if (entry.container) out.container = raw(entry.container);
			if (entry.projection) out.projection = raw(entry.projection);
			return [id, out];
		}),
	) as Record<string, T>;
}

type Unwrappable = { kind: string; raw?: unknown };

/** A catalog update used one rendition ID for both a video and an audio rendition. */
export class DuplicateRendition extends Error {
	/** The rendition ID used for both video and audio. */
	readonly id: string;

	constructor(id: string) {
		super(`catalog rendition ID is both video and audio: ${id}`);
		this.name = "DuplicateRendition";
		this.id = id;
	}
}

/** The most JSON a catalog may take, in UTF-8 bytes. */
const MAX_BYTES = 1024 * 1024;

/** The most renditions a catalog may list across `video`, `audio`, `text`, and `thumbnail`. */
const MAX_RENDITIONS = 256;

/** The most includes a catalog may list, since a reader may open a catalog for each. */
const MAX_INCLUDES = 256;

/** A catalog's JSON is over the most bytes any reader accepts. */
export class TooLarge extends Error {
	/** The most bytes a catalog may take. */
	readonly limit: number;

	constructor(limit: number) {
		super(`catalog JSON exceeds ${limit} bytes`);
		this.name = "TooLarge";
		this.limit = limit;
	}
}

/**
 * A catalog lists more video, audio, text, and thumbnail renditions than any reader accepts.
 *
 * Includes are counted separately ({@link TooManyIncludes}), since each names a catalog of its own.
 */
export class TooManyRenditions extends Error {
	/** The most renditions a catalog may list. */
	readonly limit: number;

	constructor(limit: number) {
		super(`catalog lists more than ${limit} renditions`);
		this.name = "TooManyRenditions";
		this.limit = limit;
	}
}

/** A catalog lists more includes than any reader accepts. */
export class TooManyIncludes extends Error {
	/** The most includes a catalog may list. */
	readonly limit: number;

	constructor(limit: number) {
		super(`catalog lists more than ${limit} includes`);
		this.name = "TooManyIncludes";
		this.limit = limit;
	}
}

/**
 * How `Json.Snapshot.Consumer` reads a catalog track: one snapshot per group, refused before it is
 * parsed when over the size limit.
 *
 * @internal
 */
export const SNAPSHOT = {
	schema: RootSchema,
	subscription: { ranges: [{ start: { live: { min: null } }, priority: PRIORITY.catalog }] },
	snapshotOnly: true,
	check: (frame: Uint8Array) => {
		if (frame.byteLength > MAX_BYTES) throw new TooLarge(MAX_BYTES);
	},
} satisfies Omit<Json.Snapshot.Consumer.Config<Root>, "track">;

/** Refuse more than 256 renditions or 256 includes, conflicting rendition IDs, or conflicting MPEG-TS track metadata. */
export function checkRenditions(root: Root): Root {
	const sections = [root.video, root.audio, root.text, root.thumbnail];
	const count = sections.reduce((sum, section) => sum + Object.keys(section?.renditions ?? {}).length, 0);
	if (count > MAX_RENDITIONS) throw new TooManyRenditions(MAX_RENDITIONS);
	if (Object.keys(root.include ?? {}).length > MAX_INCLUDES) throw new TooManyIncludes(MAX_INCLUDES);
	const audio = root.audio?.renditions ?? {};
	const duplicate = Object.keys(root.video?.renditions ?? {}).find((id) => Object.hasOwn(audio, id));
	if (duplicate !== undefined) throw new DuplicateRendition(duplicate);
	if (!validMpegts(root)) throw new Error("invalid MPEG-TS metadata or conflicting track");
	return root;
}

/**
 * The catalog as a publisher writes it: refused as every reader refuses it, with each entry's
 * `version` computed rather than carried, so an edit can't claim less than an entry uses, and an
 * empty `sync` left off the wire. No moq-hang-04 field reshapes the root, so the root `version` is
 * never written.
 *
 * Takes the parsed catalog, never this function's own output: an unknown container or projection
 * is written as its original object, which no longer reads as the parsed wrapper.
 *
 * Publish each result as its own group: a reader takes one snapshot per group, so a
 * `Json.Snapshot.Producer` serving a catalog needs `deltas: false`.
 *
 * Throws {@link TooManyRenditions} over 256 renditions, {@link TooManyIncludes} over 256 includes, {@link TooLarge} over 1 MiB of JSON,
 * {@link DuplicateRendition} for conflicting IDs, an error for invalid MPEG-TS metadata, or a schema error for malformed entries, including invalid frame rates.
 */
export function encode(root: Root): Root {
	checkRenditions(root);
	const value = { ...root };
	delete value.version;
	if (value.sync && value.sync.clock === undefined && value.sync.interval === undefined) delete value.sync;
	if (value.video) {
		const renditions = versioned(unwrapped(value.video.renditions), entryVersion, true);
		for (const config of Object.values(renditions)) {
			FramerateSchema.parse(config.framerate);
			if (config.framerate === 0) delete config.framerate;
		}
		value.video = { ...value.video, renditions };
	}
	if (value.audio)
		value.audio = { ...value.audio, renditions: versioned(unwrapped(value.audio.renditions), entryVersion, true) };
	if (value.text)
		value.text = { ...value.text, renditions: versioned(unwrapped(value.text.renditions), entryVersion, true) };
	if (value.thumbnail) {
		const renditions = versioned(value.thumbnail.renditions, (id, entry) => {
			// A hand-built u53 can be zero or wider than a pixel dimension.
			countSchema.parse(entry.width);
			countSchema.parse(entry.height);
			return trackEntryVersion(id, entry);
		});
		if (Object.keys(renditions).length) value.thumbnail = { ...value.thumbnail, renditions };
		else delete value.thumbnail;
	}
	if (value.json) value.json = { ...value.json, tracks: versioned(value.json.tracks, entryVersion, true) };
	if (value.binary) value.binary = { ...value.binary, tracks: versioned(value.binary.tracks, entryVersion, true) };
	if (value.include) value.include = versioned(value.include, () => undefined);
	// Check what the reader sees after recomputing versions. Returning the parsed copy
	// would wrap unknown kinds again and strip extension fields.
	RootSchema.parse(value);
	if (new TextEncoder().encode(JSON.stringify(value)).byteLength > MAX_BYTES) throw new TooLarge(MAX_BYTES);
	return value;
}

/** A catalog or composition update carried a `broadcast` reference that walks above its reader's root. */
export class EscapingBroadcast extends Error {
	/** The offending reference, normalized. */
	readonly broadcast: RelativeBroadcast;

	constructor(broadcast: RelativeBroadcast) {
		super(`broadcast reference escapes the root or exceeds the path limits: ${broadcast}`);
		this.name = "EscapingBroadcast";
		this.broadcast = broadcast;
	}
}

/** Refuse an update with a `broadcast` reference that walks above the root from `base` or resolves past the path limits. */
export function checkResolvable(root: Root, base: Moq.Path.Valid): Root {
	// Every section carrying a `broadcast` reference must be listed here; one left out
	// silently exempts its tracks from the check.
	const sections = [
		root.video?.renditions,
		root.audio?.renditions,
		root.text?.renditions,
		root.thumbnail?.renditions,
		root.json?.tracks,
		root.binary?.tracks,
		root.include,
	];
	for (const section of sections) {
		for (const { broadcast } of Object.values(section ?? {})) {
			if (broadcast && Path.tryResolve(base, broadcast) === undefined) throw new EscapingBroadcast(broadcast);
		}
	}
	if (!validMpegts(root, base)) throw new Error("invalid MPEG-TS metadata or conflicting track");
	if (root.echo && Path.tryResolve(base, root.echo.path) === undefined) throw new EscapingBroadcast(root.echo.path);
	return root;
}

/** Options for {@link watch}. */
export type WatchConfig = {
	/** The caller's playout delay behind the live edge; omitted reads only the newest catalog. */
	delay?: Duration;
};

/**
 * Subscribe to a broadcast's catalog and iterate validated root updates, each with its timestamp.
 *
 * An update takes effect at `at` on the broadcast's media timeline, so a caller holds one it reads
 * before its media reaches `at`, and applies one read late, or the first it reads, at once. On a
 * scale-less catalog track `at` is a group key with no time, so the update applies on arrival.
 *
 * Without a `delay`, it reads only the newest catalog, for a caller that applies each on arrival. A
 * caller that holds updates passes its playout delay and reads, in order, every update it may still
 * need: it starts at the updates within `delay` of the live edge, and reads every one that lands from
 * then on.
 *
 * Throws {@link UnsupportedVersion}, {@link TooLarge}, {@link TooManyRenditions}, {@link TooManyIncludes},
 * {@link DuplicateRendition}, or
 * {@link EscapingBroadcast} on an update that fails validation. Invalid MPEG-TS metadata also throws. `broadcast` references are checked against the handle's `path` and
 * yielded unresolved.
 */
export async function* watch(broadcast: Moq.Broadcast.Consumer, config?: WatchConfig): AsyncIterable<Moq.Timed<Root>> {
	const delay = config?.delay ?? Duration.ZERO;
	const holds = !delay.isZero();
	const consumer = new Json.Snapshot.Consumer<Root>({
		...SNAPSHOT,
		track: broadcast.track(TRACK),
		delay,
	});
	try {
		for (;;) {
			const next = await (holds ? consumer.next() : consumer.latest());
			if (!next) return;
			yield { value: checkResolvable(checkRenditions(next.value), broadcast.path), at: next.at };
		}
	} finally {
		consumer.close();
	}
}
