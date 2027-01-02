// One service's claims over a link: what this end serves, told where the peer asks and both grants
// allow, and what the peer serves, for whoever watches. An edge exchanges no routes.

import { Duration } from "@moq/clock";
import type { Getter } from "@moq/signals";
import { CloseCode, LinkError, ResetCode, streamCode, transportReason, violation } from "./error.ts";
import { concat, patiently, type Reader } from "./io.ts";
import { anyCovers, byteLength, checkPrefix, covers, heads, hidden, intersect, minimal, parts } from "./path.ts";
import {
	type ClaimInfo,
	checkIdentity,
	decodeRoute,
	encodeRoute,
	type PeerSetup,
	prefixSize,
	type Route,
} from "./wire.ts";

/** Prefixes one end asks for at most, and the bytes they take in one CLAIM_REQUEST. */
const MAX_PREFIXES = 1024;
const MAX_PREFIX_BYTES = 32_768;
/** What a peer may have live at once, as rs/kixel-net bounds it by default. */
const MAX_CLAIMS = 100_000;
const MAX_CLAIM_BYTES = 16 << 20;

/** How to claim a prefix. */
export interface ClaimOptions {
	/** Tells this claim from others of the same prefix, 1 to 256 bytes. Random by default. */
	identity?: string;
	/** A later run of the same `identity` has a higher one (default: 0). */
	epoch?: bigint;
	/** What it costs to reach, which ranks it among claims of equal priority (default: 0). */
	cost?: bigint;
	/** From -128 to 127, higher preferred (default: 0). */
	priority?: number;
}

/** A prefix claimed here, until it is closed. */
export interface Claim {
	/** Every path from here down. */
	readonly prefix: string;
	/** What tells it from other claims of the same prefix. */
	readonly identity: string;
	/** Withdraw it. */
	close(): void;
}

/** What the peer said of a claim it holds. */
export interface Seen {
	/**
	 * Where it was told: the claim itself, or the part of a broader one that a grant and a watch cover.
	 * It is above a watch's own prefix where a broader watch asked for it.
	 */
	readonly path: string;
	/** Every path the claim covers, which may be broader than `path`. */
	readonly prefix: string;
	/** What tells it from other claims of the same prefix. */
	readonly identity: string;
	/** A relay chose the identity, since its publisher named none. */
	readonly minted: boolean;
	/** A later run of the same publisher has a higher one. */
	readonly epoch: bigint;
	/** What it costs to reach, this link included. */
	readonly cost: bigint;
	/** Physical links to the publisher, this link included. */
	readonly hops?: number;
	/** Sum of minimum RTTs, including this link while measured by PROBE. */
	readonly minRtt?: Duration;
	/** From -128 to 127, higher preferred. */
	readonly priority: number;
	/** Its publisher, or a relay on the way, asked its peers to leave. */
	readonly draining: boolean;
	/** Nothing reaches it for now. */
	readonly unavailable: boolean;
}

/** A change to what a {@link Watch} covers. */
export type ClaimEvent =
	| {
			/** The claim is new, or stands otherwise than before. */
			readonly type: "live";
			/** The claim. */
			readonly claim: Seen;
	  }
	| {
			/** The claim is gone. */
			readonly type: "end";
			/** The claim, as last told. */
			readonly claim: Seen;
			/** It is out of reach or no longer granted, rather than withdrawn. */
			readonly lost: boolean;
	  }
	| {
			/** Every claim the peer held when it was asked has been told. */
			readonly type: "synced";
	  };

/** Hears of the claims beneath a prefix, until it is closed. */
export interface Watch {
	/** Every path from here down. */
	readonly prefix: string;
	/** Hear no more. */
	close(): void;
}

interface Own extends Claim {
	readonly info: ClaimInfo;
}

interface Watching extends Watch {
	readonly hidden: boolean;
	readonly hear: (event: ClaimEvent) => void;
}

