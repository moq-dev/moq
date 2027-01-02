// The `kixel-00-wip` codec, mirroring rs/kixel-net/src/wire. Decoding throws a protocol violation
// for whatever the draft forbids, and never holds more than the message it reads.

import { Duration } from "@moq/clock";
import { LinkError, violation } from "./error.ts";
import { each, type Grant, type Refusal, RIGHTS } from "./grant.ts";
import { byteLength, invalid, parts } from "./path.ts";

/** The most bytes a message holds after its length. */
const MAX_MESSAGE = 65_535;
const MAX_PATH = 4096;
const MAX_IDENTITY = 256;
const MAX_PROTOCOL = 256;
const MAX_IMPLEMENTATION = 1024;
const MAX_REASON = 8192;
const MAX_URI = 8192;
const MAX_U64 = (1n << 64n) - 1n;
/** A cost saturates here. */
const MAX_COST = (1n << 62n) - 1n;
/** Relays a claim's Chain names at most. */
const MAX_CHAIN = 31;
const MAX_METADATA_ENTRIES = 64;
const MAX_METADATA_BYTES = 4096;

/** The first varint of every stream the link itself runs. */
export const StreamType = {
	Setup: 0x1,
	Auth: 0x2,
	Route: 0x3,
	Probe: 0x4,
	Goaway: 0x5,
} as const;

const encoder = new TextEncoder();
// `ignoreBOM` keeps a leading U+FEFF, which is text like any other, as Rust does.
const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

/** Reads values off the front of a buffer that holds all of them. */
export class Decoder {
	#buf: Uint8Array;

	constructor(buf: Uint8Array) {
		this.#buf = buf;
	}

	get remaining(): number {
		return this.#buf.length;
	}

	bytes(len: number): Uint8Array {
		if (len > this.#buf.length) throw violation("a truncated message");
		const head = this.#buf.subarray(0, len);
		this.#buf = this.#buf.subarray(len);
		return head;
	}

	rest(): Uint8Array {
		return this.bytes(this.remaining);
	}

	u8(): number {
		return this.bytes(1)[0];
	}

	bool(): boolean {
		const value = this.u8();
		if (value > 1) throw violation("a flag is neither 0 nor 1");
		return value === 1;
	}

	/** A leading-ones varint: the ones before the first zero bit count the bytes that follow. */
	varint(): bigint {
		const first = this.u8();
		const extra = varintSize(first) - 1;
		let value = BigInt(first & (0xff >> Math.min(extra + 1, 8)));
		for (const byte of this.bytes(extra)) value = (value << 8n) | BigInt(byte);
		return value;
	}

	/** A varint no larger than `max`, which is a safe integer. */
	number(max: number, what: string): number {
		const value = this.varint();
		if (value > BigInt(max)) throw violation(`${what} past ${max}`);
		return Number(value);
	}

	/** An implicit ID. One past 2^53 was never assigned. */
	id(): number {
		return this.number(Number.MAX_SAFE_INTEGER, "an ID");
	}

	/** Bytes behind their length. */
	blob(max: number): Uint8Array {
		return this.bytes(this.number(max, "a field's length"));
	}

	text(bytes: Uint8Array): string {
		try {
			return decoder.decode(bytes);
		} catch {
			throw violation("a string is not UTF-8");
		}
	}

	string(max: number): string {
		return this.text(this.blob(max));
	}

	path(): string {
		const path = this.string(MAX_PATH);
		if (invalid(path) !== undefined) throw violation("an invalid path");
		return path;
	}

	/** A count of entries that take at least `min` bytes each, so it never exceeds what is left. */
	count(min: number): number {
		return this.number(Math.floor(this.remaining / min), "a count");
	}

	/** Whatever is left must be nothing. */
	finish(): void {
		if (this.remaining > 0) throw violation("a message is longer than its fields");
	}
}

/** The bytes the varint starting with `first` takes. */
export function varintSize(first: number): number {
	// Leading ones of the byte: leading zeros of its complement.
	return Math.clz32(~first & 0xff) - 24 + 1;
}

/** Appends values to a buffer. */
export class Encoder {
	#chunks: Uint8Array[] = [];
	#len = 0;

	get length(): number {
		return this.#len;
	}

	bytes(bytes: Uint8Array): this {
		this.#chunks.push(bytes);
		this.#len += bytes.length;
		return this;
	}

	u8(value: number): this {
		return this.bytes(Uint8Array.of(value));
	}

	bool(value: boolean): this {
		return this.u8(value ? 1 : 0);
	}

