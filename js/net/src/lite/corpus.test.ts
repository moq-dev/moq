// One dispatch for named regression fixtures and the weekly JSON Lines stream.
// Rust removes only the fuzzer selectors. Always decode the complete remaining input.
import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { select } from "../connection/accept.ts";
import { ObjectDatagram } from "../ietf/datagram.ts";
import { decodeFetchType, encodeFetchType, Fetch, FetchHeader, FetchOk } from "../ietf/fetch.ts";
import { GoAway } from "../ietf/goaway.ts";
import * as Namespace from "../ietf/namespace.ts";
import { decodeFetchHeader, Group as GroupHeader } from "../ietf/object.ts";
import { Publish, PublishDone } from "../ietf/publish.ts";
import { PublishNamespace, PublishNamespaceUpdate } from "../ietf/publish_namespace.ts";
import { RequestError, RequestOk } from "../ietf/request.ts";
import { Setup as IetfSetup } from "../ietf/setup.ts";
import { SetupOptions } from "../ietf/setup_options.ts";
import {
	Subscribe as IetfSubscribe,
	SubscribeOk as IetfSubscribeOk,
	SubscribeUpdate as IetfSubscribeUpdate,
} from "../ietf/subscribe.ts";
import {
	SubscribeNamespace,
	SubscribeNamespaceEntry,
	SubscribeNamespaceEntryDone,
} from "../ietf/subscribe_namespace.ts";
import { TrackStatusRequest } from "../ietf/track.ts";
import { Version as Ietf, versionName as ietfName } from "../ietf/version.ts";
import * as Path from "../path.ts";
import { Reader, UnexpectedEnd, Writer } from "../stream.ts";
import { isDecodeError } from "../util/decode_error.ts";
import { UnsafeInteger } from "../util/u64.ts";
import { decodeUtf8 } from "../util/utf8.ts";
import {
	AnnounceHistory,
	AnnounceInit,
	AnnounceOk,
	AnnounceRequest,
	decodeAnnounceBroadcast,
	encodeAnnounceBroadcast,
} from "./announce.ts";
import { AuthError, AuthMessage, AuthOk, decodeAuthReplyMaybe } from "./auth.ts";
import { ClientSetup, ServerSetup } from "./compat.ts";
import { Datagram, Datagrams, DatagramsInfo, DatagramsUpdate } from "./datagram.ts";
import { Fetch as LiteFetch } from "./fetch.ts";
import { Goaway } from "./goaway.ts";
import { Group } from "./group.ts";
import { Probe } from "./probe.ts";
import { SessionInfo } from "./session.ts";
import { Setup } from "./setup.ts";
import {
	decodeSubscribeResponse,
	encodeSubscribeResponse,
	Subscribe,
	SubscribeDrop,
	SubscribeEnd,
	SubscribeOk,
	SubscribeStart,
	SubscribeUpdate,
} from "./subscribe.ts";
import { Track, TrackInfo } from "./track.ts";
import { decodeTracksEventMaybe, encodeTracksEvent, Tracks } from "./tracks.ts";
import { Version, versionName } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

type Comparison =
	"exact" | "routing" | "rust_only" | { decode_only: string } | { projected: { field: string; hex: string | null } };
interface Wire {
	target: "wire";
	version: string;
	message: string;
	hex: string;
	comparison: Comparison;
	integers?: "u53" | "bigint";
	result: { consumed: number; reencoded: string | null } | null;
	budget?: number;
	server?: string;
}
type Observation =
	| Wire
	| { target: "announce"; hex: string; events: Awaited<ReturnType<typeof announce>>["events"]; consumed: number }
	| { target: "path"; hex: string; paths: Awaited<ReturnType<typeof paths>> }
	| { target: "missing_selector"; hex: string };
