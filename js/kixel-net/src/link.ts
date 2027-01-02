import { Duration, sleep, type Wall, wall } from "@moq/clock";
import { Derived, type Getter, race, Signal } from "@moq/signals";
import type { Session as ClaimSession } from "./claims.ts";
import { CloseCode, LinkError, ResetCode, ResetError, streamCode, transportReason, violation } from "./error.ts";
import { complete, EVERYTHING, type Grant, type Refusal, union, type Verdict } from "./grant.ts";
import { concat, patiently, Reader } from "./io.ts";
import { type Handler, type Port, RIGHTS_OF, type Service, ServiceId, serviceOf } from "./service.ts";
import type { BidirectionalStream, OpenOptions, Transport } from "./transport.ts";
import { VERSION } from "./version.ts";
import {
	Decoder,
	decodeAuthReply,
	decodeGoaway,
	decodeProbe,
	decodeSetup,
	Encoder,
	encodeAuth,
	encodeAuthReply,
	encodeGoaway,
	encodeProbe,
	encodeSetup,
	type Goaway,
	type PeerSetup,
	type Probe,
	StreamType,
} from "./wire.ts";

/** Streams taken each way before the peer's SETUP says what they are for. */
const MAX_EARLY = 1024;
/** Auth Streams the peer holds open at once, as rs/kixel-net bounds them by default. */
const MAX_AUTH = 17;
/** How long to let the session say why it closed once a stream fails under it. */
const CLOSE_GRACE = Duration.secs(1);
/** The most bytes of a reason a WebTransport close carries. */
const MAX_CLOSE_REASON = 1024;

// Control streams go ahead of any service's, and wait for stream credit like them.
const CONTROL: OpenOptions = { sendOrder: Number.MAX_SAFE_INTEGER, waitUntilAvailable: true };

/** What a link runs with, whatever opened its transport. */
export interface LinkOptions {
	/** Presented in SETUP, so no URL or log holds it: whatever bytes the server reads. */
	credential?: Uint8Array;
	/** What the link carries, each kind once. */
	services?: readonly Service[];
	/**
	 * What the server may do over this link, where a right left out is none. By default it may do
	 * everything, which only reaches what the services here offer.
	 */
	grant?: Partial<Grant>;
	/** What this end says it is, as space-separated `name/version` tokens. */
	implementation?: string;
}

/** A credential presented over a link. */
export interface Presented {
	/** What the server says it earns, or undefined before it answered. It may change until it is a refusal. */
	readonly verdict: Getter<Verdict | undefined>;
	/** Resolves with the first grant it earns, or rejects with a `LinkError` if it is refused. */
	answered(): Promise<Grant>;
	/** Withdraw it, and with it whatever it alone earned. */
	close(): void;
}

/** A running measurement of what the server sends. */
export interface Probing {
	/** What the server last measured, or undefined before it did. */
	readonly report: Getter<Probe | undefined>;
	/** Ask the server to pad up to `bitrate` bits per second, or 0 for only a report. */
	target(bitrate: number): void;
	/** Stop measuring. */
	close(): void;
}

interface Attached {
	readonly service: Service;
	readonly abort: AbortController;
	readonly handler: Handler;
	readonly claims: ClaimSession;
	/** The peer opened its Route Stream. */
	routed: boolean;
}

/** Run a link over a transport that is ready. @internal */
export let start: (transport: Transport, options?: LinkOptions) => Link;

/**
 * One connection to a relay, and the services it carries. It works from the start: everything opened
 * before the server answers leaves with the first flight.
 */
export class Link {
	readonly #transport: Transport;
	readonly #abort = new AbortController();
	readonly #attached = new Map<ServiceId, Attached>();
	readonly #peer = new Signal<PeerSetup | undefined>(undefined);
	// Both grants notify of every write: one undone within a tick was still acted on meanwhile.
	readonly #issued: Signal<Grant>;
	readonly #verdicts = new Signal<ReadonlyMap<object, Grant>>(new Map());
	readonly #granted = new Signal<Grant>(union([]));
	readonly #draining = new Signal<Goaway | undefined>(undefined);
	readonly #connection: Presented;
	/** Our SETUP is on its way, ahead of every other stream. */
	readonly #started = Promise.withResolvers<void>();
	readonly #ready = Promise.withResolvers<PeerSetup>();
	#seenSetup = false;
	#seenGoaway = false;
	#sentGoaway = false;
	#auths = 0;
	#probing?: { close(): void };
	#datagrams?: WritableStreamDefaultWriter<Uint8Array>;
	#error?: LinkError;

