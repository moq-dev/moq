import * as Json from "@moq/json";
import type * as Moq from "@moq/net";
import * as z from "zod/mini";

/**
 * A field schema for every named member of `T`. An object literal that `satisfies Shape<T>` declares
 * exactly the members its hand-written type does, so the two can't drift: an annotation alone would
 * accept an optional member the schema silently drops.
 */
type Shape<T> = { [K in keyof T as string extends K ? never : K]-?: z.ZodMiniType<T[K]> };

/** Zod schema for a track's wire packaging. Accepts known values or any future string. */
export const PackagingSchema: z.ZodMiniType<Packaging, Packaging> = z.union([
	z.enum(["loc", "cmaf", "legacy", "mediatimeline", "eventtimeline", "raw", "cts", "mpeg2ts"]),
	z.string(),
]);

/** How a track's frames are packaged on the wire (e.g. "loc" or "cmaf"). */
export type Packaging = string;

/** Zod schema for a track's role. Accepts known values or any future string. */
export const RoleSchema: z.ZodMiniType<Role, Role> = z.union([
	z.enum(["video", "audio", "audiodescription", "caption", "subtitle", "signlanguage"]),
	z.string(),
]);

/** The semantic role a track plays in the presentation (e.g. "video", "audio", "caption"). */
export type Role = string;

// Shared track fields. This is the version-agnostic shape callers see: init data
// is exposed inline via `initData`, regardless of how it was carried on the wire.
const trackShape = {
	name: z.string(),
	namespace: z.optional(z.string()),
	packaging: PackagingSchema,
	mpeg2tsMode: z.optional(z.string()),
	mpeg2tsPacketSize: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xffff))),
	mpeg2tsProgramNumber: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xffff))),
	mpeg2tsPcrPid: z.optional(z.number().check(z.int(), z.gte(1), z.lte(0x1ffe))),
	mpeg2tsRandomAccess: z.optional(z.boolean()),
	mpeg2tsMuxRate: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER))),
	isLive: z.optional(z.boolean()),
	role: z.optional(RoleSchema),
	label: z.optional(z.string()),
	lang: z.optional(z.string()),
	codec: z.optional(z.string()),
	width: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xffff_ffff))),
	height: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xffff_ffff))),
	framerate: z.optional(z.number().check(z.refine(Number.isFinite), z.gt(0))),
	samplerate: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xffff_ffff))),
	channelConfig: z.optional(z.string()),
	bitrate: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER))),
	initData: z.optional(z.string()),
	renderGroup: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xffff_ffff))),
	altGroup: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xffff_ffff))),
	maxGrpSapStartingType: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xff))),
	maxObjSapStartingType: z.optional(z.number().check(z.int(), z.nonnegative(), z.lte(0xff))),
	jitter: z.optional(z.number().check(z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER))),
	delay: z.optional(z.number().check(z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER))),
	maxGroupDuration: z.optional(z.number().check(z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER))),
} satisfies Shape<Track>;

/** Zod schema describing a single track entry in an MSF catalog. */
export const TrackSchema: z.ZodMiniType<Track, Track> = z.object(trackShape);

