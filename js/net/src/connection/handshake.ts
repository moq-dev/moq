import { Duration } from "@moq/clock";
import type { Getter } from "@moq/signals";
import type * as Auth from "../auth.ts";
import type { Audience } from "../bandwidth.ts";
import { closeReason, ProtocolViolation, StreamError } from "../error.ts";
import { Cost, randomHop } from "../hop.ts";
import { IetfSessionCode } from "../ietf/error.ts";
import * as Ietf from "../ietf/index.ts";
import * as Message from "../ietf/message.ts";
import * as Lite from "../lite/index.ts";
import type { Consumer as OriginConsumer, Producer as OriginProducer } from "../origin.ts";
import { acceptBudget, Reader, Stream, UnexpectedEnd, Writer } from "../stream.ts";
import { wireOf } from "../wire.ts";
import type * as Liveness from "./liveness.ts";
import type { Opened } from "./session.ts";

/** A supported version: the ALPN that negotiates it, and its moq-lite or moq-transport version. */
type Version = { alpn: string; lite: Lite.Version } | { alpn: string; ietf: Ietf.IetfVersion };

/**
 * Each version name, most preferred first. moq-lite-01 and -02 share the `moql` ALPN, which
 * negotiates moq-lite in SETUP (as does no ALPN at all); moq-transport has no version list in
 * SETUP. @internal
 */
export const VERSIONS: Record<string, Version> = {
	"moq-lite-08-wip": { alpn: Lite.ALPN_08_WIP, lite: Lite.Version.DRAFT_08 },
	"moq-lite-07": { alpn: Lite.ALPN_07, lite: Lite.Version.DRAFT_07 },
	"moq-lite-06": { alpn: Lite.ALPN_06, lite: Lite.Version.DRAFT_06 },
	"moq-lite-05": { alpn: Lite.ALPN_05, lite: Lite.Version.DRAFT_05 },
	"moq-lite-04": { alpn: Lite.ALPN_04, lite: Lite.Version.DRAFT_04 },
	"moq-lite-03": { alpn: Lite.ALPN_03, lite: Lite.Version.DRAFT_03 },
	"moq-lite-02": { alpn: Lite.ALPN, lite: Lite.Version.DRAFT_02 },
	"moq-lite-01": { alpn: Lite.ALPN, lite: Lite.Version.DRAFT_01 },
	"moq-transport-23": { alpn: Ietf.ALPN.DRAFT_23, ietf: Ietf.Version.DRAFT_23 },
	"moq-transport-22": { alpn: Ietf.ALPN.DRAFT_22, ietf: Ietf.Version.DRAFT_22 },
	"moq-transport-20": { alpn: Ietf.ALPN.DRAFT_20, ietf: Ietf.Version.DRAFT_20 },
	"moq-transport-18": { alpn: Ietf.ALPN.DRAFT_18, ietf: Ietf.Version.DRAFT_18 },
};

// The version each ALPN pins; `moql` pins none.
const PINNED = new Map(
	Object.values(VERSIONS)
		.filter((version) => version.alpn !== Lite.ALPN)
		.map((version) => [version.alpn, version]),
);

/**
 * The session credential a dialer's moq-transport requests carry: SETUP's, which a token change
 * renews, or a `pinned` one its dial decided otherwise (the URL's own `jwt`, or none for a
 * `urlAuth` dial, whose relay reads a token kind of its own), which a token change leaves.
 */
export interface Carried {
	token?: Uint8Array;
	pinned: boolean;
}

/** The per-session wiring shared by every negotiated protocol path. */
export type SessionProps = {
	publish?: OriginConsumer;
	/** The auth handle the session is built on, or undefined for one of its own. */
	handle?: Auth.Handle;
	/** Whether this side dialed; only the dialing side reports a publication its grant does not cover. */
	client: boolean;
	/** The connection credential SETUP presents, on versions that carry one. */
	token?: string | Ietf.Token;
	/** What this side's moq-transport requests carry; see {@link Carried}. */
	carry?: Carried;
	/** The implementation this side advertises in SETUP; empty sends nothing. */
	implementation: string;
	/** The PROBE target to send a peer that advertised `Increase`. */
	probeTarget?: Getter<number>;
	/** The connection whose allocator counts the subscriptions the session serves. */
	audience?: Audience;
	/** The peer's liveness, on a transport that probes it. */
	liveness?: Getter<Liveness.Liveness>;
} & Link;

/**
 * The session `protocol` pins, or undefined when it pins none (`moql`, or no subprotocol), leaving
 * the version to the `moql` SETUP. Throws on a protocol no version negotiates.
 */
