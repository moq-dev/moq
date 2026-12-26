/**
 * The lite-05+ SETUP message: each endpoint advertises its capabilities once, as the
 * sole message on a unidirectional Setup Stream ({@link DataType.Setup}), then closes it.
 *
 * @module
 */

import { Signal } from "@moq/signals";
import { ProtocolViolation } from "../error.ts";
import { type Hop, toHop, wireHop } from "../hop.ts";
import { encodeVarint, Reader, type Writer } from "../stream.ts";
import { raceAborted } from "../util/abort.ts";
import { decodeUtf8 } from "../util/utf8.ts";
import * as Message from "./message.ts";
import { hasAuth, hasImplementation, hasRoutes, hasSetupStream, hasTracks, type Version } from "./version.ts";

const clientParameters = new WeakSet<Setup>();

/** Whether the peer's SETUP carried Path, Role, or Token; raw presence matters even when an unknown Role decodes as Both. */
export function hasClientParameters(setup: Setup): boolean {
	return clientParameters.has(setup);
}

/** Setup Parameter id for the Probe capability level. */
const PARAM_PROBE = 0x1n;
/** Setup Parameter id for the request Path (client-only, URI-less transports). */
const PARAM_PATH = 0x2n;
/** Setup Parameter id for the client's intended {@link Role} (client-only). */
const PARAM_ROLE = 0x3n;
/** Setup Parameter id for the link cost the sender assigns to this connection (lite-06+). */
const PARAM_COST = 0x4n;
/** Setup Parameter id for the endpoint's Hop ID, or from lite-07 a forwarding node's Node ID. */
const PARAM_HOP = 0x5n;
/** Setup Parameter id for the endpoint's implementation name and version. */
const PARAM_IMPLEMENTATION = 0x6n;
/** Setup Parameter id for the client's connection credential (client-only, lite-07+). */
const PARAM_TOKEN = 0x7n;
const PARAM_TRACK_RESYNC = 0x8n;
/** Setup Parameter id offering to accept a SUBSCRIBE that continues another (lite-07+). Only a relay
 * names the node a subscription continues across, so this client never offers it. */
const PARAM_HANDOVER = 0x9n;

/** Every connection with Tracks Streams offers track resync. Wait for the peer's offer too. */
export async function trackResync(peer: Signal<Setup | undefined> | undefined, signal: AbortSignal): Promise<boolean> {
	if (!peer) return false;
	if (!peer.peek()) await raceAborted([Signal.race(peer)], signal);
	return peer.peek()?.trackResync ?? false;
}

/** Check a lite-07 Node ID parameter: a non-zero id, a Marked of 0, since a session's node is
 * never a marked identity, and nothing after. */
async function checkNode(value: Uint8Array, version: Version): Promise<void> {
	const r = new Reader(undefined, value, version);
	const relay = await r.u62();
	const marked = await r.bool();
	if (relay === 0n || marked || !(await r.done())) throw new Error("setup Node ID is malformed");
}

/**
 * Decode an RFC 3986 `path-abempty [ "?" query ]`: pchar, `/`, `?`, and `%HH`. Mirrors the Rust
 * `request_target`.
 */
