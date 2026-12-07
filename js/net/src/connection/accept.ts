import type { Duration } from "@moq/clock";
import { type Getter, race } from "@moq/signals";
import { ConnectTimeout, closeReason, error, fromClose, ProtocolViolation } from "../error.ts";
import type { Cost } from "../hop.ts";
import * as Ietf from "../ietf/index.ts";
import { IMPLEMENTATION } from "../implementation.ts";
import * as Lite from "../lite/index.ts";
import type { Consumer as OriginConsumer, Producer as OriginProducer } from "../origin.ts";
import { Stream } from "../stream.ts";
import { untilAborted } from "../util/abort.ts";
import { after } from "../util/timer.ts";
import { acceptable } from "./connect.ts";
import { DISCOVERY_REMOVED, forwardAnnounced } from "./forward.ts";
import { checkCost, connectTimeout, exchangeSetup, handsOff, type Link, link } from "./handshake.ts";
import * as Liveness from "./liveness.ts";
import type { Session } from "./session.ts";

/** Options for {@link Connection.accept}. */
export interface AcceptProps {
	/** The accepted transport. */
	transport: WebTransport;
	/** The request URL associated with the transport. */
	url: URL;

	/** Bound SETUP (default: 30 s; `null` waits until aborted). Throws ConnectTimeout. */
	timeout?: Duration | null;
	/** Abort the handshake and release the transport; ignored after acceptance completes. */
	signal?: AbortSignal;

	/**
	 * The versions to accept, spelled like `ConnectProps.versions`; default: every supported
	 * version, except that a `moql` SETUP selects the work-in-progress `moq-lite-08-wip` only when
	 * listed. A session negotiating any other is refused.
	 */
	versions?: readonly string[];

	/**
	 * The origin whose broadcasts the session announces and serves to the peer. Omit to
	 * publish nothing. Borrowed, not owned: closing the session leaves its broadcasts alone.
	 */
	publish?: OriginConsumer;

	/**
	 * The origin the session feeds with the peer's announced broadcasts. Omit to discover
	 * nothing. The entries retract when the session dies; see the `consume` connect option.
	 */
	consume?: OriginProducer;

	/**
	 * Price this link; see the `cost` connect option. Wins over the price the client declares, so
	 * a server can price a peer it recognizes.
	 */
	cost?: Cost;

	/** The implementation this side advertises in SETUP; see the `implementation` connect option. */
	implementation?: string;
}

/** The per-session wiring shared by every negotiated protocol path. */
type SessionProps = {
	publish?: OriginConsumer;
	/** Whether this side dialed; only the dialing side aborts on a publication its grant does not cover. */
	client: boolean;
	/** The implementation this side advertises in SETUP; empty sends nothing. */
	implementation: string;
	/** The peer's liveness, on a transport that probes it. */
	liveness?: Getter<Liveness.Liveness>;
} & Link;

/**
 * Server-side handshake: accepts a transport and performs the server half of the SETUP exchange.
 *
 * @returns A promise that resolves to an established session
 */
export async function accept({ transport, url, ...props }: AcceptProps): Promise<Session> {
	if ("discovery" in props) throw new TypeError(DISCOVERY_REMOVED);
	props.signal?.throwIfAborted();
	checkCost(props.cost);
	const limit = connectTimeout(props.timeout);
	const deadline = new AbortController();
	const signal = props.signal ? AbortSignal.any([props.signal, deadline.signal]) : deadline.signal;
	const disarm = limit === null ? () => {} : after(limit, () => deadline.abort(new ConnectTimeout(limit)));
	const pending = acceptInner(transport, url, props);
	// As on connect, a dead transport must end a SETUP whose peer sends nothing more.
	const terminal = transport.closed.then(fromClose, error).then((cause) => {
		throw cause ?? new Error("session closed during SETUP");
	});
	try {
		const connection = await untilAborted(race([pending, terminal]), signal);
		if (signal.aborted) throw signal.reason;
		if (props.consume) forwardAnnounced(connection, props.consume);
		return connection;
	} catch (failure) {
		try {
			transport.close(
				failure instanceof ProtocolViolation
					? { closeCode: failure.code, reason: closeReason(failure.message) }
					: undefined,
			);
		} catch {
			/* Already closed. */
		}
		// A handshake that resolves after cancellation must release its connection too.
		void pending.then(
			(connection) => connection.abort(),
			() => {},
		);
		throw props.signal?.aborted ? props.signal.reason : failure;
	} finally {
		disarm();
	}
}