/** A single track in an MSF catalog, including its codec and media properties. */
export type Track = {
	/** The track name, unique and case-sensitive. */
	name: string;
	/** The track's absolute namespace; absent inherits the catalog's namespace. */
	namespace?: string | undefined;
	/** How the track's objects are packaged on the wire. */
	packaging: Packaging;
	/** MPEG-2 TS carriage mode. */
	mpeg2tsMode?: string | undefined;
	/** MPEG-2 TS source packet size in bytes. */
	mpeg2tsPacketSize?: number | undefined;
	/** MPEG-2 TS program number, or the reference program of a multiplex. */
	mpeg2tsProgramNumber?: number | undefined;
	/** PID carrying the reference program clock. */
	mpeg2tsPcrPid?: number | undefined;
	/** Whether every group's first object contains a random access point. */
	mpeg2tsRandomAccess?: boolean | undefined;
	/** MPEG-2 TS stuffing target in bits per second, for derived tracks. */
	mpeg2tsMuxRate?: number | undefined;
	/**
	 * Whether the track is live. draft-00 marks it required but omits it on mediatimeline and
	 * eventtimeline tracks, so its absence is accepted rather than refusing the whole catalog.
	 */
	isLive?: boolean | undefined;
	/** The content role the track plays. */
	role?: Role | undefined;
	/** A human-readable label for the track. */
	label?: string | undefined;
	/** The BCP-47 language tag of the track. */
	lang?: string | undefined;
	/** The WebCodecs codec string. */
	codec?: string | undefined;
	/** The video frame width in pixels. */
	width?: number | undefined;
	/** The video frame height in pixels. */
	height?: number | undefined;
	/** The video frame rate, in frames per second. */
	framerate?: number | undefined;
	/** The audio sample rate in Hz. */
	samplerate?: number | undefined;
	/** The audio channel configuration. */
	channelConfig?: string | undefined;
	/** The bitrate in bits per second. */
	bitrate?: number | undefined;
	/** Resolved base64 initialization data (draft-01's initRef indirection is resolved away). */
	initData?: string | undefined;
	/** Tracks sharing a render group play together, synchronized. */
	renderGroup?: number | undefined;
	/** Tracks sharing an alternate group are alternatives to switch between, such as qualities. */
	altGroup?: number | undefined;
	/** The highest SAP type any group starts with (CMSF 3.5.2); 1 means every group starts with a closed-GOP IDR. */
	maxGrpSapStartingType?: number | undefined;
	/** The highest SAP type any object starts with (CMSF 3.5.2); 1 means every object starts with a closed-GOP IDR. */
	maxObjSapStartingType?: number | undefined;
	/**
	 * Non-standard: maximum delay (ms) between consecutive frames on this track.
	 * The player's buffer must be at least this large to avoid underruns.
	 * Mirrors the `jitter` field in the hang catalog.
	 */
	jitter?: number | undefined;
	/**
	 * Non-standard: how far this rendition trails the broadcast's earliest, in milliseconds.
	 * Mirrors hang `delay`. A player holds `delay + jitter` and does not subtract across renditions.
	 * A rendition cannot trail the earliest by a negative amount, so that is malformed.
	 */
	delay?: number | undefined;
	/** The longest any group of this track lasts, in milliseconds (draft-ietf-moq-msf-02 §5.2.26). */
	maxGroupDuration?: number | undefined;
};

/** The default MSF catalog track name. */
export const DEFAULT_NAME = "catalog";

const metadata = {
	generatedAt: z.optional(z.int().check(z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER))),
	isComplete: z.optional(z.boolean()),
};

/** Zod schema for the top-level MSF catalog: a version-agnostic snapshot of tracks. */
export const CatalogSchema: z.ZodMiniType<Catalog, Catalog> = z.object({
	...metadata,
	tracks: z.array(TrackSchema),
	ext: z.optional(
		z.pipe(
			// A record parser drops `__proto__`; every own extension member is application data.
			// Only plain objects qualify, as with a record: a `Map` or class instance has no
			// own members to copy, so accepting one would silently empty the extension. A plain
			// object's prototype is null or some realm's `Object.prototype`, recognized by shape
			// rather than identity so an object parsed in another realm (an iframe, `vm`) passes.
			z.custom<Record<string, unknown>>((value) => {
				if (typeof value !== "object" || value === null) return false;
				const proto = Object.getPrototypeOf(value);
				return (
					proto === null || (Object.getPrototypeOf(proto) === null && Object.hasOwn(proto, "isPrototypeOf"))
				);
			}),
			z.transform((value) => Object.assign(Object.create(null), value) as Record<string, unknown>),
		),
	),
} satisfies Shape<Catalog>);

/** The MSF catalog: a snapshot of the available tracks. */
export type Catalog = {
	/** When the catalog was generated, in Unix epoch milliseconds. */
	generatedAt?: number | undefined;
	/** Whether the broadcast has finished and no more tracks will appear. */
	isComplete?: boolean | undefined;
	/** The broadcast's tracks. */
	tracks: Track[];
	/**
	 * The application extension: root members beyond the ones MSF defines, kept
	 * verbatim. An extension adds a section here, e.g. the `mpegts` section of
	 * draft-lcurley-moq-mpegts. Mirrors `Catalog::ext` in `moq-msf`, which is typed;
	 * here it stays an untyped map, so members this build has never seen survive a
	 * decode/encode round trip unchanged.
	 */
	ext?: Record<string, unknown> | undefined;
};

/** Root member names MSF itself defines, which an extension section must not reuse. */
const RESERVED_ROOT = ["version", "generatedAt", "isComplete", "tracks", "initDataList"];

/** The newest MSF draft version string this package emits on the wire. */
export const VERSION = "draft-01";

// --- Wire representation (internal) -----------------------------------------
//
// The wire format hides two things from callers: the catalog `version` (number
// in draft-00, "draft-XX" string in draft-01) and init data, which draft-01
// moved out of the track into a root `initDataList` referenced by `initRef`.