export async function pinned(
	url: URL,
	quic: WebTransport,
	protocol: string | undefined,
	wiring: SessionProps,
): Promise<Opened | undefined> {
	if (protocol === undefined || protocol === Lite.ALPN) return undefined;
	const version = PINNED.get(protocol);
	if (!version) throw new Error(`unsupported WebTransport protocol: ${protocol}`);
	if ("lite" in version) return new Lite.Connection({ url, quic, version: version.lite, ...wiring });

	// The IETF session code loads on demand, since most sessions negotiate lite; the ALPN already
	// committed to IETF, so fetch it alongside SETUP.
	const [setup, { Connection }] = await Promise.all([
		exchangeSetup(quic, version.ietf, wiring.implementation, wiring),
		import("../ietf/connection.ts"),
	]);
	// Spread whole, so every negotiated flag reaches the connection.
	return new Connection({ ...wiring, url, quic, ...setup, version: version.ietf });
}

// Default bound on a connection attempt, including its SETUP exchange.
export const DEFAULT_TIMEOUT = Duration.millis(30_000);

/**
 * A connect or accept `timeout` option: the default when omitted, `null` to wait forever. A
 * zero timeout could never finish, so it throws a `RangeError`.
 *
 * @internal
 */
export function connectTimeout(timeout: Duration | null | undefined): Duration | null {
	if (timeout === undefined) return DEFAULT_TIMEOUT;
	if (timeout?.isZero()) throw new RangeError("timeout must be positive or null");
	return timeout;
}

/** The price and rank a session puts on its link: the `cost` option, and its `consume` origin's priority. */
export interface Link {
	cost?: Cost;
	priority?: number;
}

/** Refuse a link price no wire carries, before anything opens. */
export function checkCost(cost: Cost | undefined): void {
	if (cost === undefined) return;
	if (typeof cost !== "bigint" || cost < 0n || cost > Cost.max) {
		throw new RangeError("link cost must be a bigint from 0 to 2^62-1");
	}
}

/** The link a session's options price and rank. */
export function link({ cost, consume }: { cost?: Cost; consume?: OriginProducer }): Link {
	return { cost, priority: consume ? wireOf(consume).priority : undefined };
}

/**
 * Draft-18+ SETUP exchange. Each side opens a uni stream, writes its Setup
 * message, and reads the peer's Setup off an incoming uni stream. The two
 * halves run in parallel and the protocol is symmetric, so both `connect`
 * (client) and `accept` (server) use this same function.
 *
 * Returns the control stream, the uni streams that arrived before it (see
 * {@link receiveSetup}), plus what the peer's SETUP declared: whether it requires
 * solicitation, which decides whether we announce namespaces unprompted (see the MoQ Solicit
 * extension) and its Hop ID (see the MoQ Cluster extension), plus the implementation it
 * advertised. We declare our Hop ID and Solicit on every session: we send
 * SUBSCRIBE_NAMESPACE for each prefix we want, so an unsolicited advertisement
 * can tell us nothing we won't have asked for, and a peer that knows our Hop ID can withhold
 * the advertisements that already flowed through us.
 */
export async function exchangeSetup(
	transport: WebTransport,
	version: Ietf.IetfVersion,
	implementation: string,
	{
		client,
		token,
		cost,
	}: {
		client: boolean;
		token?: SessionProps["token"];
		/** Our price for this link, declared as RELAY_COST and winning over the peer's. */
		cost?: Cost;
	},
) {
	const params = new Ietf.SetupOptions();
	Ietf.implementationIntoSetup(params, implementation);
	Ietf.solicitIntoSetup(params);
	Ietf.hiddenIntoSetup(params);
	Ietf.activeCountIntoSetup(params);
	// Only a client presents a connection credential.
	if (client && token !== undefined) {
		Ietf.tokenIntoSetup(
			params,
			typeof token === "string"
				? { kind: Ietf.TOKEN_OUT_OF_BAND, value: new TextEncoder().encode(token) }
				: token,
		);
	}

	// One id per session, like the moq-lite connection: nothing in this process forwards
	// between sessions, so there is nothing for a shared id to detect.
	const self = randomHop();
	Ietf.Cluster.intoSetup(params, self);
	if (cost !== undefined) params.setVarint(Ietf.SetupOption.RelayCost, cost);

	const setupMsg = new Ietf.Setup({ parameters: params });

	try {
		const [writer, { reader, early, parameters }] = await Promise.all([
			sendSetup(transport, version, setupMsg),
			receiveSetup(transport, version, client),
		]);
		return {
			control: new Stream({ writer, reader }),
			early,
			solicit: Ietf.solicitFromSetup(parameters),
			hidden: Ietf.hiddenFromSetup(parameters),
			activeCount: Ietf.activeCountFromSetup(parameters),
			cluster: { self, peer: Ietf.Cluster.fromSetup(parameters) },
			peerImplementation: Ietf.implementationFromSetup(parameters),
			// RELAY_COST is directional: the peer's prices what we pull from it, unless we priced it.
			linkCost: cost ?? parameters.getVarint(Ietf.SetupOption.RelayCost) ?? Cost.link,
		};
	} catch (err) {
		// A SETUP we refuse closes with the code the draft names for it.
		if (err instanceof ProtocolViolation)
			transport.close({ closeCode: err.code, reason: closeReason(err.message) });
		throw err;
	}
}