	/** The shortest leading-ones form of `value`. */
	varint(value: number | bigint): this {
		let rest = BigInt(value);
		if (rest < 0n || rest > MAX_U64) throw new RangeError(`not a varint: ${value}`);
		let len = 1;
		while (len < 9 && rest >= 1n << BigInt(7 * len)) len++;
		const out = new Uint8Array(len);
		for (let at = len - 1; at >= 0; at--) {
			out[at] = Number(rest & 0xffn);
			rest >>= 8n;
		}
		out[0] |= 0xff & ~(0xff >> (len - 1));
		return this.bytes(out);
	}

	blob(bytes: Uint8Array): this {
		return this.varint(bytes.length).bytes(bytes);
	}

	string(text: string): this {
		return this.blob(encoder.encode(text));
	}

	finish(): Uint8Array<ArrayBuffer> {
		const out = new Uint8Array(this.#len);
		let at = 0;
		for (const chunk of this.#chunks) {
			out.set(chunk, at);
			at += chunk.length;
		}
		return out;
	}
}

/** `body` behind its length, and behind `type` where the message carries one. */
function message(body: Encoder, type?: number): Uint8Array {
	if (body.length > MAX_MESSAGE) throw new RangeError(`a message past ${MAX_MESSAGE} bytes`);
	const out = new Encoder();
	if (type !== undefined) out.varint(type);
	return out.blob(body.finish()).finish();
}

/** The length a message declares. */
export function messageLength(length: bigint): number {
	if (length > BigInt(MAX_MESSAGE)) throw violation(`a message is longer than ${MAX_MESSAGE} bytes`);
	return Number(length);
}

/** How an end answers a PROBE: not at all, with what it measures, or also padding up to the target. */
export type ProbeLevel = "none" | "report" | "increase";

/** What the peer's SETUP says of it. */
export interface PeerSetup {
	/** It forwards claims between its links, rather than being an edge. */
	routing: boolean;
	/** What to add to the cost of whatever it tells. */
	cost: bigint;
	/** The most whatever it tells ranks at. */
	priority: number;
	/** The services it runs, by number. */
	services: ReadonlySet<number>;
	probe: ProbeLevel;
	implementation?: string;
}

const Parameter = {
	NodeId: 0x1n,
	Path: 0x2n,
	Cost: 0x3n,
	Priority: 0x4n,
	Credential: 0x5n,
	Services: 0x6n,
	Probe: 0x7n,
	Implementation: 0x8n,
	Reach: 0x9n,
} as const;

/** A link priority from its wire byte, where 128 is neutral. */
function priorityFromWire(byte: number): number {
	return byte - 128;
}

/** The SETUP of a server. */
export function decodeSetup(body: Decoder): PeerSetup {
	const setup: PeerSetup = { routing: false, cost: 1n, priority: 0, services: new Set(), probe: "none" };
	const seen = new Set<bigint>();
	for (let left = body.count(2); left > 0; left--) {
		const id = body.varint();
		const value = new Decoder(body.blob(MAX_MESSAGE));
		if (seen.has(id)) throw violation("a duplicate SETUP parameter");
		seen.add(id);
		switch (id) {
			case Parameter.NodeId:
				if (value.varint() === 0n) throw violation("Node ID 0");
				setup.routing = true;
				break;
			case Parameter.Path:
				throw violation("a SETUP Path from a server");
			case Parameter.Cost:
				setup.cost = decodeCost(value);
				if (setup.cost === 0n) throw violation("a zero Cost");
				break;
			case Parameter.Priority:
				setup.priority = priorityFromWire(value.u8());
				break;
			case Parameter.Credential:
				// A server's certificate vouches for it, so nothing here reads another credential.
				if (value.rest().length === 0) throw violation("an empty Credential");
				break;
			case Parameter.Services:
				setup.services = new Set(decodeNumbers(value));
				break;
			case Parameter.Probe: {
				const level = value.varint();
				setup.probe = level === 0n ? "none" : level === 1n ? "report" : "increase";
				break;
			}
			case Parameter.Implementation: {
				const bytes = value.rest();
				if (bytes.length === 0 || bytes.length > MAX_IMPLEMENTATION)
					throw violation("an invalid SETUP Implementation");
				setup.implementation = value.text(bytes);
				break;
			}
			case Parameter.Reach:
				// Only two routing nodes tell each other of it.
				decodeNumbers(value);
				break;
			default:
				continue;
		}
		value.finish();
	}
	body.finish();
	return setup;
}

function decodeNumbers(value: Decoder): number[] {
	const numbers: number[] = [];
	while (value.remaining > 0) {
		const number = value.varint();
		// One past every range is one nothing here knows.
		if (number <= 0xffn) numbers.push(Number(number));
	}
	return numbers;
}

/** The SETUP of an edge that dialed a request URI, which names neither a Node ID nor a Path. */
export function encodeSetup(setup: {
	credential?: Uint8Array;
	services: readonly number[];
	implementation?: string;
}): Uint8Array {
	const params: [bigint, Encoder][] = [];
	if (setup.credential) params.push([Parameter.Credential, new Encoder().bytes(setup.credential)]);
	if (setup.services.length > 0) {
		const services = new Encoder();
		for (const service of setup.services) services.varint(service);
		params.push([Parameter.Services, services]);
	}
	if (setup.implementation !== undefined) {
		const text = encoder.encode(setup.implementation);
		if (text.length === 0 || text.length > MAX_IMPLEMENTATION)
			throw new RangeError(`an implementation takes 1 to ${MAX_IMPLEMENTATION} bytes`);
		params.push([Parameter.Implementation, new Encoder().bytes(text)]);
	}
	const body = new Encoder().varint(params.length);
	for (const [id, value] of params) body.varint(id).blob(value.finish());
	return message(body);
}

/** AUTH: a credential, or none for the connection's own. */
export function encodeAuth(credential?: Uint8Array): Uint8Array {
	return message(new Encoder().bytes(credential ?? new Uint8Array()));
}

/** What an Auth Stream's acceptor answers. */
export type AuthReply =
	| {
			grant: Grant;
			/** Milliseconds until it lapses. */
			expires?: number;
			refusal?: undefined;
	  }
	| { grant?: undefined; refusal: Refusal };

export function decodeAuthReply(type: bigint, body: Decoder): AuthReply {
	let reply: AuthReply;
	switch (type) {
		case 0n: {
			const grant = each(() => decodePrefixes(body));
			const expires = body.number(Number.MAX_SAFE_INTEGER, "an Expires");
			reply = { grant, expires: expires || undefined };
			break;
		}
		case 1n: {
			const code = body.number(0xffff_ffff, "a code");
			reply = { refusal: { code, reason: body.string(MAX_REASON) } };
			break;
		}
		default:
			throw violation("an unknown message on an Auth Stream");
	}
	body.finish();
	return reply;
}

function decodePrefixes(body: Decoder): string[] {
	return Array.from({ length: body.count(1) }, () => {
		const prefix = body.path();
		if (prefix.includes("*")) throw violation("an invalid grant prefix");
		return prefix;
	});
}

export function encodeAuthReply(reply: AuthReply): Uint8Array {
	const body = new Encoder();
	if (reply.refusal) return message(body.varint(reply.refusal.code).string(reply.refusal.reason), 1);
	for (const right of RIGHTS) {
		const prefixes = reply.grant[right];
		body.varint(prefixes.length);
		for (const prefix of prefixes) body.string(prefix);
	}
	return message(body.varint(reply.expires ?? 0), 0);
}

/** PROBE: the opener's target, or what the other end's sender measures. */
export interface Probe {
	/** Bits per second. */
	bitrate?: number;
	/** The smoothed round trip. */
	rtt?: Duration;
	/** The minimum measured round trip over the last 60 seconds. */
	minRtt?: Duration;
}

/** A varint as a number, which past 2^53 is one no measurement tells apart from it. */
function saturate(value: bigint): number {
	return value > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : Number(value);
}

export function decodeProbe(body: Decoder): Probe {
	const bitrate = saturate(body.varint());
	const rtt = saturate(body.varint());
	const minRtt = body.varint();
	body.finish();
	return {
		bitrate: bitrate || undefined,
		rtt: rtt ? Duration.millis(rtt) : undefined,
		minRtt: minRtt ? Duration.millis(saturate(minRtt - 1n)) : undefined,
	};
}

export function encodeProbe(probe: Probe): Uint8Array {
	const rtt = probe.rtt ? Math.max(1, Math.floor(probe.rtt.asMillis())) : 0;
	const minRtt = probe.minRtt ? BigInt(Math.floor(probe.minRtt.asMillis())) + 1n : 0n;
	return message(
		new Encoder()
			.varint(probe.bitrate ?? 0)
			.varint(rtt)
			.varint(minRtt),
	);
}

/** GOAWAY: the sender closes the link soon. */
export interface Goaway {
	/** Where to connect instead, or undefined for the same place. Check it against your own policy first. */
	uri?: string;
	/** How long the sender waits before it closes the link, or undefined when it says nothing of that. */
	timeout?: Duration;
}

export function decodeGoaway(body: Decoder): Goaway {
	const uri = body.string(MAX_URI);
	const timeout = saturate(body.varint());
	body.finish();
	return { uri: uri || undefined, timeout: timeout ? Duration.millis(timeout - 1) : undefined };
}

/** A client's GOAWAY, which may name no URI. */
export function encodeGoaway(timeout?: Duration): Uint8Array {
	return message(new Encoder().string("").varint(timeout ? Math.ceil(timeout.asMillis()) + 1 : 0));
}

/** What a claim says beside whose it is and where. */
export interface ClaimInfo {
	/** A later run of the same publisher has a higher one. */
	epoch: bigint;
	cost: bigint;
	/** Physical links to the publisher, if every hop reports. */
	hops?: number;
	/** Sum of link minimum RTTs, if every hop reports. */
	minRtt?: Duration;
	/** How many segments above its path the claim really stands. */
	above: number;
	unavailable: boolean;
	draining: boolean;
	/** From -128 to 127, higher preferred. */
	priority: number;
}

/** A message on a Route Stream between two ends that exchange no routes. */
export type Route =
	| { type: "start"; path: string; identity: string; minted: boolean; info: ClaimInfo }
	| { type: "end"; id: number; lost: boolean }
	| { type: "update"; id: number; info: ClaimInfo }
	| { type: "synced"; prefix: number }
	| { type: "request"; remove: number[]; add: { path: string; hidden: boolean }[] }
	| { type: "ok" };

const RouteType = { Start: 0, End: 1, Update: 2, Synced: 4, Request: 5, Ok: 6 } as const;

function decodeCost(body: Decoder): bigint {
	const cost = body.varint();
	return cost > MAX_COST ? MAX_COST : cost;
}

function decodeInfo(body: Decoder): ClaimInfo {
	const epoch = body.varint();
	const cost = decodeCost(body);
	const above = body.number(32, "a claim's Above");
	const flags = body.u8();
	if (flags & ~0b111) throw violation("an unknown claim flag");
	const priority = priorityFromWire(body.u8());
	const chain = body.count(1);
	if (chain > MAX_CHAIN) throw violation(`a chain past ${MAX_CHAIN} relays`);
	for (let left = chain; left > 0; left--) if (body.varint() === 0n) throw violation("Node ID 0");
	const count = body.number(33, "a claim's Hops");
	const hops = count ? count - 1 : undefined;
	const ms = body.varint();
	const minRtt = ms ? Duration.millis(saturate(ms - 1n)) : undefined;
	return { epoch, cost, hops, minRtt, above, unavailable: (flags & 1) !== 0, draining: (flags & 2) !== 0, priority };
}

function encodeInfo(body: Encoder, info: ClaimInfo): Encoder {
	if (info.hops !== undefined && (!Number.isInteger(info.hops) || info.hops < 0 || info.hops > 32))
		throw new RangeError("a claim outside 0..32 hops");
	const ms = info.minRtt && BigInt(Math.floor(info.minRtt.asMillis()));
	const flags = (info.unavailable ? 1 : 0) | (info.draining ? 2 : 0);
	// An edge is no relay, so its own claims have no Chain.
	return body
		.varint(info.epoch)
		.varint(info.cost)
		.varint(info.above)
		.u8(flags)
		.u8(info.priority + 128)
		.varint(0)
		.varint(info.hops === undefined ? 0 : info.hops + 1)
		.varint(ms === undefined ? 0n : (ms > MAX_COST ? MAX_COST : ms) + 1n);
}

export function decodeRoute(type: bigint, body: Decoder): Route {
	const route = decodeRouteBody(type, body);
	body.finish();
	return route;
}

function decodeRouteBody(type: bigint, body: Decoder): Route {
	switch (type) {
		case 0n: {
			const path = body.path();
			const identity = body.string(MAX_IDENTITY);
			const minted = body.bool();
			if (identity === "") throw violation("an empty Identity");
			const info = decodeInfo(body);
			if (info.above > parts(path).length) throw violation("a claim above the root");
			return { type: "start", path, identity, minted, info };
		}
		case 1n:
			return { type: "end", id: body.id(), lost: body.bool() };
		case 2n:
			return { type: "update", id: body.id(), info: decodeInfo(body) };
		case 4n:
			return { type: "synced", prefix: body.id() };
		case 5n: {
			const remove = Array.from({ length: body.count(1) }, () => body.id());
			const add = Array.from({ length: body.count(2) }, () => ({ path: body.path(), hidden: body.bool() }));
			return { type: "request", remove, add };
		}
		case 6n:
			return { type: "ok" };
		case 3n:
		case 7n:
		case 8n:
		case 9n:
		case 10n:
			throw violation("a route to an end that exchanges none");
		default:
			throw violation("an unknown message on a Route Stream");
	}
}

export function encodeRoute(route: Route): Uint8Array {
	const body = new Encoder();
	switch (route.type) {
		case "start":
			body.string(route.path).string(route.identity).bool(route.minted);
			return message(encodeInfo(body, route.info), RouteType.Start);
		case "end":
			return message(body.varint(route.id).bool(route.lost), RouteType.End);
		case "update":
			return message(encodeInfo(body.varint(route.id), route.info), RouteType.Update);
		case "synced":
			return message(body.varint(route.prefix), RouteType.Synced);
		case "request":
			body.varint(route.remove.length);
			for (const id of route.remove) body.varint(id);
			body.varint(route.add.length);
			for (const { path, hidden } of route.add) body.string(path).bool(hidden);
			return message(body, RouteType.Request);
		case "ok":
			return message(body, RouteType.Ok);
	}
}

/** The bytes `prefix` takes as an add of a CLAIM_REQUEST. */
export function prefixSize(prefix: string): number {
	return new Encoder().string(prefix).length + 1;
}

/** What a tunnel opens with. */
export interface Dial {
	path: string;
	identity?: string;
	minted: boolean;
	/** It names the routing node whose claim it is for. */
	node: boolean;
	protocol: string;
	/** Who dials, as the first relay says, `"absent"` when nobody does, or `"invalid"` when it breaks a rule. */
	metadata: ReadonlyMap<string, string> | "absent" | "invalid";
}

/** Throw unless `identity` is one a claim can carry. */
export function checkIdentity(identity: string): string {
	if (identity === "" || byteLength(identity) > MAX_IDENTITY || !identity.isWellFormed())
		throw new TypeError(`an identity takes 1 to ${MAX_IDENTITY} bytes`);
	return identity;
}

export function decodeDial(body: Decoder): Dial {
	const path = body.path();
	const identity = body.string(MAX_IDENTITY);
	const minted = body.bool();
	if (minted && identity === "") throw violation("a minted Identity of none");
	const node = body.varint() !== 0n;
	if (node) body.bool();
	const protocol = body.string(MAX_PROTOCOL);
	return { path, identity: identity || undefined, minted, node, protocol, metadata: decodeMetadata(body) };
}

/** The rest of a DIAL. Whatever is wrong with it spoils that tunnel alone. */
function decodeMetadata(body: Decoder): Dial["metadata"] {
	try {
		const count = body.varint();
		const entries = new Map<string, string>();
		if (count > BigInt(MAX_METADATA_ENTRIES) + 1n) return "invalid";
		let bytes = 0;
		for (let left = Number(count) - 1; left > 0; left--) {
			const [key, value] = [body.blob(MAX_METADATA_BYTES), body.blob(MAX_METADATA_BYTES)];
			bytes += key.length + value.length;
			const [name, text] = [body.text(key), body.text(value)];
			if (name === "" || entries.has(name) || /\p{Cc}/u.test(name + text)) return "invalid";
			entries.set(name, text);
		}
		body.finish();
		if (bytes > MAX_METADATA_BYTES) return "invalid";
		return count === 0n ? "absent" : entries;
	} catch (err) {
		if (err instanceof LinkError) return "invalid";
		throw err;
	}
}

/** The DIAL of an edge, which says nothing of who dials. */
export function encodeDial(dial: { path: string; identity?: string; protocol?: string }): Uint8Array {
	const protocol = dial.protocol ?? "";
	if (byteLength(protocol) > MAX_PROTOCOL || !protocol.isWellFormed())
		throw new TypeError(`a protocol takes at most ${MAX_PROTOCOL} bytes`);
	const body = new Encoder().string(dial.path).string(dial.identity ?? "");
	return message(body.bool(false).varint(0).string(protocol).varint(0));
}

/** The code a DIAL was refused with, or undefined when it was accepted. */
export function decodeAnswer(type: bigint, body: Decoder): { refused?: number } {
	let refused: number | undefined;
	if (type === 1n) refused = body.number(0xffff_ffff, "a code");
	else if (type !== 0n) throw violation("an unknown answer to a DIAL");
	body.finish();
	return { refused };
}

export function encodeAnswer(refused?: number): Uint8Array {
	return refused === undefined ? message(new Encoder(), 0) : message(new Encoder().varint(refused), 1);
}
