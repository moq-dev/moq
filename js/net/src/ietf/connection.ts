import { Duration, type Instant, now, sleep } from "@moq/clock";
import { type GetPromise, type Getter, Once, race, Signal } from "@moq/signals";
import * as announce from "../announced.ts";
import type * as Auth from "../auth.ts";
import { AuthSession } from "../auth_session.ts";
import type { Audience } from "../bandwidth.ts";
import type * as Broadcast from "../broadcast.ts";
import { diagnosticsOf, recordOrDebug } from "../connection/diagnostics.ts";
import { DirectBroadcasts } from "../connection/direct.ts";
import type { Goaway } from "../connection/goaway.ts";
import type { Carried, SessionProps } from "../connection/handshake.ts";
import type { Liveness } from "../connection/liveness.ts";
import type { Session } from "../connection/session.ts";
import { detect, type Probe, type Stats, transportStats } from "../connection/stats.ts";
import { type Transport, transportOf } from "../connection/transport.ts";
import {
	ConnectTimeout,
	closeError,
	closeReason,
	error,
	fromClose,
	ProtocolViolation,
	peerEnded,
	SETUP_CLOSE_GRACE,
	SessionCode,
	Session as SessionError,
	StreamCode,
	StreamError,
	sessionCause,
	sessionClosed,
} from "../error.ts";
import { Cost, type Hop, randomHop } from "../hop.ts";
import { IMPLEMENTATION } from "../implementation.ts";
import type { Consumer as OriginConsumer } from "../origin.ts";
import * as Path from "../path.ts";
import { type Reader, Readers, type Stream, Writer } from "../stream.ts";
import { Count } from "../util/count.ts";
import { MAX_DISCOVERY_STREAMS, Slots } from "../util/limits.ts";
import { withTimeout } from "../util/timeout.ts";
import { after } from "../util/timer.ts";
import { Budget } from "../util/yield.ts";
import { registerWire } from "../wire.ts";
import * as Cluster from "./cluster.ts";
import { IetfSessionCode, type RequestKind } from "./error.ts";
import { Fetch, FetchHeader } from "./fetch.ts";
import { GoAway } from "./goaway.ts";
import * as Message from "./message.ts";
import { Group } from "./object.ts";
import { buildSetup, decodePeerSetup, type PeerSetup } from "./peer.ts";
import { Publish } from "./publish.ts";
import { PublishNamespace } from "./publish_namespace.ts";
import { Publisher } from "./publisher.ts";
import { malformed, refuse } from "./request_stream.ts";
import { NativeSession } from "./session.ts";
import { Setup } from "./setup.ts";
import { Subscribe, SubscribeUpdate } from "./subscribe.ts";
import { SUBSCRIBE_TRACKS_ID, SubscribeNamespace } from "./subscribe_namespace.ts";
import { Subscriber } from "./subscriber.ts";
import { MalformedAuthToken } from "./token.ts";
import { TrackStatusRequest } from "./track.ts";
import { type IetfVersion, Version, versionName } from "./version.ts";

/** Shared by every session, so many reading GOAWAYs at once still yield. */
const goawayBudget = new Budget();

// The PADDING stream type (draft-18+): bytes a peer sends to probe for bandwidth.
const PADDING = 0x132b3e28n;

/** Where a session is: open, delivering what it owes before it closes, or closed. */
/** `leaving` is open but draining at this side's own request; see the wire view's `leave`. */
type Phase = { kind: "open" } | { kind: "leaving" } | { kind: "closing"; done: Promise<void> } | { kind: "closed" };

/**
 * Represents a connection to a MoQ server using moq-transport protocol.
 *
 * @internal
 */
export class Connection implements Session {
	#phase: Phase = { kind: "open" };
	// The URL of the connection.
	readonly url: URL;

	// The negotiated protocol version.
	readonly version: string;

	// The wire transport this session runs over.
	readonly transport: Transport;

	/** moq-transport has no PROBE, so this stays empty; see {@link Session.probe}. */
	readonly probe: Getter<Probe> = new Signal<Probe>({});

	/** The peer's liveness, on a transport that probes it; see {@link Session.liveness}. */
	readonly liveness: Getter<Liveness> | undefined;

	/** Our tokens, which requests carry; see {@link Session.auth}. */
	get auth(): Auth.Handle {
		return this.#auth.handle;
	}

	// Our tokens, for the requests that carry them.
	#auth: AuthSession;

	// The established WebTransport session.
	#quic: WebTransport;