	/** Why the link closed, once it has. It never rejects. */
	readonly closed: Promise<LinkError>;

	private constructor(transport: Transport, options: LinkOptions = {}) {
		const { credential, services = [], grant, implementation = `kixel-net-js/${VERSION}` } = options;
		this.#transport = transport;
		this.#issued = new Signal(issue(grant ?? EVERYTHING));
		if (credential?.length === 0) throw new TypeError("a credential takes at least one byte");
		// A transport without datagrams cannot carry the service of them.
		const running = services.filter(
			({ id }) => id !== ServiceId.Datagram || transport.datagrams.maxDatagramSize > 0,
		);
		const setup = encodeSetup({ credential, services: running.map(({ id }) => id), implementation });

		// Nobody need wait for these for them to fail.
		this.#started.promise.catch(() => {});
		this.#ready.promise.catch(() => {});

		this.closed = transport.closed.then(
			({ closeCode = 0, reason = "" }) =>
				// A transport may not say what this end closed with, but only the peer can say anything else.
				this.#error && closeCode === 0 ? this.#error : new LinkError(closeCode, reason),
			(err) =>
				this.#error ??
				new LinkError(CloseCode.InternalError, err instanceof Error ? err.message : String(err), {
					cause: err,
				}),
		);
		void this.closed.then((err) => this.#end(err));

		try {
			for (const service of running) this.#attach(service);
		} catch (err) {
			this.close(CloseCode.InternalError, "a service would not start");
			throw err;
		}
		this.#spawn(this.#sendSetup(setup));
		this.#spawn(this.#awaitSetup());
		this.#connection = this.present();
		for (const attached of this.#attached.values()) this.#spawn(this.#sendRoutes(attached));
		this.#spawn(this.#accept(transport.incomingUnidirectionalStreams, (stream) => this.#uni(stream)));
		this.#spawn(this.#accept(transport.incomingBidirectionalStreams, (stream) => this.#bi(stream)));
		if (this.#attached.values().some(({ handler }) => handler.datagram)) this.#spawn(this.#recvDatagrams());
	}

	static {
		start = (transport, options) => new Link(transport, options);
	}

	/** What the server said of itself, or undefined before it did. */
	get peer(): Getter<PeerSetup | undefined> {
		return this.#peer;
	}

	/** What the server lets this end do: everything any credential presented earns. */
	get granted(): Getter<Grant> {
		return this.#granted;
	}

	/** What this end lets the server do. */
	get issued(): Getter<Grant> {
		return this.#issued;
	}

	/**
	 * The server asked this end to leave, or undefined while it has not. The link works until it
	 * closes: connect again, then close it.
	 */
	get draining(): Getter<Goaway | undefined> {
		return this.#draining;
	}

	/** Aborted once the link closed, for the `LinkError` it closed with. */
	get signal(): AbortSignal {
		return this.#abort.signal;
	}

	/** Resolves with what the connection's own credential earns, or rejects with a `LinkError` if it is refused. */
	authorized(): Promise<Grant> {
		return this.#connection.answered();
	}

	/** The server's verdict on the connection's own credential, or undefined before it answered. */
	get verdict(): Getter<Verdict | undefined> {
		return this.#connection.verdict;
	}

	/** Present another credential, which widens what the link may do for as long as it stands. */
	present(credential?: Uint8Array): Presented {
		if (credential?.length === 0) throw new TypeError("a credential takes at least one byte");
		const message = encodeAuth(credential);
		const verdict = new Signal<Verdict | undefined>(undefined);
		const key = {};
		const withdrawn = new AbortController();
		const settle = (next: Verdict) => {
			// A refusal is for good.
			if (verdict.peek()?.refusal) return;
			verdict.set(next);
			const verdicts = new Map(this.#verdicts.peek());
			if (next.grant) verdicts.set(key, next.grant);
			else verdicts.delete(key);
			this.#verdicts.set(verdicts);
			this.#granted.set(union([...verdicts.values()]), true);
		};
		this.#spawn(this.#present(message, settle, withdrawn.signal));
		return {
			verdict,
			answered: () => this.#answered(verdict),
			close: () => {
				withdrawn.abort();
				settle({ refusal: { code: CloseCode.NoError, reason: "withdrawn" } });
			},
		};
	}

	/** Change what the server may do. What is no longer covered ends, and a right left out is none. */
	grant(grant: Partial<Grant>): void {
		this.#issued.set(issue(grant), true);
	}

	/** Ask the server to leave, and close the link `timeout` from now if it is given. Only the first call counts. */
	goaway(timeout?: Duration): void {
		if (this.#sentGoaway) return;
		this.#sentGoaway = true;
		this.#spawn(this.#sendGoaway(encodeGoaway(timeout)));
		if (timeout) this.#spawn(this.#outstay(timeout));
	}

	/**
	 * Measure what the server sends, in place of any earlier probe, asking it to pad up to `bitrate`
	 * bits per second. Rejects with a `LinkError` if the server measures nothing.
	 */
	async probe(bitrate = 0): Promise<Probing> {
		const target = encodeProbe({ bitrate });
		const peer = await this.#ready.promise;
		if (peer.probe === "none") throw new LinkError(CloseCode.NotSupported, "the server measures nothing");
		// The current probe may hold the only stream credit available to its replacement.
		this.#probing?.close();
		const stream = await this.#open(() => this.#transport.createBidirectionalStream(CONTROL));
		// A competing open may have finished while this one was waiting.
		this.#probing?.close();
		const writer = stream.writable.getWriter();
		const reader = new Reader(stream.readable);
		const report = new Signal<Probe | undefined>(undefined);
		// It fails only with the stream, which ends the reports as well.
		const write = (bytes: Uint8Array) => void writer.write(bytes).catch(() => {});
		write(concat([typed(StreamType.Probe), target]));
		// The browser edge learns this link's baseline from the probe it already runs.
		let last: Duration | undefined;
		const finish = () => {
			if (this.#probing !== probing) return;
			this.#probing = undefined;
			if (last) for (const service of this.#attached.values()) service.claims.setMinRtt(undefined);
		};
		const read = async () => {
			try {
				for (let body = await reader.message(); body; body = await reader.message()) {
					if (this.#probing !== probing) return;
					const sample = decodeProbe(body);
					const next = sample.minRtt;
					// Local observations never fan out to routes. An unchanged report may never repeat.
					if (last?.asMillis() !== next?.asMillis()) {
						last = next;
						for (const service of this.#attached.values()) service.claims.setMinRtt(next);
					}
					report.set(sample);
				}
			} finally {
				finish();
			}
		};
		const probing = {
			report,
			target: (bitrate: number) => write(encodeProbe({ bitrate })),
			close: () => {
				finish();
				writer.close().catch(() => {});
				reader.cancel(transportReason(ResetCode.Cancelled));
			},
		};
		this.#probing = probing;
		this.#spawn(read().catch(unlessReset));
		return probing;
	}

	/** Close the link and everything over it. A code below `0x40` is one of `CloseCode`. */
	close(code: number = CloseCode.NoError, reason = ""): void {
		this.#close(new LinkError(code, reason));
	}

	#close(err: LinkError): void {
		if (this.#abort.signal.aborted) return;
		this.#error = err;
		// Cut at a character, since the transport takes only so many bytes.
		const bytes = new TextEncoder().encode(err.reason).subarray(0, MAX_CLOSE_REASON);
		const reason = new TextDecoder().decode(bytes, { stream: true });
		this.#transport.close({ closeCode: err.code, reason });
		this.#end(err);
	}

	#end(err: LinkError): void {
		if (this.#abort.signal.aborted) return;
		this.#abort.abort(err);
		this.#started.reject(err);
		this.#ready.reject(err);
		for (const { abort } of this.#attached.values()) abort.abort(err);
	}

	/** Run `work` until the link closes, which it closes itself if the work fails. */
	#spawn(work: Promise<void>): void {
		work.catch((err) => this.#fail(err));
	}

	#fail(err: unknown): void {
		if (this.#abort.signal.aborted) return;
		if (err instanceof LinkError) {
			this.#close(err);
			return;
		}
		// Only a control stream gets here, and resetting one breaks the protocol.
		if (streamCode(err) !== undefined) {
			this.#close(violation("a control stream was reset"));
			return;
		}
		// The session most likely closed under a stream, and says why itself.
		const reason = err instanceof Error ? err.message : String(err);
		const failure = new LinkError(CloseCode.InternalError, reason, { cause: err });
		void sleep(CLOSE_GRACE, { signal: this.#abort.signal }).then(
			() => this.#close(failure),
			() => {},
		);
	}

	#attach(service: Service): void {
		if (this.#attached.has(service.id)) throw new TypeError(`two services of number ${service.id}`);
		const abort = new AbortController();
		const { signal } = abort;
		const rights = RIGHTS_OF[service.id];
		const port: Port = {
			signal,
			issued: this.#issued,
			granted: this.#granted,
			openBi: async (options) => {
				const stream = await this.#open(() =>
					this.#transport.createBidirectionalStream({ waitUntilAvailable: true, ...options }),
				);
				if (signal.aborted) this.#refuse(stream);
				signal.throwIfAborted();
				return stream;
			},
			openUni: async (options) => {
				const writable = await this.#open(() =>
					this.#transport.createUnidirectionalStream({ waitUntilAvailable: true, ...options }),
				);
				if (signal.aborted) this.#refuse({ writable });
				signal.throwIfAborted();
				return writable;
			},
			sendDatagram: (context, payload) => {
				if (signal.aborted) return;
				const { datagrams } = this.#transport;
				this.#datagrams ??= (datagrams.createWritable?.() ?? datagrams.writable)?.getWriter();
				// A datagram that cannot be sent is lost like any other.
				this.#datagrams?.write(concat([typed(context), payload])).catch(() => {});
			},
			fail: (err) => this.#fail(err),
		};
		const claims = service.claims.attach({
			signal,
			// A claim is told where its holder may claim and its hearer may ask.
			requests: new Derived([this.#issued], (grant) => grant[rights.request]),
			claims: new Derived([this.#granted], (grant) => grant[rights.claim]),
			allowed: new Derived([this.#issued], (grant) => grant[rights.claim]),
		});
		// Registered before the service starts, so that a failure to start lets go of its claims.
		const attached: { -readonly [K in keyof Attached]: Attached[K] } = {
			service,
			abort,
			claims,
			handler: {},
			routed: false,
		};
		this.#attached.set(service.id, attached);
		attached.handler = service.attach(port);
	}

	/** Open a stream once our SETUP is ahead of it. */
	async #open<T>(open: () => Promise<T>): Promise<T> {
		await this.#started.promise;
		return open();
	}

	/** Reset a stream of a type this end does not know, or whose service it does not run. */
	#refuse({ readable, writable }: Partial<BidirectionalStream>, code: number = ResetCode.NotSupported): void {
		// They fail only on a stream that already ended.
		readable?.cancel(transportReason(code)).catch(() => {});
		writable?.abort(transportReason(code)).catch(() => {});
	}

	async #sendSetup(setup: Uint8Array): Promise<void> {
		const writer = (await this.#transport.createUnidirectionalStream(CONTROL)).getWriter();
		const written = writer.write(concat([typed(StreamType.Setup), setup]));
		this.#started.resolve();
		await patiently(written, "SETUP stalled");
		await writer.close();
	}

	async #awaitSetup(): Promise<void> {
		await patiently(this.#ready.promise, "no SETUP");
	}

	async #sendGoaway(goaway: Uint8Array): Promise<void> {
		const writer = (await this.#open(() => this.#transport.createUnidirectionalStream(CONTROL))).getWriter();
		await patiently(writer.write(concat([typed(StreamType.Goaway), goaway])), "GOAWAY stalled");
		await writer.close();
	}

	async #outstay(timeout: Duration): Promise<void> {
		await sleep(timeout, { signal: this.#abort.signal });
		throw new LinkError(CloseCode.GoawayTimeout, "outstayed a GOAWAY");
	}

	/** Present a credential, and hear what it earns until it is withdrawn. */
	async #present(message: Uint8Array, settle: (verdict: Verdict) => void, withdrawn: AbortSignal): Promise<void> {
		const stream = await this.#open(() => this.#transport.createBidirectionalStream(CONTROL));
		const writer = stream.writable.getWriter();
		const reader = new Reader(stream.readable);
		const stop = () => {
			writer.close().catch(() => {});
			reader.cancel(transportReason(ResetCode.Cancelled));
		};
		if (withdrawn.aborted) return stop();
		withdrawn.addEventListener("abort", stop, { once: true });
		// The server may stop reading once it has the credential.
		writer.write(concat([typed(StreamType.Auth), message])).catch(() => {});
		let refusal: Refusal = { code: CloseCode.NotSupported, reason: "no answer" };
		try {
			for (let next = await reader.typed(); next; next = await reader.typed()) {
				const reply = decodeAuthReply(next.type, next.body);
				if (reply.refusal) {
					refusal = reply.refusal;
					break;
				}
				const expires: Wall | undefined = reply.expires
					? wall().add(Duration.millis(reply.expires))
					: undefined;
				settle({ grant: reply.grant, expires });
				refusal = { code: CloseCode.Unauthorized, reason: "the grant ended" };
			}
		} catch (err) {
			unlessReset(err);
		} finally {
			withdrawn.removeEventListener("abort", stop);
		}
		settle({ refusal });
		stop();
	}

	async #answered(verdict: Getter<Verdict | undefined>): Promise<Grant> {
		for (;;) {
			const now = verdict.peek();
			if (now?.grant) return now.grant;
			if (now) throw new LinkError(now.refusal.code, now.refusal.reason);
			this.#abort.signal.throwIfAborted();
			const closed = await race([verdict.changed().then(() => undefined), this.closed]);
			if (closed) throw closed;
		}
	}

	async #sendRoutes({ service, abort, claims }: Attached): Promise<void> {
		const stream = await this.#open(() => this.#transport.createUnidirectionalStream(CONTROL));
		const writer = stream.getWriter();
		const { signal } = abort;
		// A server without the service stops it, which ends the service here before its SETUP says so.
		writer.closed.catch((err) => {
			if (signal.aborted) return;
			if (streamCode(err) === ResetCode.NotSupported) abort.abort(new ResetError(ResetCode.NotSupported));
			else this.#fail(err);
		});
		const head = new Encoder().varint(StreamType.Route).varint(service.id).u8(0).finish();
		try {
			await patiently(writer.write(head), "a Route Stream stalled");
			await claims.write(writer);
		} catch (err) {
			if (signal.aborted) return;
			if (streamCode(err) === undefined) throw err;
			// It was stopped, which `closed` tells of above.
			return;
		}
		// The end of the link takes the stream with it, so the service alone ended.
		if (!this.#abort.signal.aborted) writer.close().catch(() => {});
	}

	/** Hand over each stream the peer opens, no more than {@link MAX_EARLY} of them ahead of its SETUP. */
	async #accept<T>(streams: ReadableStream<T>, take: (stream: T) => Promise<void>): Promise<void> {
		const reader = streams.getReader();
		for (let taken = 1; ; taken++) {
			const { value, done } = await reader.read();
			if (done) return;
			this.#spawn(take(value));
			if (taken === MAX_EARLY) await this.#ready.promise;
		}
	}

	/** The type of a stream the peer opened, or undefined if it ended before one. */
	async #type(reader: Reader): Promise<bigint | undefined> {
		try {
			return await reader.varint();
		} catch (err) {
			unlessReset(err);
			return undefined;
		}
	}

	async #uni(readable: ReadableStream<Uint8Array>): Promise<void> {
		const reader = new Reader(readable);
		const type = await this.#type(reader);
		if (type === undefined) return;
		if (type === BigInt(StreamType.Setup)) return this.#recvSetup(reader);
		await this.#ready.promise;
		switch (type) {
			case BigInt(StreamType.Route):
				return this.#recvRoutes(reader);
			case BigInt(StreamType.Goaway):
				return this.#recvGoaway(reader);
			case BigInt(StreamType.Auth):
			case BigInt(StreamType.Probe):
				throw violation("a control stream in the wrong direction");
		}
		const attached = this.#dispatch(type);
		const buffer = reader.release();
		if (!attached?.handler.uni) return this.#refuse({ readable });
		attached.handler.uni({ type: Number(type), buffer, readable });
	}

	async #bi({ readable, writable }: BidirectionalStream): Promise<void> {
		const reader = new Reader(readable);
		const type = await this.#type(reader);
		if (type === undefined) return this.#refuse({ writable }, ResetCode.Cancelled);
		await this.#ready.promise;
		switch (type) {
			case BigInt(StreamType.Auth):
				return this.#recvAuth(reader, writable);
			case BigInt(StreamType.Probe):
				// This end's SETUP says it measures nothing.
				reader.release();
				return this.#refuse({ readable, writable });
			case BigInt(StreamType.Setup):
			case BigInt(StreamType.Route):
			case BigInt(StreamType.Goaway):
				throw violation("a control stream in the wrong direction");
		}
		const attached = this.#dispatch(type);
		const buffer = reader.release();
		if (!attached?.handler.bi) return this.#refuse({ readable, writable });
		attached.handler.bi({ type: Number(type), buffer, readable, writable });
	}

	/** The running service that owns a stream type or datagram context. */
	#dispatch(type: bigint): Attached | undefined {
		const id = serviceOf(type);
		const attached = id === undefined ? undefined : this.#attached.get(id);
		return attached?.abort.signal.aborted ? undefined : attached;
	}

	async #recvSetup(reader: Reader): Promise<void> {
		if (this.#seenSetup) throw violation("a second SETUP");
		this.#seenSetup = true;
		const body = await reader.message();
		if (!body) throw violation("a stream ended inside a message");
		const peer = decodeSetup(body);
		this.#peer.set(peer);
		for (const [id, { abort }] of this.#attached)
			if (!peer.services.has(id)) abort.abort(new ResetError(ResetCode.NotSupported));
		this.#ready.resolve(peer);
		if (await reader.chunk()) throw violation("more than a SETUP");
	}

	async #recvGoaway(reader: Reader): Promise<void> {
		if (this.#seenGoaway) throw violation("a second GOAWAY");
		this.#seenGoaway = true;
		const body = await reader.message();
		if (!body) throw violation("a stream ended inside a message");
		const goaway = decodeGoaway(body);
		if (await reader.chunk()) throw violation("more than a GOAWAY");
		this.#draining.set(goaway);
	}

	async #recvRoutes(reader: Reader): Promise<void> {
		let service: bigint | undefined;
		try {
			service = await reader.varint();
		} catch (err) {
			return unlessReset(err);
		}
		if (service === undefined) throw violation("a Route Stream for no service");
		const attached = this.#attached.values().find(({ service: { id } }) => BigInt(id) === service);
		if (!attached || attached.abort.signal.aborted) return reader.cancel(transportReason(ResetCode.NotSupported));
		if (attached.routed) throw violation("a second Route Stream for a service");
		attached.routed = true;
		const peer = await this.#ready.promise;
		if ((await reader.bytes(1)).bool() && !peer.routing) throw violation("routes from an edge");
		await attached.claims.read(reader, peer);
		// The peer finished it, which ends the service.
		attached.abort.abort(new ResetError(ResetCode.NotSupported));
	}

	/** Tell the peer what a credential of its own earns, for as long as that stands. */
	async #recvAuth(reader: Reader, writable: WritableStream<Uint8Array>): Promise<void> {
		if (++this.#auths > MAX_AUTH) throw new LinkError(CloseCode.TooManyRequests, "too many Auth Streams");
		const writer = writable.getWriter();
		// The peer may lose interest in the answer, which changes nothing here.
		const write = (bytes: Uint8Array) =>
			this.#spawn(patiently(writer.write(bytes), "an Auth Stream stalled").catch(unlessReset));
		let body: Decoder | undefined;
		try {
			body = await reader.message();
		} catch (err) {
			unlessReset(err);
		}
		if (!body || body.remaining > 0) {
			// Nothing here reads a credential, and a server's certificate already vouches for it.
			const refusal = { code: CloseCode.NotSupported, reason: "only the connection's own credential counts" };
			write(encodeAuthReply({ refusal }));
			writer.close().catch(() => {});
			reader.cancel(transportReason(ResetCode.Cancelled));
			this.#auths--;
			return;
		}
		const tell = () => write(encodeAuthReply({ grant: this.#issued.peek() }));
		tell();
		const dispose = this.#issued.subscribe(tell);
		// It stands until the peer stops the answers, or the link closes.
		const release = () => {
			dispose();
			this.#auths--;
		};
		void writer.closed.then(release, release);
		// Withdrawing the connection's own credential changes nothing it earns.
		const more = await reader.chunk().catch(unlessReset);
		if (more) throw violation("a second AUTH");
	}

	async #recvDatagrams(): Promise<void> {
		const reader = this.#transport.datagrams.readable.getReader();
		for (;;) {
			const { value, done } = await reader.read();
			if (done) return;
			// Those ahead of the peer's SETUP may be dropped, as may any other.
			if (!this.#peer.peek() || value.length === 0) continue;
			const datagram = new Decoder(value);
			const context = datagram.varint();
			this.#dispatch(context)?.handler.datagram?.(Number(context), datagram.rest());
		}
	}
}

/** What `grant` lets the peer do, checked to fit the one message that tells it. */
function issue(grant: Partial<Grant>): Grant {
	const issued = complete(grant);
	encodeAuthReply({ grant: issued });
	return issued;
}

function typed(type: number): Uint8Array {
	return new Encoder().varint(type).finish();
}

/** Let a stream's reset pass, and nothing else. */
function unlessReset(err: unknown): undefined {
	if (streamCode(err) === undefined) throw err;
}