const InitDataSchema = z.object({
	id: z.string(),
	type: z.string(),
	data: z.string(),
});

const WireTrackSchema = z.object({
	...trackShape,
	initRef: z.optional(z.string()),
});

const WireCatalogSchema = z.object({
	...metadata,
	// draft-00 used the number 1; draft-01 uses a "draft-XX" string. Accept both.
	version: z.union([z.literal(1), z.string()]),
	tracks: z.optional(z.array(WireTrackSchema)),
	initDataList: z.optional(z.array(InitDataSchema)),
});

/** The most serialized catalog bytes, as for a hang catalog. */
const MAX_BYTES = 1024 * 1024;

/**
 * The most renditions, as for a hang catalog: the tracks with a role, less any MPEG-TS multiplex,
 * which carries the others rather than adding one.
 */
const MAX_RENDITIONS = 256;

/** The most initData bytes summed across resolved tracks, which may share one entry. */
const MAX_INIT_BYTES = 32 * 1024 * 1024;

function checkRenditions(tracks: { role?: string; packaging: string }[]): void {
	const count = tracks.filter((track) => track.role !== undefined && track.packaging !== "mpeg2ts").length;
	if (count > MAX_RENDITIONS) throw new Error(`MSF catalog lists more than ${MAX_RENDITIONS} renditions`);
}