	// Whether this side opened the session. Only a server may name a redirect, and only
	// the dialing side reports a publication its grant does not cover.
	#client: boolean;

	// `next` is one past the highest Request ID the peer has used, of its parity: a client's are
	// even, a server's odd. A draft-18 GOAWAY of ours names it as the cutoff, freezing it.
	#peerIds: { kind: "open" | "frozen"; next: bigint };

	// Opens request streams and allocates request IDs.
	#session: NativeSession;

	// Module for contributing tracks.
	#publisher: Publisher;

	// Module for distributing tracks.
	#subscriber: Subscriber;

	// Broadcasts consumed directly, shared per path and ended with the session.
	#direct = new DirectBroadcasts();

	// The received unidirectional streams still being read, which a closing session drains.
	#unis = new Set<Promise<void>>();
	// Unclassified streams and FETCH handlers can still deliver a missing join head.
	#possibleHeads = new Count();

	// Bidi request handlers the peer opened that may still be running while the session closes.
	#bidis = new Set<Promise<void>>();

	// Our Hop ID, advertised in our SETUP and used to detect loops in peer announcements.
	#selfHop: Hop;

	// Our link price, declared in our SETUP and winning over the peer's RELAY_COST.
	#cost?: Cost;

	// Whether the peer's single SETUP stream has been claimed (either pre-read or on the wire).
	#setupSeen: boolean;

	// What the peer's SETUP declared, or undefined if the session closed before it arrived.
	#peerSetup = Promise.withResolvers<PeerSetup | undefined>();
	#peerSetupSettled = false;

	// Our outgoing SETUP stream writer, kept open for GOAWAY and monitored for peer STOP_SENDING.
	#setupWriter = Promise.withResolvers<Writer | undefined>();

	// Deferred outgoing SETUP parameters when constructed without a pre-read control stream.
	#pendingSetup?: { implementation: string; token?: SessionProps["token"]; cost?: Cost };

	// Disarms the connect deadline once the peer's deferred SETUP arrives or the session ends.
	#disarmSetupTimeout?: () => void;

	// The peer's GOAWAY, read off its SETUP stream.
	#goaway = new Once<Goaway>();

	// Set by the peer's GOAWAY or our own leaving, whichever comes first: either way the session
	// is going, so its routes rank as draining and its readers move to a replacement's.
	#departing = new Once<Goaway>();

	// What the session carries in either direction, and the announce requests owed their initial set.
	#work = new Count();
	#announcing = new Count();
	/** The SUBSCRIBE_NAMESPACEs the peer holds. */
	#discoveries = new Slots(MAX_DISCOVERY_STREAMS, { reason: "too many namespace subscriptions" });

	// How the session ended: `fromClose` of the transport's close, settled after auth lets go of it.
	#closed = new Once<Error | null>();

	#peerImplementation = Promise.withResolvers<string | undefined>();

	/** The implementation the peer advertised; see {@link Session.peerImplementation}. */
	readonly peerImplementation = this.#peerImplementation.promise;

