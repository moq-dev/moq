import { ProtocolViolation } from "../error.ts";
import type * as Identity from "../identity.ts";
import type { Kind } from "../listing.ts";
import * as Path from "../path.ts";
import type { Reader, Writer } from "../stream.ts";
import { decodeError } from "../util/decode_error.ts";
import { DatagramsInfo } from "./datagram.ts";
import { decodeNode, decodePin, encodeNode, encodePin } from "./identity.ts";
import * as Message from "./message.ts";
import { TrackInfo } from "./track.ts";
import { hasTracks, type Version } from "./version.ts";

const TRACKS_ADD = 0x0;
const TRACKS_REMOVE = 0x1;
const TRACKS_FINISH = 0x2;
// The same event the announce stream marks its initial set with.
const SYNCED = 0x4;
const TRACKS_INCOMPLETE = 0x5;

const KIND_TRACK = 0x0;
const KIND_DATAGRAMS = 0x1;

function guardTracks(version: Version) {
	if (!hasTracks(version)) throw new Error("tracks stream not supported for this version");
}

/**
 * TRACKS request: the subscriber's only message on a Tracks Stream (0x8), listing one
 * broadcast's tracks. Lite-07+.
 */
export class Tracks {
	broadcast: Path.Valid;
	/** The publisher identity the subscriber expects. */
	identity?: Identity.Valid;

	constructor(broadcast: Path.Valid, identity?: Identity.Valid) {
		this.broadcast = broadcast;
		this.identity = identity;
	}

	async encode(w: Writer, version: Version): Promise<void> {
		guardTracks(version);
		return Message.encode(w, async (w) => {
			await w.string(Path.encode(this.broadcast));
			await encodePin(w, version, this.identity);
			await encodeNode(w, version);
		});
	}

	static async decode(r: Reader, version: Version): Promise<Tracks> {
		guardTracks(version);
		return Message.decode(r, async (r) => {
			const broadcast = Path.decode(await r.string());
			const identity = await decodePin(r, version);
			await decodeNode(r, version);
			return new Tracks(broadcast, identity);
		});
	}
}

/**
 * A listed track's info on a Tracks Stream: the TRACK_INFO a Track Stream would answer, or for a
 * datagram track, the DATAGRAMS_INFO a Datagrams Stream would.
 */
type Listed = { type: "track"; info: TrackInfo } | { type: "datagrams"; info: DatagramsInfo };

/**
 * One event the publisher sends on a Tracks Stream: TRACKS_ADD with the listed track's kind and
 * info, TRACKS_REMOVE for a track that left unfinished, TRACKS_FINISH for one that finished, or
 * SYNCED once the listing's initial set was sent. A name is listed at most once per kind.
 */
export type TracksEvent =
	| ({ kind: "added"; name: string } & Listed)
	| { kind: "removed"; name: string; type: Kind }
	| { kind: "finished"; name: string; type: Kind }
	| { kind: "incomplete" }
	| { kind: "synced" };

async function encodeKind(w: Writer, type: Kind): Promise<void> {
	await w.u53(type === "datagrams" ? KIND_DATAGRAMS : KIND_TRACK);
}

/** The kind read next; any kind but the two is malformed. */
async function decodeKind(r: Reader): Promise<Kind> {
	const kind = await r.u53();
	if (kind === KIND_TRACK) return "track";
	if (kind === KIND_DATAGRAMS) return "datagrams";
	throw decodeError(new ProtocolViolation(`unknown listed track kind: ${kind}`));
}

/** A removal's body: its kind, then its name. */
async function decodeRemoval(r: Reader): Promise<{ name: string; type: Kind }> {
	const type = await decodeKind(r);
	const name = await r.string();
	return { name, type };
}

/** Write one {@link TracksEvent}: its type, then its size-prefixed body. */
export async function encodeTracksEvent(w: Writer, event: TracksEvent, version: Version): Promise<void> {
	guardTracks(version);
	switch (event.kind) {
		case "added":
			return Message.encode(
				w,
				async (w) => {
					await encodeKind(w, event.type);
					await w.string(event.name);
					await event.info.encode(w, version);
				},
				{ id: TRACKS_ADD },
			);
		case "removed":
		case "finished":
			return Message.encode(
				w,
				async (w) => {
					await encodeKind(w, event.type);
					await w.string(event.name);
				},
				{ id: event.kind === "removed" ? TRACKS_REMOVE : TRACKS_FINISH },
			);
		case "incomplete":
			return Message.encode(w, async () => {}, { id: TRACKS_INCOMPLETE });
		case "synced":
			return Message.encode(w, async () => {}, { id: SYNCED });
	}
}

/** Read the next {@link TracksEvent}, or undefined at the publisher's FIN. */
export async function decodeTracksEventMaybe(r: Reader, version: Version): Promise<TracksEvent | undefined> {
	guardTracks(version);
	if (await r.done()) return undefined;
	const typ = await r.u53();
	switch (typ) {
		case TRACKS_ADD:
			return Message.decode(r, async (r): Promise<TracksEvent> => {
				const type = await decodeKind(r);
				const name = await r.string();
				if (type === "datagrams")
					return { kind: "added", name, type, info: await DatagramsInfo.decode(r, version) };
				return { kind: "added", name, type, info: await TrackInfo.decode(r, version) };
			});
		case TRACKS_REMOVE:
			return Message.decode(r, async (r) => ({ kind: "removed", ...(await decodeRemoval(r)) }));
		case TRACKS_FINISH:
			return Message.decode(r, async (r) => ({ kind: "finished", ...(await decodeRemoval(r)) }));
		case TRACKS_INCOMPLETE:
			return Message.decode(r, async () => ({ kind: "incomplete" }));
		case SYNCED:
			return Message.decode(r, async () => ({ kind: "synced" }));
		default:
			throw decodeError(new ProtocolViolation(`unknown tracks event: ${typ}`));
	}
}