// The bytes `TextEncoder` writes for `value`, counted like Rust's `str::len` without allocating.
function utf8Length(value: string): number {
	let bytes = 0;
	for (let i = 0; i < value.length; i++) {
		const unit = value.charCodeAt(i);
		if (unit < 0x80) bytes += 1;
		else if (unit < 0x800) bytes += 2;
		else if (unit >= 0xd800 && unit < 0xdc00 && (value.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
			// A surrogate pair: one four-byte character.
			bytes += 4;
			i++;
		} else {
			// The rest of the BMP, and a lone surrogate, which `TextEncoder` writes as U+FFFD.
			bytes += 3;
		}
	}
	return bytes;
}

/**
 * Serialize a catalog to its JSON wire representation (draft-01).
 * Throws if the catalog fails `CatalogSchema` or exceeds a limit `decode` enforces.
 */
export function encode(catalog: Catalog): Uint8Array {
	// Refuse what `decode` would reject, so a publisher fails here instead of its subscribers.
	CatalogSchema.parse(catalog);
	checkRenditions(catalog.tracks);

	// Hoist inline init payloads into a shared, deduplicated initDataList and
	// reference each from its track via initRef (the draft-01 wire shape).
	const initDataList: z.infer<typeof InitDataSchema>[] = [];
	// payload -> its entry and UTF-8 size, measured once however many tracks share it.
	const entries = new Map<string, { id: string; bytes: number }>();
	let resolved = 0;

	const tracks = catalog.tracks.map((track) => {
		const { initData, ...rest } = track;
		const wireTrack = { ...rest, isLive: rest.isLive ?? false };
		// Round up so the advertised upper bound still covers the longest group.
		if (wireTrack.maxGroupDuration !== undefined) {
			wireTrack.maxGroupDuration = Math.ceil(wireTrack.maxGroupDuration);
		}
		if (initData === undefined) return wireTrack;

		let entry = entries.get(initData);
		if (entry === undefined) {
			entry = { id: `init${initDataList.length}`, bytes: utf8Length(initData) };
			initDataList.push({ id: entry.id, type: "inline", data: initData });
			entries.set(initData, entry);
		}
		resolved += entry.bytes;
		return { ...wireTrack, initRef: entry.id };
	});
	if (resolved > MAX_INIT_BYTES) {
		throw new Error(`MSF catalog exceeds ${MAX_INIT_BYTES} resolved initData bytes`);
	}

	// Null prototype: a `__proto__` member of the extension must land as an own property.
	// Assigning it to an ordinary object would invoke the prototype setter instead, dropping
	// the member from the encoded catalog.
	const wire: Record<string, unknown> = Object.assign(Object.create(null), {
		version: VERSION,
		tracks,
		generatedAt: catalog.generatedAt,
		isComplete: catalog.isComplete,
	});
	if (initDataList.length > 0) wire.initDataList = initDataList;

	// Extension members are written flat, so one named after a field MSF defines would
	// emit a duplicate key and lose one of the two on re-parse. Refuse instead. The Rust
	// side needs no such check: there the extension is a struct, not a map.
	for (const [name, value] of Object.entries(catalog.ext ?? {})) {
		if (RESERVED_ROOT.includes(name)) {
			throw new Error(`MSF catalog section "${name}" collides with a reserved root field`);
		}
		wire[name] = value;
	}

	const raw = new TextEncoder().encode(JSON.stringify(wire));
	if (raw.byteLength > MAX_BYTES) {
		throw new Error(`MSF catalog exceeds ${MAX_BYTES} serialized bytes`);
	}
	return raw;
}

/**
 * Parse and validate a catalog from its JSON wire representation.
 * Throws if invalid, over 1 MiB or 256 renditions, or resolving to over 32 MiB of initData summed
 * across tracks.
 */
export function decode(raw: Uint8Array): Catalog {
	// A catalog is peer input: refuse an oversized one before parsing any of it.
	if (raw.byteLength > MAX_BYTES) {
		throw new Error(`MSF catalog exceeds ${MAX_BYTES} serialized bytes`);
	}
	const root = new Json.Stream.Decoder().decode(raw);
	const wire = WireCatalogSchema.parse(root);
	checkRenditions(wire.tracks ?? []);

	// Every root member MSF itself does not define belongs to the extension, kept verbatim.
	// Null prototype for the same reason as `encode`, and so a `__proto__` member of an
	// untrusted catalog cannot become an inherited property of this map.
	const ext: Record<string, unknown> = Object.create(null);
	for (const [name, value] of Object.entries(root as Record<string, unknown>)) {
		if (!RESERVED_ROOT.includes(name)) ext[name] = value;
	}

	// id -> init data entry, built once so resolution is linear in the number
	// of tracks rather than tracks x entries. A repeated id is refused: readers
	// that kept different entries would disagree on a track's init bytes.
	const byId = new Map<string, z.infer<typeof InitDataSchema>>();
	// Each entry's UTF-8 size, measured once so tracks sharing it cost nothing more to count.
	const entryBytes = new Map<string, number>();
	for (const entry of wire.initDataList ?? []) {
		if (byId.has(entry.id)) throw new Error(`MSF catalog has duplicate initData id "${entry.id}"`);
		byId.set(entry.id, entry);
		entryBytes.set(entry.id, utf8Length(entry.data));
	}

	// Bound the initData callers see summed across tracks, as `moq-msf` does: a caller that
	// decodes each track's payload must not multiply one shared entry past the limit. A track's
	// inline data counts once even when it also carries a matching initRef. Checked before
	// resolving, so an oversized catalog fails here rather than on a later missing reference.
	let resolved = 0;
	for (const track of wire.tracks ?? []) {
		if (track.initData !== undefined) {
			resolved += utf8Length(track.initData);
		} else if (track.initRef !== undefined) {
			resolved += entryBytes.get(track.initRef) ?? 0;
		}
		if (resolved > MAX_INIT_BYTES) {
			throw new Error(`MSF catalog exceeds ${MAX_INIT_BYTES} resolved initData bytes`);
		}
	}

	const tracks = (wire.tracks ?? []).map(({ initRef, ...track }) => {
		track.isLive ??= false;

		// Resolve draft-01 initRef into inline initData so callers never see the
		// indirection. Inline initData (draft-00) is kept as-is, but a catalog that
		// carries both forms must not disagree. Every refusal mirrors `moq-msf`, so a
		// malformed reference never looks like a track without init data.
		if (initRef !== undefined) {
			const entry = byId.get(initRef);
			if (entry === undefined) {
				throw new Error(`MSF track "${track.name}" references missing initData "${initRef}"`);
			}
			if (entry.type !== "inline") {
				throw new Error(
					`MSF track "${track.name}" references initData "${initRef}" with unsupported type "${entry.type}"`,
				);
			}
			if (track.initData !== undefined && track.initData !== entry.data) {
				throw new Error(`MSF track "${track.name}" carries conflicting initData and initRef "${initRef}"`);
			}
			track.initData = entry.data;
		}
		return track;
	});

	return {
		tracks,
		...(wire.generatedAt !== undefined && { generatedAt: wire.generatedAt }),
		...(wire.isComplete !== undefined && { isComplete: wire.isComplete }),
		...(Object.keys(ext).length > 0 && { ext }),
	};
}

/** Read and decode the next catalog frame from a track, or undefined if the track ended. */
export async function fetch(track: Moq.Track.Ordered): Promise<Catalog | undefined> {
	const frame = await track.readFrame();
	if (!frame) return undefined;
	return decode(frame.payload);
}
