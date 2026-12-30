import { Duration, Elapsed, sleep, timeout } from "@moq/clock";
import { Session as Qmux } from "@moq/qmux";
import { CloseCode, LinkError } from "./error.ts";
import { type Link, type LinkOptions, start } from "./link.ts";
import type { Transport } from "./transport.ts";

/** What a link speaks, as each transport negotiates it. */
const PROTOCOL = "kixel-00-wip";

/** The head start of WebTransport over WebSocket, which `@moq/net` gives it too. */
const WEBSOCKET_DELAY = Duration.millis(200);
/** How long connecting may take. */
const TIMEOUT = Duration.secs(30);

// Tunnels and tracks each hold a stream open, far past qmux's default. These match moq-tokio.
const QMUX = { maxStreams: 10_000, receiveWindow: 4 << 20, streamReceiveWindow: 4 << 20 };

/** A SHA-256 certificate fingerprint as hex. */
const FINGERPRINT = /^[0-9a-f]{64}$/i;

/** How to dial WebTransport. */
export interface WebTransportProps {
	/**
	 * Trust a server only by the SHA-256 hash of its certificate: raw bytes, or hex as a relay prints it.
	 * A WebSocket cannot check one, so this leaves WebTransport alone to dial.
	 */
	serverCertificateHashes?: readonly (string | Uint8Array<ArrayBuffer>)[];
}

/** How to connect to a relay. */
export interface ConnectProps extends LinkOptions {
	/**
	 * The relay, whose path roots every path over the link. `https:` dials WebTransport, and WebSocket
	 * if that is slow or fails. `http:` does the same for a local relay, whose certificate hash is
	 * fetched from it. `wss:` and `ws:` dial WebSocket alone.
	 *
	 * Leave credentials out of it, since URLs end up in logs: that is what `credential` is for.
	 */
	url: URL | string;
	/** How to dial WebTransport, or false for only WebSocket. */
	webtransport?: WebTransportProps | false;
	/** False for only WebTransport. */
	websocket?: false;
	/** How long connecting may take (default: 30 s). */
	timeout?: Duration;
	/** Give up connecting. It has no effect on a link already made. */
	signal?: AbortSignal;
}

/**
 * Connect to a relay. It resolves once a transport is up, ahead of the relay's answer: use the link at
 * once, or wait for `Link.authorized` first.
 */
export async function connect(props: ConnectProps): Promise<Link> {
	const { signal, timeout: limit = TIMEOUT } = props;
	signal?.throwIfAborted();
	const dials = contenders(props);

	const given = new AbortController();
	const giveUp = () => given.abort(signal?.reason);
	signal?.addEventListener("abort", giveUp, { once: true });
	try {
		const transport = await timeout(limit, race(dials, given.signal));
		return start(transport, props);
	} catch (err) {
		given.abort(err);
		if (err instanceof Elapsed) throw new Error(`not connected within ${limit}`, { cause: err });
		throw err;
	} finally {
		signal?.removeEventListener("abort", giveUp);
	}
}

/** Run a link over a transport that negotiated `kixel-00-wip`, such as one a test or a proxy opened. */
export async function over(transport: Transport, options: LinkOptions = {}): Promise<Link> {
	await transport.ready;
	negotiated(transport);
	return start(transport, options);
}

type Dial = (signal: AbortSignal) => Promise<Transport>;

/** The ways to dial, and how long each holds back for the one ahead of it. */
function contenders({ url: given, webtransport = {}, websocket }: ConnectProps): Dial[] {
	const url = new URL(given);
	const pinned = webtransport !== false && (webtransport.serverCertificateHashes?.length ?? 0) > 0;
	const quic = url.protocol === "https:" || url.protocol === "http:";
	if (!quic && url.protocol !== "wss:" && url.protocol !== "ws:")
		throw new TypeError(`cannot dial ${url.protocol} URLs`);
	const dials: Dial[] = [];
	if (quic && webtransport) {
		if (typeof WebTransport !== "undefined") dials.push((signal) => dialWebTransport(url, webtransport, signal));
		else if (websocket === false || pinned) throw new Error("WebTransport is not available here");
	}
	if (websocket !== false && !pinned) dials.push((signal) => dialWebSocket(url, signal));
	if (dials.length === 0) throw new TypeError("no transport is left to dial");
	return dials;
}