async function acceptInner(
	transport: WebTransport,
	url: URL,
	props: Omit<AcceptProps, "transport" | "url">,
): Promise<Session> {
	// Before reading the protocol, which a qmux session settles by the time its parameters arrive.
	const liveness = await Liveness.watch(transport);
	// The DOM lib has no `protocol` property yet. It is "" when none was negotiated, and
	// undefined in a browser that predates subprotocols (Firefox before 155).
	const protocol = (transport as { protocol?: string }).protocol;

	const accepted = acceptable(props.versions);
	const pinned = protocol !== Lite.ALPN && protocol !== "" && protocol !== undefined;
	if (accepted && pinned && !accepted.alpns.includes(protocol)) {
		throw new Error(`unaccepted WebTransport protocol: ${protocol}`);
	}

	const wiring: SessionProps = {
		publish: props.publish,
		client: false,
		implementation: props.implementation ?? IMPLEMENTATION,
		liveness,
		...link(props),
	};

	if (protocol === Ietf.ALPN.DRAFT_23) {
		return acceptAlpn(transport, url, Ietf.Version.DRAFT_23, wiring);
	}
	if (protocol === Ietf.ALPN.DRAFT_22) {
		return acceptAlpn(transport, url, Ietf.Version.DRAFT_22, wiring);
	}
	if (protocol === Ietf.ALPN.DRAFT_20) {
		return acceptAlpn(transport, url, Ietf.Version.DRAFT_20, wiring);
	}
	if (protocol === Ietf.ALPN.DRAFT_18) {
		return acceptAlpn(transport, url, Ietf.Version.DRAFT_18, wiring);
	} else if (protocol === Lite.ALPN_08_WIP) {
		return new Lite.Connection({ url, quic: transport, version: Lite.Version.DRAFT_08, ...wiring });
	} else if (protocol === Lite.ALPN_07) {
		return new Lite.Connection({ url, quic: transport, version: Lite.Version.DRAFT_07, ...wiring });
	} else if (protocol === Lite.ALPN_06) {
		return new Lite.Connection({ url, quic: transport, version: Lite.Version.DRAFT_06, ...wiring });
	} else if (protocol === Lite.ALPN_05) {
		return new Lite.Connection({ url, quic: transport, version: Lite.Version.DRAFT_05, ...wiring });
	} else if (protocol === Lite.ALPN_04) {
		return new Lite.Connection({ url, quic: transport, version: Lite.Version.DRAFT_04, ...wiring });
	} else if (protocol === Lite.ALPN_03) {
		return new Lite.Connection({ url, quic: transport, version: Lite.Version.DRAFT_03, ...wiring });
	} else if (protocol === Lite.ALPN || protocol === "" || protocol === undefined) {
		return acceptNegotiated(transport, url, wiring, accepted?.setup);
	} else {
		throw new Error(`unsupported WebTransport protocol: ${protocol}`);
	}
}

/**
 * Moq-transport accept: ALPN already pinned the version. SETUP is exchanged over
 * a pair of uni streams using stream type 0x2F00.
 */
async function acceptAlpn(
	transport: WebTransport,
	url: URL,
	version: Ietf.IetfVersion,
	wiring: SessionProps,
): Promise<Session> {
	// Spread whole, so every negotiated flag reaches the connection.
	// The IETF session code loads on demand, since most sessions negotiate lite; the ALPN already
	// committed to IETF, so fetch it alongside SETUP.
	const [setup, { Connection }] = await Promise.all([
		exchangeSetup(transport, version, wiring.implementation, wiring),
		import("../ietf/connection.ts"),
	]);

	return new Connection({
		...wiring,
		client: false,
		url,
		quic: transport,
		...setup,
		version,
	});
}

/** `moql`, or no subprotocol: negotiate moq-lite in SETUP. */
async function acceptNegotiated(
	transport: WebTransport,
	url: URL,
	wiring: SessionProps,
	accepted?: readonly number[],
): Promise<Session> {
	// The SETUP keeps lite-02's framing whichever version it offers.
	const stream = await Stream.accept(transport, Lite.Version.DRAFT_02);
	if (!stream) throw new Error("no incoming bidi stream for SETUP");

	const client = await Lite.ClientSetup.decode(stream.reader);
	const selected = select(client, accepted);

	await new Lite.ServerSetup(selected).encode(stream.writer);
	if (handsOff(selected)) {
		stream.close();
		return new Lite.Connection({ url, quic: transport, version: selected, ...wiring });
	}
	return new Lite.Connection({ url, quic: transport, version: selected, session: stream, ...wiring });
}

// Work-in-progress lite-08 is answered only when listed, as moq-net's default versions leave it out.
const OPT_IN: ReadonlySet<number> = new Set([Lite.Version.DRAFT_08]);

/**
 * The moq-lite version a server answers a `moql` SETUP with: the client's first that `accepted`
 * holds (default: any negotiable but opt-in). Mirrors `setup::Client::select` in moq-net.
 *
 * @internal
 */
export function select(client: Lite.ClientSetup, accepted?: readonly number[]): Lite.Version {
	const selected = client.versions.find((v) =>
		accepted === undefined ? Lite.isNegotiated(v) && !OPT_IN.has(v) : accepted.includes(v),
	);
	if (selected === undefined || !Lite.isNegotiated(selected)) {
		throw new Error(
			`no common version found; client offered: ${client.versions.map((v) => v.toString(16)).join(", ")}`,
		);
	}
	return selected;
}