/** What a link gives the claims of one of its services. Each set notifies of every write, changed or not. @internal */
export interface Context {
	/** Aborted once the link no longer runs the service. */
	readonly signal: AbortSignal;
	/** Where the peer may be told of claims. */
	readonly requests: Getter<readonly string[]>;
	/** Where the peer let this end claim. */
	readonly claims: Getter<readonly string[]>;
	/** Where the peer may claim. */
	readonly allowed: Getter<readonly string[]>;
}

/**
 * What this end claims for one service, and the claims of others it watches. It outlives the link it
 * is attached to, so what is claimed and watched carries over to the next.
 */
export class Claims {
	readonly #own = new Set<Own>();
	readonly #watches = new Set<Watching>();
	#session?: Session;

	/** Claim `prefix`, which its {@link Claim} withdraws. */
	claim(prefix: string, options: ClaimOptions = {}): Claim {
		const { identity = random(), epoch = 0n, cost = 0n, priority = 0 } = options;
		if (!Number.isInteger(priority) || priority < -128 || priority > 127)
			throw new RangeError(`a priority is from -128 to 127: ${priority}`);
		if (epoch < 0n || epoch >= 1n << 64n || cost < 0n || cost >= 1n << 62n)
			throw new RangeError("an epoch or cost past its range");
		const own: Own = {
			prefix: checkPrefix(prefix),
			identity: checkIdentity(identity),
			info: {
				epoch,
				cost,
				hops: 0,
				minRtt: Duration.ZERO,
				above: 0,
				unavailable: false,
				draining: false,
				priority,
			},
			close: () => {
				if (this.#own.delete(own)) this.#session?.tell(false);
			},
		};
		if (this.#own.values().some((other) => other.prefix === prefix && other.identity === identity))
			throw new Error(`already claimed: ${JSON.stringify(prefix)} as ${JSON.stringify(identity)}`);
		this.#own.add(own);
		this.#session?.tell(true);
		return own;
	}

	/**
	 * Call `hear` for each claim beneath `prefix`, now and as they change. Claims below a segment that
	 * starts with `.` are left out unless `hidden`.
	 */
	watch(prefix: string, hear: (event: ClaimEvent) => void, options: { hidden?: boolean } = {}): Watch {
		const watch: Watching = {
			prefix: checkPrefix(prefix),
			hidden: options.hidden ?? false,
			hear,
			close: () => {
				if (this.#watches.delete(watch)) this.#session?.ask();
			},
		};
		this.#watches.add(watch);
		try {
			asks(this.#watches);
		} catch (err) {
			this.#watches.delete(watch);
			throw err;
		}
		this.#session?.join(watch);
		return watch;
	}

	/** Exchange claims over a link, with one stream each way. @internal */
	attach(context: Context): Session {
		if (this.#session) throw new Error("a service runs on one link at a time");
		const session = new Session(context, this.#own, this.#watches);
		this.#session = session;
		context.signal.addEventListener(
			"abort",
			() => {
				this.#session = undefined;
				session.end();
			},
			{ once: true },
		);
		return session;
	}
}

/** 128 random bits as hex. */
function random(): string {
	const bytes = crypto.getRandomValues(new Uint8Array(16));
	return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/** The prefixes to ask the peer for so that every watch hears its claims, and whether of hidden ones too. */
function asks(watches: ReadonlySet<Watching>): Map<string, boolean> {
	const prefixes = minimal([...watches].map((watch) => watch.prefix));
	if (
		prefixes.length > MAX_PREFIXES ||
		prefixes.reduce((size, prefix) => size + prefixSize(prefix), 0) > MAX_PREFIX_BYTES
	)
		throw new RangeError("too many prefixes watched");
	const asks = new Map(prefixes.map((prefix) => [prefix, false]));
	for (const watch of watches) {
		const prefix = heads(watch.prefix).find((head) => asks.has(head)) ?? "";
		// A watch below another may name a hidden path itself, which the broader one leaves out.
		if (watch.hidden || hidden(prefix, watch.prefix)) asks.set(prefix, true);
	}
	return asks;
}

/** Whether `watch` hears of a claim told at `path`, which stands above it where a broader watch asked. */
function hears(watch: Watching, path: string): boolean {
	return covers(path, watch.prefix) || (covers(watch.prefix, path) && (watch.hidden || !hidden(watch.prefix, path)));
}

function keyOf(claim: { path: string; identity: string; minted: boolean }): string {
	return JSON.stringify([claim.path, claim.identity, claim.minted]);
}

function same(a: ClaimInfo, b: ClaimInfo): boolean {
	return (
		a.epoch === b.epoch &&
		a.cost === b.cost &&
		a.above === b.above &&
		a.priority === b.priority &&
		a.draining === b.draining &&
		a.unavailable === b.unavailable
	);
}

/** A live claim of the peer's. */
interface Held {
	readonly id: number;
	readonly key: string;
	readonly path: string;
	readonly size: number;
	/** The peer's baseline before adding this link. */
	upstream?: Duration;
	seen: Seen;
	/** A grant covers it, so watches heard of it. */
	told: boolean;
}

interface Asked {
	readonly path: string;
	readonly hidden: boolean;
	synced: boolean;
}

/** The claims of one service over one link. @internal */
export class Session {
	readonly #context: Context;
	readonly #own: ReadonlySet<Own>;
	readonly #watches: ReadonlySet<Watching>;

	// What the peer asks for and was told.
	readonly #prefixes = new Map<number, { path: string; hidden: boolean }>();
	#nextPrefix = 0;
	readonly #sent = new Map<string, { id: number; path: string; info: ClaimInfo }>();
	#nextClaim = 0;

	// What this end asks for and was told.
	readonly #asked = new Map<number, Asked>();
	#nextAsked = 0;
	#editing?: { remove: number[]; add: Asked[] };
	#answered = false;
	readonly #held = new Map<number, Held>();
	readonly #byKey = new Map<string, Held>();
	/** Claims an edit dropped whose prefix is asked for again, until the peer tells them again or does not. */
	readonly #stale = new Map<string, Seen>();
	#minRtt?: Duration;
	#nextHeld = 0;
	#bytes = 0;

	#out: Uint8Array[] = [];
	#wake = Promise.withResolvers<void>();
	#flushed = Promise.withResolvers<void>();

	constructor(context: Context, own: ReadonlySet<Own>, watches: ReadonlySet<Watching>) {
		this.#context = context;
		this.#own = own;
		this.#watches = watches;
		this.#flushed.resolve();
		const { signal, requests, claims, allowed } = context;
		const disposes = [
			requests.subscribe(() => this.tell(true)),
			claims.subscribe(() => this.tell(true)),
			allowed.subscribe(() => this.#permit()),
		];
		for (const dispose of disposes) signal.addEventListener("abort", dispose, { once: true });
		this.ask();
	}

	#send(route: Route): void {
		if (this.#out.length === 0) this.#flushed = Promise.withResolvers();
		this.#out.push(encodeRoute(route));
		this.#wake.resolve();
	}

	/** Write what there is to say, until the link no longer runs the service. */
	async write(stream: WritableStreamDefaultWriter<Uint8Array>): Promise<void> {
		const { signal } = this.#context;
		signal.addEventListener("abort", () => this.#wake.resolve(), { once: true });
		try {
			while (!signal.aborted) {
				await this.#wake.promise;
				this.#wake = Promise.withResolvers();
				if (this.#out.length === 0) continue;
				const [out, flushed] = [concat(this.#out), this.#flushed];
				this.#out = [];
				await patiently(stream.write(out), "a Route Stream stalled");
				flushed.resolve();
			}
		} finally {
			// Nothing waits on what is never written.
			this.#flushed.resolve();
		}
	}

	/** Take in what the peer says, until it ends the service. */
	async read(reader: Reader, peer: PeerSetup): Promise<void> {
		for (;;) {
			let next: Awaited<ReturnType<Reader["typed"]>>;
			try {
				next = await reader.typed();
			} catch (err) {
				if (err instanceof LinkError || streamCode(err) === undefined) throw err;
				throw violation("a Route Stream was reset");
			}
			if (this.#context.signal.aborted) {
				reader.cancel(transportReason(ResetCode.NotSupported));
				return;
			}
			if (!next) return;
			const route = decodeRoute(next.type, next.body);
			// Each answer waits for the last to leave, so a peer that reads none asks for no more.
			if (route.type === "request") await this.#flushed.promise;
			this.#recv(route, peer);
		}
	}

	#recv(route: Route, peer: PeerSetup): void {
		if (!this.#answered && route.type !== "ok" && route.type !== "request")
			throw violation("a message before the first CLAIM_OK");
		switch (route.type) {
			case "request":
				this.#request(route);
				return;
			case "ok":
				this.#ok();
				return;
			case "synced":
				this.#synced(route.prefix);
				return;
			case "start":
				this.#start(route, peer);
				return;
			case "update": {
				const held = this.#held.get(route.id);
				if (!held) throw violation("CLAIM_UPDATE for no such claim");
				if (route.info.above > parts(held.path).length) throw violation("a claim above the root");
				const previous = held.seen;
				held.upstream = route.info.minRtt;
				held.seen = see(previous, route.info, peer, this.#minRtt);
				const told = this.#visible(held.seen);
				const was = held.told;
				held.told = told;
				if (told) this.#hear({ type: "live", claim: held.seen });
				else if (was) this.#hear({ type: "end", claim: previous, lost: true });
				return;
			}
			case "end": {
				const held = this.#held.get(route.id);
				if (!held) throw violation("CLAIM_END for no such claim");
				this.#forget(held);
				if (held.told) this.#hear({ type: "end", claim: held.seen, lost: route.lost });
				return;
			}
		}
	}

	/** The peer edits what it asks for. */
	#request({ remove, add }: Extract<Route, { type: "request" }>): void {
		for (const id of remove) {
			const prefix = this.#prefixes.get(id);
			if (!prefix) throw violation("a CLAIM_REQUEST removes no such prefix");
			this.#prefixes.delete(id);
			// Both ends drop what it covered, with no word of it.
			for (const [key, { path }] of this.#sent) if (covers(prefix.path, path)) this.#sent.delete(key);
		}
		const added: number[] = [];
		for (const prefix of add) {
			added.push(this.#nextPrefix);
			this.#prefixes.set(this.#nextPrefix++, prefix);
		}
		const paths = [...this.#prefixes.values()].map((prefix) => prefix.path);
		if (paths.length > MAX_PREFIXES || paths.reduce((size, path) => size + prefixSize(path), 0) > MAX_PREFIX_BYTES)
			throw violation("too many requested prefixes");
		if (minimal(paths).length !== paths.length) throw violation("one requested prefix inside another");
		this.#send({ type: "ok" });
		this.tell(true);
		for (const prefix of added) this.#send({ type: "synced", prefix });
	}

	/** Bring what the peer was told in line with what this end claims, `lost` where a grant takes it away. */
	tell(lost: boolean): void {
		const show = this.#show();
		for (const [key, { id }] of this.#sent) {
			if (show.has(key)) continue;
			this.#sent.delete(key);
			this.#send({ type: "end", id, lost });
		}
		for (const [key, { path, identity, info }] of show) {
			const sent = this.#sent.get(key);
			if (!sent) {
				this.#sent.set(key, { id: this.#nextClaim++, path, info });
				this.#send({ type: "start", path, identity, minted: false, info });
			} else if (!same(sent.info, info)) {
				sent.info = info;
				this.#send({ type: "update", id: sent.id, info });
			}
		}
	}

	/** What the peer is to hold: each claim, or a broader one at every prefix it may hear of. */
	#show(): Map<string, { path: string; identity: string; info: ClaimInfo }> {
		const show = new Map<string, { path: string; identity: string; info: ClaimInfo }>();
		const regions = intersect(this.#context.requests.peek(), this.#context.claims.peek());
		for (const { path: asked, hidden: all } of this.#prefixes.values()) {
			const within = intersect([asked], regions);
			for (const own of this.#own) {
				for (const path of intersect([own.prefix], within)) {
					if (!all && hidden(asked, path)) continue;
					const above = parts(path).length - parts(own.prefix).length;
					const key = keyOf({ path, identity: own.identity, minted: false });
					const other = show.get(key);
					// The most specific of one identity speaks for it.
					if (!other || above < other.info.above)
						show.set(key, { path, identity: own.identity, info: { ...own.info, above } });
				}
			}
		}
		return show;
	}

	/** Ask the peer for what the watches cover, one edit at a time. */
	ask(): void {
		if (this.#editing || this.#context.signal.aborted) return;
		const want = asks(this.#watches);
		const remove: number[] = [];
		for (const [id, asked] of this.#asked) {
			if (want.get(asked.path) === asked.hidden) want.delete(asked.path);
			else remove.push(id);
		}
		if (remove.length === 0 && want.size === 0) return;
		const add = [...want].map(([path, hidden]) => ({ path, hidden, synced: false }));
		this.#editing = { remove, add };
		this.#send({ type: "request", remove, add });
	}

	/** A new watch hears what is held already. */
	join(watch: Watching): void {
		this.ask();
		for (const held of this.#held.values())
			if (held.told && hears(watch, held.path)) watch.hear({ type: "live", claim: held.seen });
		for (const seen of this.#stale.values()) if (hears(watch, seen.path)) watch.hear({ type: "live", claim: seen });
		// One wholly within what is synced waits for no answer.
		const asked = this.#asked.values().find((asked) => covers(asked.path, watch.prefix));
		const removing = this.#editing?.remove.some((id) => this.#asked.get(id) === asked);
		if (asked?.synced && !removing) watch.hear({ type: "synced" });
	}

	/** The unanswered edit takes effect here, for both ends. */
	#ok(): void {
		const editing = this.#editing;
		if (!editing) throw violation("CLAIM_OK answers no CLAIM_REQUEST");
		this.#editing = undefined;
		this.#answered = true;
		const gone = editing.remove.flatMap((id) => {
			const asked = this.#asked.get(id);
			this.#asked.delete(id);
			return asked ? [asked.path] : [];
		});
		for (const asked of editing.add) this.#asked.set(this.#nextAsked++, asked);
		if (gone.length > 0) {
			for (const held of [...this.#held.values()]) {
				if (!anyCovers(gone, held.path)) continue;
				this.#forget(held);
				if (!held.told) continue;
				// The peer tells it again beneath an added prefix, which is no news to a watch.
				if (editing.add.some((asked) => covers(asked.path, held.path))) this.#stale.set(held.key, held.seen);
				else this.#hear({ type: "end", claim: held.seen, lost: true });
			}
			for (const [key, seen] of this.#stale) {
				if ([...this.#asked.values()].some((asked) => covers(asked.path, seen.path))) continue;
				this.#stale.delete(key);
				this.#hear({ type: "end", claim: seen, lost: true });
			}
		}
		this.ask();
	}

	#synced(id: number): void {
		const asked = this.#asked.get(id);
		if (!asked || asked.synced) throw violation("SYNCED for no such prefix");
		asked.synced = true;
		for (const [key, seen] of this.#stale) {
			if (!covers(asked.path, seen.path)) continue;
			this.#stale.delete(key);
			this.#hear({ type: "end", claim: seen, lost: true });
		}
		for (const watch of [...this.#watches]) if (covers(asked.path, watch.prefix)) watch.hear({ type: "synced" });
	}

	#start(route: Extract<Route, { type: "start" }>, peer: PeerSetup): void {
		const { path, identity, minted, info } = route;
		if (![...this.#asked.values()].some((asked) => covers(asked.path, path)))
			throw violation("a claim outside every requested prefix");
		const key = keyOf(route);
		if (this.#byKey.has(key)) throw violation("two live claims of one path and Identity");
		const size = byteLength(path) + byteLength(identity);
		if (this.#held.size >= MAX_CLAIMS || this.#bytes + size > MAX_CLAIM_BYTES)
			throw new LinkError(CloseCode.TooManyRequests, "the peer sent too many claims");
		const seen = see({ path, identity, minted }, info, peer, this.#minRtt);
		const told = this.#visible(seen);
		const held: Held = { id: this.#nextHeld++, key, path, size, seen, upstream: info.minRtt, told };
		this.#held.set(held.id, held);
		this.#byKey.set(key, held);
		this.#bytes += size;
		if (!told) return;
		this.#stale.delete(key);
		this.#hear({ type: "live", claim: seen });
	}

	#forget(held: Held): void {
		this.#held.delete(held.id);
		this.#byKey.delete(held.key);
		this.#bytes -= held.size;
	}

	/** A claim at the hop limit keeps its ID in case an update shortens the path. */
	#visible(seen: Seen): boolean {
		return (seen.hops === undefined || seen.hops <= 32) && anyCovers(this.#context.allowed.peek(), seen.path);
	}

	/** The existing link probe supplied a new baseline. */
	setMinRtt(minRtt?: Duration): void {
		this.#minRtt = minRtt;
		for (const held of this.#held.values()) {
			if (!held.upstream) continue;
			held.seen = { ...held.seen, minRtt: sum(held.upstream, minRtt) };
			if (held.told) this.#hear({ type: "live", claim: held.seen });
		}
	}

	/** What the peer may claim changed: tell of what it now covers, and take back the rest. */
	#permit(): void {
		const allowed = this.#context.allowed.peek();
		for (const held of [...this.#held.values()]) {
			const told = this.#visible(held.seen);
			if (held.told === told) continue;
			held.told = told;
			this.#hear(told ? { type: "live", claim: held.seen } : { type: "end", claim: held.seen, lost: true });
		}
		for (const [key, seen] of this.#stale) {
			if (anyCovers(allowed, seen.path)) continue;
			this.#stale.delete(key);
			this.#hear({ type: "end", claim: seen, lost: true });
		}
	}

	#hear(event: Exclude<ClaimEvent, { type: "synced" }>): void {
		for (const watch of [...this.#watches]) if (hears(watch, event.claim.path)) watch.hear(event);
	}

	/** The link no longer runs the service, so every claim over it is lost. */
	end(): void {
		const lost = [...this.#held.values()].filter((held) => held.told).map((held) => held.seen);
		lost.push(...this.#stale.values());
		this.#held.clear();
		this.#byKey.clear();
		this.#stale.clear();
		for (const claim of lost) this.#hear({ type: "end", claim, lost: true });
	}
}

function sum(upstream?: Duration, link?: Duration): Duration | undefined {
	if (!upstream || !link) return undefined;
	return Duration.millis(Math.min(Number.MAX_SAFE_INTEGER, upstream.asMillis() + link.asMillis()));
}

/** A claim as this end counts it, this link's cost and priority included. */
function see(
	claim: Pick<Seen, "path" | "identity" | "minted">,
	{ above, epoch, cost, priority, draining, unavailable, hops, minRtt }: ClaimInfo,
	peer: PeerSetup,
	link?: Duration,
): Seen {
	const { path, identity, minted } = claim;
	const segments = parts(path);
	return {
		path,
		prefix: segments.slice(0, segments.length - above).join("/"),
		identity,
		minted,
		epoch,
		cost: cost + peer.cost,
		hops: hops === undefined ? undefined : hops + 1,
		minRtt: sum(minRtt, link),
		priority: Math.min(priority, peer.priority),
		draining,
		unavailable,
	};
}