	/**
	 * Creates a new Connection instance.
	 * @param url - The URL of the connection
	 * @param quic - The WebTransport session
	 * @param control - The SETUP stream, which then carries GOAWAY
	 * @param version - The negotiated protocol version
	 * @param solicit - What the peer's SETUP declared (undefined when it declared nothing)
	 * @param cluster - The Hop IDs the SETUP exchange settled, on the versions that negotiate them
	 * @param early - Uni streams that arrived before the peer's SETUP
	 *
	 * @internal
	 */
	constructor({
		url,
		quic,
		control,
		version,
		client,
		publish,
		solicit,
		hidden = false,
		activeCount = false,
		cluster,
		handle,
		early = [],
		peerImplementation,
		liveness,
		linkCost,
		cost,
		priority = 0,
		carry,
		token,
		implementation,
		setupDeadline,
		audience,
	}: {
		url: URL;
		quic: WebTransport;
		/** The pre-read SETUP stream (tests), or omitted to exchange SETUP asynchronously. */
		control?: Stream;
		version: IetfVersion;
		/** Whether this peer initiated the session, selecting the even request-ID space. */
		client: boolean;
		/** The origin whose broadcasts are served to the peer. Omit to publish nothing. */
		publish?: OriginConsumer;
		/** What the peer declared about being solicited. `undefined` means it declared nothing. */
		solicit?: boolean;
		/** Whether the peer understands the HIDDEN parameter (MoQ Hidden). */
		hidden?: boolean;
		/** Whether both SETUPs declared MoQ Active Count. */
		activeCount?: boolean;
		/**
		 * The Hop IDs this session declared (MoQ Cluster). `undefined` on a version that
		 * cannot negotiate the extension, as is a `peer` the peer never declared.
		 */
		cluster?: Cluster.Hops;
		/** The auth handle to build the session on, or undefined for one of its own. */
		handle?: Auth.Handle;
		/** Uni streams that arrived before the peer's SETUP, type unread. */
		early?: Reader[];
		/** The implementation the peer's SETUP advertised, read before the session starts. */
		peerImplementation?: string;
		/** The peer's liveness, on a transport that probes it; see {@link Session.liveness}. */
		liveness?: Getter<Liveness>;
		/** What crossing this link costs, which the SETUP exchange settled. Defaults to free. */
		linkCost?: Cost;
		/** Our price for this link, declared as RELAY_COST in our SETUP and winning over the peer's. */
		cost?: Cost;
		/** This link's rank, which every route the peer sends carries. Defaults to 0. */
		priority?: number;
		/** What this dialer's requests carry as the session credential. */
		carry?: Carried;
		/** The connection credential our SETUP carries (clients only). */
		token?: SessionProps["token"];
		/** The implementation our SETUP advertises; defaults to this library's, empty sends nothing. */
		implementation?: string;
		/** Connect deadline covering a deferred peer SETUP (client moq-transport). */
		setupDeadline?: { at: Instant; limit: Duration };
		/** The connection whose allocator counts the subscriptions this session serves. */
		audience?: Audience;
	}) {
		this.liveness = liveness;
		this.url = url;
		this.version = versionName(version);
		this.transport = transportOf(quic);
		detect(this, quic);
		this.#quic = quic;
		this.#client = client;
		this.#cost = cost;
		this.#selfHop = cluster?.self ?? randomHop();
		this.#peerIds = { kind: "open", next: client ? 1n : 0n };

		this.#session = new NativeSession(quic, version, client);

		if (control) {
			this.#setupSeen = true;
			this.#resolvePeerSetup({
				solicit,
				hidden,
				activeCount,
				cluster,
				linkCost: linkCost ?? Cost.zero,
				peerImplementation,
			});
			this.#setupWriter.resolve(control.writer);
			// The SETUP stream only carries GOAWAY from here on.
			void this.#runGoAway(control.reader, version, control.writer);
		} else {
			this.#setupSeen = false;
			this.#pendingSetup = {
				implementation: implementation ?? IMPLEMENTATION,
				token,
				cost,
			};
			// Keep the caller's connect deadline armed until the server's SETUP arrives so a
			// silent server that never answers SETUP still fails with ConnectTimeout.
			if (client && setupDeadline) {
				const remaining = setupDeadline.at.since(now());
				this.#disarmSetupTimeout = after(remaining, () => {
					if (this.#peerSetupSettled || this.#phase.kind === "closed") return;
					this.#setClosed(new ConnectTimeout(setupDeadline.limit));
					this.#close({ code: SessionCode.Timeout, reason: "SETUP timed out" });
				});
			}
		}

		// What the peer's connection credential earns by default: publishing anything to us,
		// since we consume on demand, and subscribing to whatever we publish.
		this.#auth = new AuthSession({
			requests: true,
			peerGrant: {
				publish: Path.Prefixes.all(),
				subscribe: publish ? Path.Prefixes.all() : new Path.Prefixes(),
			},
			handle,
			draining: () => this.#goaway.peek() !== undefined || this.#phase.kind !== "open",
			// Without a pre-read peer SETUP, the server's SETUP is what accepts our connection credential.
			awaiting: client && !control,
		});
		// Each request also carries the session credential, for a peer that reads tokens only there.
		if (client && carry) this.#auth.carry(carry.token, carry.pinned);
		// Left before anything observes the close, so a successor on the same handle never
		// finds this session still active.
		const leave = () => {
			this.#auth.close();
			this.#resolvePeerSetup(undefined);
			this.#setupWriter.resolve(undefined);
		};
		void quic.closed.then(leave, leave);
		void quic.closed.then(
			(info) => this.#setClosed(fromClose(info)),
			(err: unknown) => this.#setClosed(error(err)),
		);

		this.#auth.violated.subscribe((err) => {
			if (err) this.#violated(err);
		});

		this.#publisher = new Publisher({
			quic: this.#quic,
			session: this.#session,
			publish,
			requiresSolicitation: solicit ?? false,
			hidden,
			activeCount,
			cluster,
			peerSetup: this.#peerSetup.promise,
			grant: this.#auth.scope,
			auth: this.#auth,
			audience,
			work: this.#work,
		});
		this.#goaway.changed((goaway) => {
			if (goaway && this.#departing.peek() === undefined) this.#departing.set(goaway);
		});
		this.#subscriber = new Subscriber({
			session: this.#session,
			quic,
			cluster,
			hidden,
			peerSetup: this.#peerSetup.promise,
			goaway: this.#departing,
			liveness,
			work: this.#work,
			announcing: this.#announcing,
			grant: this.#auth.scope,
			auth: this.#auth,
			link: { cost: linkCost ?? Cost.zero, priority },
		});
		registerWire(this, {
			consume: (path) => this.#subscriber.consume(path),
			// SOLICIT only governs unsolicited advertisements.
			exclusive: true,
			// No message ends the peer's routes before its close.
			onPeerLeaving: () => () => {},
			leave: () => {
				if (this.#phase.kind !== "open") return;
				this.#phase = { kind: "leaving" };
				if (this.#departing.peek() === undefined) this.#departing.set({ uri: "" });
				if (!client) return;
				// Only draft 18 can tell the peer a cutoff. Later drafts keep serving new requests
				// until the replacement takes over, as Rust does.
				let requestId: bigint | undefined;
				if (version === Version.DRAFT_18) {
					requestId = this.#peerIds.next;
					this.#peerIds = { kind: "frozen", next: requestId };
				}
				const msg = new GoAway({ newSessionUri: "", requestId });
				// The session may close before SETUP finishes or before the peer reads the drain signal.
				void this.#setupWriter.promise
					.then((writer) => {
						if (!writer || this.#phase.kind === "closed") return;
						return Message.write(writer, GoAway.id, msg, version);
					})
					.catch((err: unknown) => console.debug("failed to send GOAWAY:", err));
			},
			work: this.#work,
			announcing: this.#announcing,
			auth: this.#auth,
		});

		void this.closed.then(() => this.#direct.end());
		void this.#run(early);
	}

	#setClosed(value: Error | null): void {
		if (this.#closed.peek() === undefined) this.#closed.set(value);
	}

	#resolvePeerSetup(peer: PeerSetup | undefined): void {
		if (this.#peerSetupSettled) return;
		this.#peerSetupSettled = true;
		this.#disarmSetupTimeout?.();
		this.#disarmSetupTimeout = undefined;
		this.#peerSetup.resolve(peer);
		this.#peerImplementation.resolve(peer?.peerImplementation);
	}

	// On native WebTransport, a browser can surface a closing session's streams as code-0
	// resets before CONNECTION_CLOSE arrives. Wait briefly for `quic.closed` before closing
	// locally so a local PROTOCOL_VIOLATION or clean close never overwrites the peer's code
	// (such as Unauthorized).
	async #peerClosing(): Promise<boolean> {
		const disarm = new AbortController();
		try {
			const outcome = await race([
				this.#quic.closed.then(
					() => "closed" as const,
					() => "closed" as const,
				),
				sleep(SETUP_CLOSE_GRACE, { signal: disarm.signal }).then(() => "open" as const),
			]);
			return outcome === "closed";
		} finally {
			disarm.abort();
		}
	}

	/** Snapshot the transport's counters; see {@link Session.stats}. */
	async stats(): Promise<Stats> {
		return transportStats(this.#quic);
	}

	/** Consume a named broadcast directly over this session without discovery; see {@link Session.consumeBroadcast}. */
	consumeBroadcast(path: Path.Valid | string): Broadcast.Consumer {
		const valid = Path.from(path);
		return this.#direct.consume(valid, () => this.#subscriber.consumeDirect(valid));
	}

	/** Withdraw announcements and wait up to one second for delivery before closing. */
	close(): Promise<void> {
		switch (this.#phase.kind) {
			case "open":
			case "leaving": {
				const done = withTimeout(
					this.#publisher.withdraw(),
					Duration.secs(1),
					"session close timed out",
				).finally(() => this.abort());
				this.#phase = { kind: "closing", done };
				return done;
			}
			case "closing":
				return this.#phase.done;
			case "closed":
				return Promise.resolve();
		}
	}

	/** End the session immediately without waiting for delivery. */
	abort(): void {
		this.#close();
	}

	// A local failure aborts tracks immediately. An ordinary close drains buffered groups in #run.
	#close(fatal?: { code: SessionCode; reason: string; cause?: Error }) {
		if (this.#phase.kind === "closed") return;
		this.#phase = { kind: "closed" };

		this.#resolvePeerSetup(undefined);
		this.#setupWriter.resolve(undefined);
		if (fatal) this.#subscriber.close(new SessionError(fatal.code, fatal));
		this.#publisher.close();
		this.#auth.close();

		// Before the session, whose own close would send a clean code first.
		try {
			this.#quic.close(fatal && { closeCode: fatal.code, reason: closeReason(fatal.reason) });
		} catch {
			// ignore
		}

		this.#session.close();
	}

	// The peer broke the protocol, so losing the stream is not enough: nothing stops it
	// repeating the violation on the next one.
	#violated(err: ProtocolViolation) {
		recordOrDebug(this.#quic, "session_failed", "protocol violation", err);
		this.#close({ code: err.code, reason: err.message, cause: err });
	}

	async #run(early: Reader[]): Promise<void> {
		const unis = this.#runUnis(early);
		const bidis = this.#runBidis();
		let fatal: Error | undefined;
		try {
			// All run together. runPublishNamespaces is a no-op when the peer asked to be
			// solicited; otherwise it pushes PUBLISH_NAMESPACE. A SUBSCRIBE_NAMESPACE stream
			// is filled either way. A NAMESPACE is discovery,
			// not a second route.
			const tasks = [bidis, unis, this.#runDatagrams(), this.#publisher.runPublishNamespaces()];
			if (this.#pendingSetup) tasks.push(this.#sendSetup(this.#pendingSetup));
			// Report a publication our grant never covers, once the peer has answered the
			// credential we presented at setup.
			if (this.#client) tasks.push(this.#publisher.runEnforce(this.#auth.setupAnswered(), this.#auth));
			await Promise.all(tasks);
		} catch (err) {
			fatal = await sessionCause(this.#quic, err);
			if (this.#phase.kind !== "closed") {
				const attempt = diagnosticsOf(this.#quic);
				if (attempt) attempt.record("session_failed", "fatal session error", err);
				else console.error("fatal error running connection", err);
			}
		} finally {
			this.#resolvePeerSetup(undefined);
			this.#setupWriter.resolve(undefined);
			// A graceful close owns the teardown while it drains. runPublishNamespaces is
			// a tracked withdrawal, so a failure in it ends this driver while close() is
			// still waiting on the sibling loops; closing here would drop their
			// withdrawals. close() aborts once its barrier settles or the deadline hits.
			const closeCause = fatal ?? (await closeError(this.#quic));
			if (this.#phase.kind !== "closing") this.#close();
			await unis.catch(() => {});
			// A group can itself be waiting on a join, so drain only possible heads first.
			while (!this.#possibleHeads.zero.peek()) await this.#possibleHeads.zero.changed();
			await this.#subscriber.drain(closeCause, this.#unis);
			// A peer request may itself be serving one of the received tracks.
			this.#subscriber.close(closeCause);
			await bidis.catch(() => {});
			await Promise.all(this.#bidis);
		}
	}

	// Open our SETUP uni stream, write SETUP, and keep it open for GOAWAY while watching for peer STOP_SENDING.
	async #sendSetup(params: { implementation: string; token?: SessionProps["token"]; cost?: Cost }): Promise<void> {
		const version = this.#session.version;
		const { msg } = buildSetup(params.implementation, {
			client: this.#client,
			token: params.token,
			cost: params.cost,
			self: this.#selfHop,
		});
		let writer: Writer;
		try {
			writer = await Writer.open(this.#quic, { version });
			await Message.write(writer, Setup.id, msg, version);
		} catch (err) {
			this.#setupWriter.resolve(undefined);
			if (this.#phase.kind === "closed" || sessionClosed(err)) return;
			if (peerEnded(this.#quic, err) && (await this.#peerClosing())) return;
			throw err;
		}
		this.#setupWriter.resolve(writer);
		const stopped = writer.closed.then(
			() => ({ kind: "stopped" as const, err: undefined }),
			(err: unknown) => ({ kind: "stopped" as const, err }),
		);
		const closed = this.#quic.closed.then(
			() => ({ kind: "closed" as const }),
			() => ({ kind: "closed" as const }),
		);
		const outcome = await race([stopped, closed]);
		if (outcome.kind !== "stopped" || this.#phase.kind === "closed") return;
		if (sessionClosed(outcome.err)) return;
		if (peerEnded(this.#quic, outcome.err) && (await this.#peerClosing())) return;
		this.#violated(new ProtocolViolation("control stream stopped"));
	}

	/** The paths announced at or beneath `prefix`, each present or absent; see {@link Session.announced}. */
	announced(prefix?: Path.Valid, options?: announce.Options): announce.Consumer {
		return announce.list(this.#subscriber.wireRoutes(prefix, options));
	}

	/** Coalesced route changes at or beneath `prefix`, for code that forwards routes. @internal */
	wireRoutes(prefix?: Path.Valid, options?: announce.RouteOptions): announce.WireRoutes {
		return this.#subscriber.wireRoutes(prefix, options);
	}

	// The handler owns the stream and may already have closed the session over a violation.
	#handed(task: Promise<void>): Promise<void> {
		return task.catch((err: unknown) => recordOrDebug(this.#quic, "stream_reset", "request handler", err));
	}

	/** Accepts request streams and dispatches them. */
	async #runBidis() {
		for (;;) {
			const stream = await this.#session.acceptBi();
			if (!stream) break;

			const task = this.#runBidi(stream).catch((err: unknown) => {
				stream.abort(err instanceof Error ? err : error(err));
				if (err instanceof ProtocolViolation) this.#violated(err);
				else recordOrDebug(this.#quic, "stream_reset", "incoming stream", err);
			});
			this.#bidis.add(task);
			void task.finally(() => this.#bidis.delete(task));
		}
	}

	/**
	 * Unified bidi stream dispatch. Reads typeId and routes to handler.
	 * Matches the lite module's runBidi pattern.
	 */
	async #runBidi(stream: Stream) {
		// Full width, so unknown types above 2^53 still reach protocol classification.
		const typeId = await stream.reader.u62();

		switch (typeId) {
			case BigInt(SubscribeNamespace.id): {
				const decoded = SubscribeNamespace.decode(stream.reader, this.#session.version);
				const msg = await this.#request(stream, "subscribe_namespace", decoded);
				if (!msg) break;
				if (!this.#discoveries.tryAcquire()) {
					await this.#handed(
						refuse(stream, this.#session.version, "subscribe_namespace", {
							condition: "excessive_load",
							reasonPhrase: "too many namespace subscriptions",
							retryable: true,
						}),
					);
					break;
				}
				try {
					await this.#handed(this.#publisher.runSubscribeNamespace(msg, stream));
				} finally {
					this.#discoveries.release();
				}
				break;
			}
			case BigInt(SubscribeUpdate.id): {
				// REQUEST_UPDATE (0x02) is a follow-up, not a valid initial message
				throw new ProtocolViolation("unexpected REQUEST_UPDATE as initial message");
			}
			// Publisher handles incoming requests
			case BigInt(Subscribe.id): {
				// Counted from dispatch, so a handover's idle check still waits for a request mid-decode.
				const done = this.#work.hold();
				try {
					const decoded = Subscribe.decode(stream.reader, this.#session.version);
					const msg = await this.#request(stream, "subscribe", decoded);
					if (msg) await this.#handed(this.#publisher.runSubscribe(msg, stream));
				} finally {
					done();
				}
				break;
			}
			case BigInt(SUBSCRIBE_TRACKS_ID): {
				// We list no tracks by PUBLISH, so each listing is refused on its own. Only its
				// Request ID is read; the rest of the body goes unread.
				const decoded = Message.decode(stream.reader, async (body) => {
					const requestId = await body.u62();
					await body.discard();
					return { requestId };
				});
				if (!(await this.#request(stream, "subscribe_namespace", decoded))) break;
				await this.#handed(
					refuse(stream, this.#session.version, "subscribe_namespace", {
						condition: "not_supported",
						reasonPhrase: "SUBSCRIBE_TRACKS is not supported",
					}),
				);
				break;
			}
			case BigInt(TrackStatusRequest.id): {
				const decoded = TrackStatusRequest.decode(stream.reader, this.#session.version);
				const msg = await this.#request(stream, "track_status", decoded);
				if (msg) await this.#handed(this.#publisher.runTrackStatusRequest(msg, stream));
				break;
			}
			case BigInt(Fetch.id): {
				const done = this.#work.hold();
				try {
					const decoded = Fetch.decode(stream.reader, this.#session.version);
					const msg = await this.#request(stream, "fetch", decoded);
					if (msg) await this.#handed(this.#publisher.runFetch(msg, stream));
				} finally {
					done();
				}
				break;
			}

			// Subscriber handles incoming notifications
			case BigInt(PublishNamespace.id): {
				const peer = await this.#peerSetup.promise;
				if (!peer) break;
				const decoded = PublishNamespace.decode(stream.reader, this.#session.version, {
					cluster: Cluster.negotiated(peer.cluster),
				});
				const msg = await this.#request(stream, "publish_namespace", decoded);
				if (!msg) break;
				await this.#handed(this.#subscriber.runPublishNamespace(msg, stream));
				break;
			}
			case BigInt(Publish.id): {
				const decoded = Publish.decode(stream.reader, this.#session.version);
				const msg = await this.#request(stream, "publish", decoded);
				if (msg) await this.#handed(this.#subscriber.runPublish(msg, stream));
				break;
			}

			default:
				throw new ProtocolViolation(`unknown bidi stream type: 0x${typeId.toString(16)}`);
		}
	}

	/**
	 * Finish decoding a request and admit its Request ID, refusing it instead when its
	 * AUTHORIZATION TOKENs repeat. Section 8.9 rejects that message rather than the session,
	 * unlike any other decode error.
	 *
	 * @returns undefined once refused.
	 */
	async #request<T extends { requestId: bigint }>(
		stream: Stream,
		kind: RequestKind,
		decoded: Promise<T>,
	): Promise<T | undefined> {
		let msg: T;
		try {
			msg = await decoded;
		} catch (err) {
			if (!(err instanceof MalformedAuthToken) || err.requestId === undefined) throw malformed(err, kind);
			if (await this.#admit(stream, kind, err.requestId)) await this.#refuseToken(stream, kind);
			return undefined;
		}
		return (await this.#admit(stream, kind, msg.requestId)) ? msg : undefined;
	}

	/**
	 * Admit a request the peer opened. Mirrors Rust's `Control::accept`: an ID of our parity
	 * closes the session, and one past the cutoff our GOAWAY named, if any, is refused.
	 *
	 * @returns false once refused.
	 */
	async #admit(stream: Stream, kind: RequestKind, requestId: bigint): Promise<boolean> {
		if (requestId % 2n !== this.#peerIds.next % 2n || requestId >= 1n << 62n) {
			throw new ProtocolViolation(`invalid peer request ID: ${requestId}`, {
				code: IetfSessionCode.InvalidRequestId,
			});
		}
		// Request streams can arrive out of order, so one below the cutoff can still finish.
		if (requestId < this.#peerIds.next) return true;
		if (this.#peerIds.kind === "frozen") {
			await refuse(stream, this.#session.version, kind, {
				condition: "going_away",
				reasonPhrase: "leaving",
				retryable: true,
			});
			return false;
		}
		this.#peerIds.next = requestId + 2n;
		return true;
	}

	/** Refuse a request MALFORMED_AUTH_TOKEN, ending its stream. Mirrors Rust's `token::reject`. */
	async #refuseToken(stream: Stream, kind: RequestKind) {
		await refuse(stream, this.#session.version, kind, {
			condition: "malformed_auth_token",
			reasonPhrase: "repeated AUTHORIZATION TOKEN",
		});
	}

	// A malformed OBJECT_DATAGRAM is the peer breaking the protocol, like an invalid stream type.
	async #runDatagrams() {
		try {
			await this.#subscriber.runDatagrams();
		} catch (err: unknown) {
			if (!(err instanceof ProtocolViolation)) throw err;
			this.#violated(err);
		}
	}

	/**
	 * Handles unidirectional streams for media delivery (groups).
	 */
	async #runUnis(early: Reader[]) {
		// Streams that beat the SETUP go first, in arrival order.
		for (const stream of early) this.#spawnUni(stream);

		const readers = new Readers(this.#quic, this.#session.version);
		for (;;) {
			const stream = await readers.next();
			if (!stream) break;
			this.#spawnUni(stream);
		}
	}

	#spawnUni(stream: Reader) {
		const classified = this.#possibleHeads.hold();
		const task = this.#runUni(stream, classified)
			.then(() => {
				stream.stop(new StreamError(StreamCode.Cancel, { message: "cancel" }));
			})
			.catch((err: unknown) => {
				// A peer resetting a stream it no longer wants to send is routine, not an error;
				// only a violation is, and that one closes the session with its code.
				stream.stop(err);

				// An unknown or invalid stream type MUST close the session, not just the stream.
				if (err instanceof ProtocolViolation) this.#violated(err);
				else recordOrDebug(this.#quic, "stream_reset", "incoming stream", err);
			});
		this.#unis.add(task);
		void task.finally(() => {
			classified();
			this.#unis.delete(task);
		});
	}

	async #runUni(stream: Reader, classified: () => void) {
		const version = this.#session.version;
		// Full width, so an unknown type past 2^53 is still classified rather than thrown.
		const type = await stream.u62();
		if (type !== BigInt(FetchHeader.type)) classified();

		// SUBGROUP_HEADER types match 0b0XX1XXXX; Group.decode validates the bits per draft.
		if (type <= 0xffn && (type & 0x90n) === 0x10n) {
			const header = await Group.decode(stream, version, Number(type));
			await this.#subscriber.handleGroup(header, stream);
			return;
		}

		// The receiver MUST discard padding. We read it to the end rather than cancel,
		// so a peer probing for bandwidth gets the throughput it is measuring.
		if (type === PADDING) {
			await stream.discard();
			return;
		}

		// The head of a join, answering our draft-18 joining FETCH or draft-22 fill.
		if (type === BigInt(FetchHeader.type)) {
			await this.#subscriber.handleFetch(stream);
			return;
		}

		// The peer's single SETUP stream, which then carries its GOAWAYs.
		if (type === BigInt(Setup.id)) {
			if (this.#setupSeen) throw new ProtocolViolation("duplicate SETUP");
			this.#setupSeen = true;
			let peer: PeerSetup;
			try {
				peer = await decodePeerSetup(stream, version, this.#client, this.#selfHop, this.#cost);
			} catch (err) {
				const raw = err instanceof ProtocolViolation ? err.cause : err;
				if (peerEnded(this.#quic, raw) && (await this.#peerClosing())) return;
				throw err;
			}
			this.#resolvePeerSetup(peer);
			this.#auth.accept();
			await this.#runGoAway(stream, version);
			return;
		}

		// Anything else is unknown, and a second SETUP is a violation too.
		throw new ProtocolViolation(`unknown uni stream type: 0x${type.toString(16)}`);
	}

	/**
	 * Reads GOAWAY from the SETUP stream.
	 *
	 * The session keeps serving after a GOAWAY so its groups in flight can finish while the
	 * caller migrates; only the stream ending closes it here, and any GOAWAY after the first is ignored.
	 */
	async #runGoAway(reader: Reader, version: IetfVersion, writer?: Writer) {
		try {
			const read = async () => {
				for (;;) {
					const done = await reader.done();
					if (done) throw new ProtocolViolation("control stream closed");

					const msg = await this.#readGoAway(reader, version).catch((err: unknown) => {
						throw malformed(err, "setup stream message");
					});
					// Only a server may name a new session.
					if (!this.#client && msg.newSessionUri !== "") {
						throw new ProtocolViolation("client GOAWAY names a new session");
					}
					if (this.#goaway.peek() === undefined) this.#goaway.set(msg.drain());
					// A peer may send any number of GOAWAYs, so reading them must not hold the host.
					const pause = goawayBudget.poll();
					if (pause !== undefined) await pause;
				}
			};
			if (writer) {
				const stopped = writer.closed.then(() => {
					throw new ProtocolViolation("control stream stopped");
				});
				await race([read(), stopped]);
			} else {
				await read();
			}
		} catch (err) {
			const raw = err instanceof ProtocolViolation ? err.cause : err;
			if (this.#phase.kind !== "closed" && !sessionClosed(err)) {
				if (peerEnded(this.#quic, raw) && (await this.#peerClosing())) return;
				this.#violated(
					err instanceof ProtocolViolation
						? err
						: new ProtocolViolation("control stream failed", { cause: err }),
				);
			}
		} finally {
			this.#close();
		}
	}

	// The setup stream carries nothing but GOAWAY after SETUP.
	async #readGoAway(reader: Reader, version: IetfVersion): Promise<GoAway> {
		const typeId = await reader.u53();
		if (typeId !== GoAway.id) {
			throw new ProtocolViolation(`unexpected message on setup stream: 0x${typeId.toString(16)}`);
		}
		return GoAway.decode(reader, version);
	}

	/** Settles with the peer's GOAWAY; see {@link Session.draining}. */
	get draining(): GetPromise<Goaway> {
		return this.#goaway;
	}

	/** Settles when the session closes, decoding the peer's close code; see {@link Session.closed}. */
	get closed(): GetPromise<Error | null> {
		return this.#closed;
	}
}

/** @internal Wire values checked against the protocol registry. */
export { PADDING };