function requestTarget(bytes: Uint8Array): string {
	const target = decodeUtf8(bytes);
	// TEMPORARY MIGRATION: until the next relay bump, accept released Unix clients'
	// relative ?path=room targets (path-noscheme excludes ':' in the first segment).
	if (/^[^/?]*:/.test(target)) throw new ProtocolViolation("setup path has a scheme");
	if (/[^A-Za-z0-9\-._~!$&'()*+,;=:@/?%]|%(?![0-9A-Fa-f]{2})/.test(target)) {
		throw new ProtocolViolation("setup path is not a request target");
	}
	return target;
}

/** The maximum SETUP message length in bytes. */
const MAX_SETUP_SIZE = 0xffff;

/**
 * The probe capability an endpoint advertises in SETUP.
 *
 * Monotonic: a higher level implies every lower one. An unknown (future) value
 * decodes as the highest level we understand, so a peer that gains a new level is
 * treated as at least {@link ProbeLevel.Increase}.
 */
export const ProbeLevel = {
	/** No probing. Equivalent to omitting the parameter. */
	None: 0,
	/** The publisher can measure and periodically report its estimated bitrate. */
	Report: 1,
	/** The publisher can additionally pad the connection (or send redundant data). */
	Increase: 2,
} as const;

/** A probe capability level. See {@link ProbeLevel}. */
export type ProbeLevel = (typeof ProbeLevel)[keyof typeof ProbeLevel];

/** Map a wire value to a level, saturating unknown values to {@link ProbeLevel.Increase}. */
function probeFromCode(code: bigint): ProbeLevel {
	switch (code) {
		case 0n:
			return ProbeLevel.None;
		case 1n:
			return ProbeLevel.Report;
		default:
			return ProbeLevel.Increase;
	}
}

/**
 * The direction a client intends to use the session for.
 *
 * A client advertises this in its SETUP so the server can reject a token that lacks the
 * matching scope during the handshake, instead of accepting a session that then silently
 * carries no media (a subscribe-only token used to publish, or vice versa). It only ever
 * narrows what the server grants, so it is not a security boundary: the server still
 * enforces the token's scope regardless.
 */
export const Role = {
	/** The client may do either, or declined to say. Equivalent to omitting the parameter. */
	Both: 0,
	/** The client will publish tracks (ingest); the server must consume. */
	Publisher: 1,
	/** The client will subscribe to tracks (egress); the server must publish. */
	Subscriber: 2,
} as const;

/** A session role. See {@link Role}. */
export type Role = (typeof Role)[keyof typeof Role];

/**
 * Map a wire value to a role, falling back to {@link Role.Both}.
 *
 * The draft requires a receiver that does not recognize the value to treat it as `Both`,
 * so a newer client can't break an older server: it just loses the early reject and defers
 * to the token's scope.
 */
function roleFromCode(code: bigint): Role {
	switch (code) {
		case 1n:
			return Role.Publisher;
		case 2n:
			return Role.Subscriber;
		default:
			return Role.Both;
	}
}

/**
 * A bag of `id -> raw bytes` parameters, the body shared by SETUP. Encoded as a varint
 * count followed by `id, length, value` triples; duplicate ids are rejected on decode.
 */
class Parameters {
	#entries = new Map<bigint, Uint8Array>();

	/** Set a parameter to a raw byte value, replacing any existing entry. */
	setBytes(id: bigint, value: Uint8Array) {
		this.#entries.set(id, value);
	}

	/** Return a parameter's raw byte value, if present. */
	getBytes(id: bigint): Uint8Array | undefined {
		return this.#entries.get(id);
	}

	/** Set a parameter to a varint value in `version`'s encoding, replacing any existing entry. */
	setVarint(id: bigint, value: number | bigint, version: Version) {
		this.#entries.set(id, encodeVarint(value, version));
	}

	/** Decode a parameter as a single varint in `version`'s encoding, if present. Throws if trailing bytes remain. */
	async getVarint(id: bigint, version: Version): Promise<bigint | undefined> {
		const bytes = this.#entries.get(id);
		if (bytes === undefined) return undefined;
		const r = new Reader(undefined, bytes, version);
		const value = await r.u62();
		if (!(await r.done())) {
			throw new Error("trailing bytes after varint parameter");
		}
		return value;
	}

	async encode(w: Writer) {
		await w.u53(this.#entries.size);
		for (const [id, value] of this.#entries) {
			await w.u62(id);
			await w.u53(value.byteLength);
			await w.write(value);
		}
	}

	static async decode(r: Reader): Promise<Parameters> {
		const params = new Parameters();

		const count = await r.u53();
		for (let i = 0; i < count; i++) {
			const id = await r.u62();
			if (params.#entries.has(id)) {
				throw new Error(`duplicate parameter id: ${id.toString()}`);
			}
			const size = await r.u53();
			const value = await r.read(size);
			params.#entries.set(id, value);
		}

		return params;
	}
}

/** The capabilities a {@link Setup} advertises. Each defaults to the wire default, which is the absence of the parameter. */
export interface SetupProps {
	trackResync?: boolean;
	/** See {@link Setup.handover}. Defaults to false. */
	handover?: boolean;
	/** See {@link Setup.probe}. Defaults to {@link ProbeLevel.None}. */
	probe?: ProbeLevel;
	/** See {@link Setup.path}. Omitted by default. */
	path?: string;
	/** See {@link Setup.role}. Defaults to {@link Role.Both}. */
	role?: Role;
	/** See {@link Setup.cost}. Omitted by default. */
	cost?: bigint;
	/** See {@link Setup.hop}. Omitted by default. */
	hop?: Hop;
	/** See {@link Setup.token}. Omitted by default. */
	token?: Uint8Array;
	/** See {@link Setup.implementation}. Omitted by default. */
	implementation?: string;
}

/**
 * The SETUP message, sent once per endpoint on the unidirectional Setup Stream.
 *
 * lite-05+ only. The two endpoints' SETUP messages are independent: neither side
 * blocks on the peer's before opening other streams, but a stream whose encoding
 * depends on a negotiated capability (e.g. PROBE) must wait for it.
 */
export class Setup {
	/** Offer loss and recovery notifications on Tracks Streams. */
	trackResync: boolean;

	/** Accept a SUBSCRIBE that continues another. */
	handover: boolean;

	/** The probe capability this endpoint supports. {@link ProbeLevel.None} when absent. */
	probe: ProbeLevel;

	/**
	 * The request path, for transports that carry no request URI (native QUIC, qmux over
	 * TCP/TLS, unix sockets), with `?` and the URI query appended when there is one. Sent
	 * only by the client; a server never sends one and a relay never forwards it.
	 * `undefined` on URI-carrying bindings such as WebTransport, where sending one is a
	 * protocol violation. An empty string means the same as `undefined`.
	 */
	path?: string;

	/**
	 * The client's intended {@link Role}. `Both` is sent as the absence of the parameter, so
	 * a client that never sets it decodes back to `Both`. Sent only by the client; a server
	 * never sends one and a relay never forwards it.
	 */
	role: Role;

	/**
	 * What subscribing from this endpoint costs, which the peer adds to the route cost of every
	 * announcement we send it unless it priced the link itself. `undefined` means the default of
	 * 1. Lite-07 refuses 0 both ways: a free link would leave a route as close as the one it came
	 * from.
	 */
	cost?: bigint;

	/**
	 * This endpoint's Hop ID. The peer uses it to filter announcements and
	 * subscriptions whose route flows through this endpoint (lite-06 removed the
	 * per-stream `exclude_hop` in its favor). `undefined` when the endpoint declares
	 * no identity; a wire value of 0 decodes the same way. Lite-07 carries none: the
	 * parameter is a forwarding node's Node ID there, which an endpoint never declares
	 * and reads past.
	 */
	hop?: Hop;

	/**
	 * The connection credential (lite-07+), which the empty-token Auth Stream names. Sent
	 * only by the client. Never empty: an empty value is no credential.
	 */
	token?: Uint8Array;

	/**
	 * This endpoint's implementation and version, such as `moq-net-js/0.4.2`. Opaque and
	 * peer-controlled, so only for logs and rollout counts. `undefined` or empty sends nothing.
	 */
	implementation?: string;

	constructor({ probe, path, role, cost, hop, token, implementation, trackResync, handover }: SetupProps = {}) {
		this.trackResync = trackResync ?? false;
		this.handover = handover ?? false;
		this.probe = probe ?? ProbeLevel.None;
		this.path = path;
		this.role = role ?? Role.Both;
		this.cost = cost;
		this.hop = hop;
		this.token = token;
		this.implementation = implementation;
	}

	static #guard(version: Version) {
		if (!hasSetupStream(version)) {
			throw new Error("setup stream not supported for this version");
		}
	}

	async #encode(w: Writer, version: Version) {
		const params = new Parameters();
		// None is the wire default, so omit it to keep the message empty when nothing is set.
		if (this.probe !== ProbeLevel.None) {
			params.setVarint(PARAM_PROBE, this.probe, version);
		}
		if (this.path !== undefined) {
			params.setBytes(PARAM_PATH, new TextEncoder().encode(this.path));
		}
		// Both is the wire default, sent as the absence of the parameter.
		if (this.role !== Role.Both) {
			params.setVarint(PARAM_ROLE, this.role, version);
		}
		if (this.cost !== undefined) {
			if (this.cost === 0n && hasRoutes(version)) throw new Error("setup cost cannot be 0");
			params.setVarint(PARAM_COST, this.cost, version);
		}
		// An endpoint forwards nothing, so on lite-07 it declares no Node ID.
		if (this.hop !== undefined && this.hop !== 0n && !hasRoutes(version)) {
			params.setVarint(PARAM_HOP, wireHop(this.hop, version), version);
		}
		if (this.implementation) {
			params.setBytes(PARAM_IMPLEMENTATION, new TextEncoder().encode(this.implementation));
		}
		if (this.token !== undefined) {
			if (!hasAuth(version)) throw new Error("setup token not supported for this version");
			if (this.token.byteLength === 0) throw new Error("setup token cannot be empty");
			params.setBytes(PARAM_TOKEN, this.token);
		}
		if (this.trackResync) {
			if (!hasTracks(version)) throw new Error("track resync requires Tracks Streams");
			params.setBytes(PARAM_TRACK_RESYNC, new Uint8Array());
		}
		if (this.handover) {
			if (!hasTracks(version)) throw new Error("setup handover not supported for this version");
			params.setBytes(PARAM_HANDOVER, new Uint8Array());
		}
		await params.encode(w);
	}

	static async #decode(r: Reader, version: Version): Promise<Setup> {
		const params = await Parameters.decode(r);

		const probeCode = await params.getVarint(PARAM_PROBE, version);
		const probe = probeCode === undefined ? ProbeLevel.None : probeFromCode(probeCode);

		// An empty path is valid and means the same as omitting the parameter, so a
		// client that wants the root doesn't have to special-case it.
		const pathBytes = params.getBytes(PARAM_PATH);
		const path = pathBytes === undefined ? undefined : requestTarget(pathBytes);

		const roleCode = await params.getVarint(PARAM_ROLE, version);
		const role = roleCode === undefined ? Role.Both : roleFromCode(roleCode);

		// A free link would leave a route as cheap as the one it came from, so lite-07 refuses one.
		const cost = await params.getVarint(PARAM_COST, version);
		if (hasRoutes(version) && cost === 0n) throw new ProtocolViolation("setup cost cannot be 0");

		// Before lite-07, 0 carries no identity (it cannot be excluded), so it decodes as
		// absent. A lite-07 Node ID is a non-zero id and its Marked, and nothing an
		// endpoint uses: a peer that declares one still sends this node claims alone.
		let hop: Hop | undefined;
		if (hasRoutes(version)) {
			const node = params.getBytes(PARAM_HOP);
			if (node !== undefined) await checkNode(node, version);
		} else {
			const hopRaw = await params.getVarint(PARAM_HOP, version);
			hop = hopRaw === undefined || hopRaw === 0n ? undefined : toHop(hopRaw);
		}

		// An older version does not know the token parameter, so it ignores it like any other.
		const token = hasAuth(version) ? params.getBytes(PARAM_TOKEN) : undefined;
		if (token?.byteLength === 0) throw new Error("setup token cannot be empty");

		const implementationBytes = hasImplementation(version) ? params.getBytes(PARAM_IMPLEMENTATION) : undefined;
		const implementation = implementationBytes === undefined ? undefined : decodeUtf8(implementationBytes);

		const offer = hasTracks(version) ? params.getBytes(PARAM_TRACK_RESYNC) : undefined;
		if (offer?.byteLength) throw new ProtocolViolation("nonempty track resync offer");
		const handover = hasTracks(version) ? params.getBytes(PARAM_HANDOVER) : undefined;
		if (handover?.byteLength) throw new ProtocolViolation("nonempty handover offer");
		const setup = new Setup({
			probe,
			path,
			role,
			cost,
			hop,
			token,
			implementation,
			trackResync: !!offer,
			handover: !!handover,
		});
		if (pathBytes !== undefined || roleCode !== undefined || token !== undefined) clientParameters.add(setup);
		return setup;
	}

	/** Encode the SETUP message with its size prefix. Throws on pre-lite-05 versions. */
	async encode(w: Writer, version: Version): Promise<void> {
		Setup.#guard(version);
		return Message.encode(w, (w) => this.#encode(w, version), { max: MAX_SETUP_SIZE });
	}

	/** Decode a SETUP message with its size prefix. Throws on pre-lite-05 versions. */
	static async decode(r: Reader, version: Version): Promise<Setup> {
		Setup.#guard(version);
		return Message.decode(r, (r) => Setup.#decode(r, version), MAX_SETUP_SIZE);
	}
}

/** @internal Wire values checked against the protocol registry. */
export {
	MAX_SETUP_SIZE,
	PARAM_COST,
	PARAM_HANDOVER,
	PARAM_HOP,
	PARAM_IMPLEMENTATION,
	PARAM_PATH,
	PARAM_PROBE,
	PARAM_ROLE,
	PARAM_TOKEN,
	PARAM_TRACK_RESYNC,
};