/** The first transport up, where the others start late, or once the ones ahead failed. */
async function race(dials: readonly Dial[], signal: AbortSignal): Promise<Transport> {
	const over = new AbortController();
	const stop = () => over.abort(signal.reason);
	signal.addEventListener("abort", stop, { once: true });
	const aborted = new Promise<never>((_, reject) => {
		over.signal.addEventListener("abort", () => reject(over.signal.reason), { once: true });
	});
	aborted.catch(() => {});
	let ahead: Promise<unknown> = Promise.resolve();
	const attempts = dials.map((dial, at) => {
		const turn = at === 0 ? ahead : headStart(ahead, over.signal);
		const attempt = turn.then(async () => {
			over.signal.throwIfAborted();
			const transport = await dial(over.signal);
			// It came up after another did.
			if (over.signal.aborted) transport.close();
			over.signal.throwIfAborted();
			return transport;
		});
		ahead = attempt;
		return attempt;
	});
	try {
		return await Promise.race([Promise.any(attempts), aborted]);
	} catch (err) {
		if (!(err instanceof AggregateError)) throw err;
		const reasons = err.errors.map((err) => (err instanceof Error ? err.message : String(err)));
		throw new Error(`no transport connected: ${reasons.join("; ")}`, { cause: err.errors[0] });
	} finally {
		signal.removeEventListener("abort", stop);
		over.abort(new Error("another transport connected first"));
	}
}

/** Wait for `ahead` to fail, though no longer than its head start. */
async function headStart(ahead: Promise<unknown>, signal: AbortSignal): Promise<void> {
	const failed = new AbortController();
	ahead.catch(() => failed.abort());
	const stop = () => failed.abort();
	signal.addEventListener("abort", stop, { once: true });
	await sleep(WEBSOCKET_DELAY, { signal: failed.signal }).catch(() => {});
	signal.removeEventListener("abort", stop);
}

/** Wait for a transport to come up speaking the protocol, and close it if it does not. */
async function up<T extends Transport>(transport: T, signal: AbortSignal): Promise<T> {
	const stop = () => transport.close();
	signal.addEventListener("abort", stop, { once: true });
	// It rejects along with `ready`, which says the same.
	transport.closed.catch(() => {});
	try {
		await transport.ready;
		negotiated(transport);
		return transport;
	} finally {
		signal.removeEventListener("abort", stop);
	}
}

function negotiated(transport: Transport): void {
	if (transport.protocol === PROTOCOL) return;
	transport.close();
	throw new LinkError(CloseCode.NotSupported, `the server did not negotiate ${PROTOCOL}`);
}

function dialWebSocket(url: URL, signal: AbortSignal): Promise<Transport> {
	const session = new Qmux(url, {
		protocols: [PROTOCOL],
		versions: { [PROTOCOL]: ["qmux-02", "qmux-01"] },
		requireProtocol: true,
		config: QMUX,
	});
	return up(session, signal);
}

async function dialWebTransport(
	url: URL,
	{ serverCertificateHashes = [] }: WebTransportProps,
	signal: AbortSignal,
): Promise<Transport> {
	const hashes = serverCertificateHashes.map((hash) => (typeof hash === "string" ? fingerprint(hash) : hash));
	let target = url;
	if (url.protocol === "http:") {
		// A page may trust a certificate made for local development only by its hash.
		hashes.push(await fetchFingerprint(url, signal));
		target = new URL(url);
		target.protocol = "https:";
	}
	signal.throwIfAborted();
	const session = new WebTransport(target, {
		allowPooling: false,
		congestionControl: "low-latency",
		protocols: [PROTOCOL],
		...(hashes.length > 0 && {
			serverCertificateHashes: hashes.map((value) => ({ algorithm: "sha-256", value })),
		}),
	});
	return up(session, signal);
}

function fingerprint(hex: string): Uint8Array<ArrayBuffer> {
	if (!FINGERPRINT.test(hex)) throw new TypeError("a certificate hash is 64 hex characters");
	return Uint8Array.from(hex.match(/../g) ?? [], (byte) => Number.parseInt(byte, 16));
}

/** The certificate hash a local relay serves over plain HTTP. */
async function fetchFingerprint(url: URL, signal: AbortSignal): Promise<Uint8Array<ArrayBuffer>> {
	const at = new URL("/certificate.sha256", url);
	// A redirect means something else answers in place of the relay.
	const response = await fetch(at, { signal, redirect: "manual" });
	if (!response.ok) throw new Error(`no certificate hash at ${at}: HTTP ${response.status}`);
	const reader = response.body?.getReader();
	const text = new TextDecoder();
	let hex = "";
	for (let chunk = await reader?.read(); chunk && !chunk.done; chunk = await reader?.read()) {
		hex += text.decode(chunk.value, { stream: true });
		if (hex.length <= 64) continue;
		void reader?.cancel().catch(() => {});
		break;
	}
	return fingerprint(hex);
}