const liteVersions = new Map(Object.values(Version).map((v) => [versionName(v), v]));
const ietfVersions = new Map(Object.values(Ietf).map((v) => [ietfName(v), v]));
function required<T>(value: T | undefined): T {
	if (value === undefined) throw new UnexpectedEnd();
	return value;
}
type Encode = (w: Writer) => Promise<void>;
type Decode<V> = (r: Reader, v: V, c: Wire) => Promise<Encode>;
function codec<V>(cls: { decode(r: Reader, v: V): Promise<{ encode(w: Writer, v: V): Promise<void> }> }): Decode<V> {
	return async (r, v) => {
		const msg = await cls.decode(r, v);
		return (w) => msg.encode(w, v);
	};
}
function decodeOnly(): never {
	throw new Error("no encoder for this message");
}
const lite: Record<string, Decode<Version>> = {
	Setup: codec(Setup),
	SessionInfo: async (r, v) => {
		await SessionInfo.decode(r, v);
		return decodeOnly;
	},
	AnnounceInit: async (r, v, c) => {
		const m = await AnnounceInit.decode(r, v, c.budget ?? Infinity);
		return (w) => m.encode(w, v);
	},
	AnnounceOk: codec(AnnounceOk),
	AnnounceRequest: codec(AnnounceRequest),
	AnnounceBroadcast: async (r, v) => {
		const m = await decodeAnnounceBroadcast(r, v);
		return (w) => encodeAnnounceBroadcast(w, m, v);
	},
	Subscribe: codec(Subscribe),
	SubscribeOk: codec(SubscribeOk),
	SubscribeStart: codec(SubscribeStart),
	SubscribeEnd: codec(SubscribeEnd),
	SubscribeDrop: codec(SubscribeDrop),
	SubscribeUpdate: codec(SubscribeUpdate),
	SubscribeResponse: async (r, v) => {
		const m = await decodeSubscribeResponse(r, v);
		return (w) => encodeSubscribeResponse(w, m, v);
	},
	Group: codec(Group),
	Goaway: codec(Goaway),
	Track: codec(Track),
	TrackInfo: codec(TrackInfo),
	Probe: codec(Probe),
	Datagram: async (r, v) => {
		const m = await Datagram.decode(await r.readAll(), v);
		return (w) => w.write(m.encode(v));
	},
	Tracks: codec(Tracks),
	TracksEvent: async (r, v) => {
		const m = required(await decodeTracksEventMaybe(r, v));
		return (w) => encodeTracksEvent(w, m, v);
	},
	Auth: codec(AuthMessage),
	AuthReply: async (r, v) => {
		const m = required(await decodeAuthReplyMaybe(r, v));
		return (w) => m.encode(w, v);
	},
	AuthOk: authBody(AuthOk),
	AuthError: authBody(AuthError),
	ClientSetup: async (r, _v, c) => {
		const m = await ClientSetup.decode(r);
		if (c.server) select(m, [required(liteVersions.get(c.server))]);
		return (w) => m.encode(w);
	},
	ServerSetup: codec(ServerSetup),
	Datagrams: codec(Datagrams),
	DatagramsInfo: codec(DatagramsInfo),
	Fetch: codec(LiteFetch),
	DatagramsUpdate: async (r, v) => {
		const m = required(await DatagramsUpdate.decodeMaybe(r, v));
		return (w) => m.encode(w, v);
	},
};
// A single reply body omits the one-byte type included by the stream encoder.
function authBody(cls: typeof AuthOk | typeof AuthError): Decode<Version> {
	return async (r, v) => {
		const m = await cls.decode(r, v);
		return async (w) => w.write((await Writer.collect(v, (b) => m.encode(b, v))).subarray(1));
	};
}
const ietf: Record<string, Decode<Ietf>> = {
	GoAway: codec(GoAway),
	Fetch: codec(Fetch),
	FetchOk: codec(FetchOk),
	FetchHeader: async (r, v) => {
		const m = await FetchHeader.decode(r, v);
		return async (w) => w.write((await Writer.collect(v, (b) => m.encode(b, v))).subarray(1));
	},
	FetchType: async (r) => {
		const m = await decodeFetchType(r);
		return (w) => encodeFetchType(w, m);
	},
	PublishNamespace: codec(PublishNamespace),
	TrackStatus: codec(TrackStatusRequest),
	Publish: codec(Publish),
	PublishDone: codec(PublishDone),
	Subscribe: codec(IetfSubscribe),
	SubscribeOk: codec(IetfSubscribeOk),
	SubscribeUpdate: codec(IetfSubscribeUpdate),
	SubscribeNamespace: codec(SubscribeNamespace),
	Namespace: codec(SubscribeNamespaceEntry),
	NamespaceDone: codec(SubscribeNamespaceEntryDone),
	RequestOk: codec(RequestOk),
	RequestError: codec(RequestError),
	GroupHeader: codec(GroupHeader),
	Parameters: codec(SetupOptions),
	Location: async (r) => {
		const group = await r.u62(),
			object = await r.u62();
		return async (w) => {
			await w.u62(group);
			await w.u62(object);
		};
	},
	FetchObject: async (r) => {
		const h = await r.decode(decodeFetchHeader);
		if (h.kind === "object" && h.properties !== undefined) await r.read(h.properties);
		return decodeOnly;
	},
	PublishNamespaceUpdate: codec(PublishNamespaceUpdate),
	ObjectDatagram: async (r, v) => {
		const m = await ObjectDatagram.decode(await r.readAll(), v);
		return (w) => w.write(m.encode(v));
	},
	Setup: async (r, v) => {
		if ((await r.u62()) !== BigInt(IetfSetup.id)) throw new Error("expected SETUP");
		await IetfSetup.decode(r, v);
		return decodeOnly;
	},
};
function hex(bytes: Uint8Array) {
	return Buffer.from(bytes).toString("hex");
}
async function wire(c: Wire, bytes: Uint8Array, complete: boolean) {
	if (c.comparison === "rust_only") return;
	const l = liteVersions.get(c.version),
		i = ietfVersions.get(c.version);
	const v = required(l ?? i);
	const r = new Reader(undefined, bytes, v);
	const decode =
		c.message === "Varint"
			? async () => {
					const n = await r.u62();
					return (w: Writer) => w.u62(n);
				}
			: l !== undefined
				? required(lite[c.message]).bind(null, r, l, c)
				: required(ietf[c.message]).bind(null, r, required(i), c);
	const expected = c.comparison === "routing" ? null : c.result;
	let encode: Encode;
	try {
		encode = await decode();
	} catch (err) {
		if (complete && err instanceof UnexpectedEnd && !isDecodeError(err)) throw err;
		if (!expected || (c.integers === "u53" && err instanceof UnsafeInteger)) return;
		throw err;
	}
	if (!expected) throw new Error("JS accepted a refused message");
	expect(bytes.length - (await r.readAll()).length).toBe(expected.consumed);
	if (typeof c.comparison === "object" && "decode_only" in c.comparison) return;
	const want = typeof c.comparison === "object" ? c.comparison.projected.hex : expected.reencoded;
	if (want === null) {
		await expect(Writer.collect(v, encode)).rejects.toThrow();
		return;
	}
	expect(hex(await Writer.collect(v, encode))).toBe(want);
}