async function sendSetup(transport: WebTransport, version: Ietf.IetfVersion, setupMsg: Ietf.Setup): Promise<Writer> {
	// Via Writer.open for its deadline: a peer can advertise a stream limit of zero and
	// never raise it, which would otherwise hang the handshake rather than failing it.
	const writer = await Writer.open(transport, { version });
	await Message.write(writer, Ietf.Setup.id, setupMsg, version); // 0x2F00 stream type
	return writer;
}

/**
 * Read the peer's SETUP off its uni stream. Any other uni stream that beats it (padding,
 * or group data for a subscription the peer already holds) is held, type unread, for the
 * session to classify once it starts: the drafts say to buffer early data rather than
 * reject it. QUIC stream credit bounds how many can pile up.
 */
async function receiveSetup(transport: WebTransport, version: Ietf.IetfVersion, client: boolean) {
	const uniReader = transport.incomingUnidirectionalStreams.getReader() as ReadableStreamDefaultReader<
		ReadableStream<Uint8Array>
	>;
	const early: Reader[] = [];

	let reader: Reader;
	try {
		for (;;) {
			// Each stream racing ahead of SETUP is held, so a peer opening them at once must
			// not hold the host for its whole stream credit.
			const pause = acceptBudget.poll();
			if (pause !== undefined) await pause;
			const next = await uniReader.read();
			if (next.done) throw new Error("no incoming uni stream for SETUP");

			const stream = new Reader(next.value, undefined, version);
			// A stream that ended or reset before its full type is that stream's failure, not the session's.
			// Malformed bytes are still the peer's fault, so a bad type fails the handshake.
			if (await stream.done().catch(() => true)) continue;
			// Full width, so an unknown type past 2^53 is held for the classifier to refuse.
			const streamType = await stream.peekU62().catch((err: unknown) => {
				if (err instanceof StreamError || err instanceof UnexpectedEnd) return undefined;
				throw err;
			});
			if (streamType === undefined) continue;
			if (streamType === BigInt(Ietf.Setup.id)) {
				reader = stream;
				break;
			}
			early.push(stream);
		}
	} finally {
		uniReader.releaseLock();
	}

	await reader.u53(); // the SETUP type, peeked above
	const setup = await Ietf.Setup.decode(reader, version);
	// Option types and varint values, but only lengths for byte options: no credential.
	const vars = [...setup.parameters.vars].map(([kind, value]) => `0x${kind.toString(16)}=${value}`);
	const bytes = [...setup.parameters.bytes].map(([kind, value]) => `0x${kind.toString(16)}:${value.length}B`);
	console.debug(`peer SETUP options: vars=[${vars.join(", ")}] bytes=[${bytes.join(", ")}]`);

	// A server sends neither PATH nor AUTHORITY (draft-22 sections 9.1.1 and 9.1.2).
	if (client && setup.parameters.getBytes(Ietf.SetupOption.Path) !== undefined) {
		throw new ProtocolViolation("server SETUP carries PATH", { code: IetfSessionCode.InvalidPath });
	}
	if (client && setup.parameters.getBytes(Ietf.SetupOption.Authority) !== undefined) {
		throw new ProtocolViolation("server SETUP carries AUTHORITY", { code: IetfSessionCode.InvalidAuthority });
	}
	// Nothing here uses the peer's token, but one that cannot be decoded still closes the
	// session (draft-22 section 8.9).
	Ietf.tokenFromSetup(setup.parameters);

	return { reader, early, parameters: setup.parameters };
}

/** Whether SETUP selecting `version` ends the SETUP stream, the session continuing as its ALPN would. */
export function handsOff(version: Lite.Version): boolean {
	return version !== Lite.Version.DRAFT_01 && version !== Lite.Version.DRAFT_02;
}