async function announce(bytes: Uint8Array) {
	const v = Version.DRAFT_07,
		history = new AnnounceHistory(),
		events = [];
	let consumed = 0;
	while (consumed < bytes.length) {
		const r = new Reader(undefined, bytes.subarray(consumed), v);
		try {
			const m = await decodeAnnounceBroadcast(r, v);
			switch (m.status) {
				case "synced":
				case "ok":
				case "request":
					// Control messages advance the stream without assigning an announce id.
					break;
				case "active":
				case "ended":
				case "update":
				case "skipped":
					return { events, consumed };
				case "start": {
					const path = history.start(m);
					if (path === undefined) return { events, consumed };
					events.push({ start: [path, m.claim.chain.map(String)] });
					break;
				}
				case "change":
					history.get(m.id);
					events.push({ update: [String(m.id), m.claim.chain.map(String)] });
					break;
				case "endedId":
					history.end(m.id);
					events.push({ end: String(m.id) });
					break;
			}
		} catch {
			break;
		}
		consumed = bytes.length - (await r.readAll()).length;
	}
	return { events, consumed };
}
function parsePath(text: string) {
	try {
		return Path.from(text);
	} catch {
		return null;
	}
}
async function paths(bytes: Uint8Array) {
	let text: string;
	try {
		text = decodeUtf8(bytes);
	} catch {
		return null;
	}
	const n = text.indexOf("\n");
	const target = parsePath(n < 0 ? text : text.slice(0, n)),
		base = parsePath(n < 0 ? "" : text.slice(n + 1));
	if (target === null || base === null) return { target, base, operations: null };
	const parts = Path.parts(target),
		rel = Path.normalizeRelative(base);
	let resolved: Path.Valid | null;
	try {
		resolved = Path.resolve(target, rel);
	} catch {
		resolved = null;
	}
	const sent = Path.check(target) === undefined;
	return {
		target,
		base,
		operations: {
			parts,
			hidden: parts.some((p) => p.startsWith(".")),
			prefix: Path.hasPrefix(base, target),
			stripped: Path.stripPrefix(base, target),
			joined: Path.tryJoin(target, base) ?? null,
			relative: Path.relative(target, base) ?? null,
			resolved,
			checked: Path.tryResolve(target, rel) ?? null,
			lite: sent ? hex(await Writer.collect(Version.DRAFT_05, (w) => w.string(Path.encode(target)))) : null,
			namespace: sent ? hex(await Writer.collect(Ietf.DRAFT_22, (w) => Namespace.encode(w, target))) : null,
		},
	};
}

async function replay(c: Observation, complete = false) {
	const bytes = Buffer.from(c.hex, "hex");
	switch (c.target) {
		case "missing_selector":
			expect(bytes.length).toBeLessThan(2);
			return;
		case "wire":
			return wire(c, bytes, complete);
		case "announce":
			expect(await announce(bytes)).toEqual({ events: c.events, consumed: c.consumed });
			return;
		case "path":
			expect(await paths(bytes)).toEqual(c.paths);
			return;
		default:
			throw new Error("unknown corpus target");
	}
}
const fixtures = (await Bun.file(
	new URL("../../../../rs/moq-net/fixtures/lite.json", import.meta.url),
).json()) as (Wire & { name: string })[];
test("the corpus has cases", () => expect(fixtures.length).toBeGreaterThan(0));
for (const c of fixtures) test(c.name, () => replay(c, true));
const regressions = (await Bun.file(new URL("../../../../rs/moq-net/fixtures/fuzz.json", import.meta.url)).json()) as {
	observation: Observation;
}[];
for (const { observation } of regressions) {
	const name = observation.target === "wire" ? observation.message : observation.target;
	test(`fuzz regression ${name}: ${observation.hex.slice(0, 32)}`, () => replay(observation));
}

const corpus = Bun.env.MOQ_CORPUS;
if (corpus)
	test("Rust wire corpus", async () => {
		const lines = (await Bun.file(corpus).text()).trim().split("\n");
		for (const line of lines) {
			const c = JSON.parse(line) as Observation;
			try {
				await replay(c);
			} catch (err) {
				console.error(line);
				throw err;
			}
		}
	});
