// Lite-07: what the peer sends on its Announce Stream as a publisher, and the prefixes this
// session asks it for on its own.
//
// Every `routes()` reader of the session shares the one stream. The session asks the peer only
// for the covering set of what its readers want, no prefix at or below another, edited in place
// one ANNOUNCE_REQUEST at a time, and each reader is fed from the claims the stream carries,
// presented under the reader's own prefix as the peer would present them to a request for it.
//
// This node is an endpoint: it declares no Node ID, so the peer sends it claims and never routes.
// Each claim is one identity's at a path, with what the peer's own reader shows of it: its cost,
// how far above the path it was made, and whether a route still reaches it.

import { type Dispose, type GetPromise, type Getter, race } from "@moq/signals";
import type * as announce from "../announced.ts";
import type { Grant } from "../auth.ts";
import type { Goaway } from "../connection/goaway.ts";
import type { BroadcastCache } from "../consume.ts";
import { error, ProtocolViolation, peerEnded } from "../error.ts";
import { Cost, routesEqual, WireRoute } from "../hop.ts";
import type * as Identity from "../identity.ts";
import { arrival, bestOfTier, coveringPrefixes, type Filed, hiddenBelow, overlapping } from "../internal.ts";
import * as Path from "../path.ts";
import { type Filing, Front, Ranking } from "../ranking.ts";
import { SlotMap, type Slots } from "../util/limits.ts";
import {
	type Add,
	type AnnounceBroadcast,
	AnnounceHistory,
	type Claim,
	requestFits,
	requestParts,
} from "./announce.ts";
import type { Version } from "./version.ts";

/** What a `routes()` reader asked for. */
export interface Request {
	/** The prefix the reader lists: claims at or beneath it. */
	prefix: Path.Valid;
	/** Also report claims with a `.`-prefixed segment below the prefix. */
	hidden: boolean;
	/** Also report claims above the prefix, whose subtree covers it. */
	covering: boolean;
	/** Report each identity's claim at a path rather than the best one. */
	claims: boolean;
}

/** What the session's route layer is built on. */
export interface Session {
	quic: WebTransport;
	version: Version;
	consumes: BroadcastCache;
	/** The session's announce cap: one slot per live claim. */
	slots: Slots;
	/** The session's budget for the bytes of its claims' paths. */
	bytes: Slots;
	/** Rank a route last once the peer sent GOAWAY. */
	drained(route: WireRoute): WireRoute;
	/** What crossing this link adds to a claim's cost, once known. */
	cost(): Promise<Cost>;
	/** This link's rank, which every claim through it carries at most. */
	priority: number;
	goaway?: GetPromise<Goaway>;
	/** Our grant: the peer answers a prefix wider than what it lets us subscribe to region by region. */
	grant?: Getter<Grant | undefined>;
	/** Send one message on this session's Announce Stream. */
	send(msg: AnnounceBroadcast): Promise<void>;
}

/** One reader, and what it was last told of each path. */
interface Reader extends Request {
	announced: announce.Producer;
	/** What each path reports, by identity with `claims` and otherwise under `undefined`. */
	reported: Map<Path.Valid, Map<Identity.Valid | undefined, WireRoute>>;
}

/** Readers sharing a prefix. The first hidden reader widens the request, the last to leave narrows it. */
interface Scope {
	prefix: Path.Valid;
	readers: Set<Reader>;
	hidden: number;
	/** The claims shown at the prefix itself: each filed at or above it, ranked as a consume of
	 * the prefix ranks them. */
	root?: { front: Front<bigint>; readers: number };
}

/** A prefix this session asked the peer for, by its Prefix ID. */
interface Asked {
	path: Path.Valid;
	hidden: boolean;
	/** The peer answered the ANNOUNCE_REQUEST adding it, so its stream may name it. */
	state: "pending" | "live" | "synced";
}

/** One live claim the peer sent, by its Announce ID. */
interface Live {
	/** Relative to the session, or undefined when it resolves to no path this node can hold,
	 * which the claim then never has. */
	path?: Path.Valid;
	identity: Identity.Valid;
	claim: Claim;
	/** Whether the claim's run, its epoch and how far above its path it is, was ever told
	 * available. A run first told unavailable is not there: nothing can serve it. */
	taken: boolean;
	/** Who the claim is filed under in the consume cache. */
	owner: object;
	/** What the claim is ranked as, renewed whenever the consume cache takes it as new. */
	ref: object;
	/** The bytes of its path, charged to the session's budget while it lives. */
	bytes: number;
}

// The most a claim at `path` can be above it: a claim above the session's root covers the whole
// of what the peer shows. Mirrors rs/moq-net.
const checkAbove = (path: Path.Valid, above: bigint) => {
	if (above > BigInt(Path.parts(path).length))
		throw new ProtocolViolation(`a claim at ${path} cannot be ${above} segments above it`);
};

/** The claims a lite-07 session's peer sends, shared by every reader of the session. */
export class Routed {
	#session: Session;
	#scopes = new Map<Path.Valid, Scope>();
	#matching?: ReturnType<typeof overlapping<Scope>>;
	/** The prefixes asked of the peer. */
	#asked = new Map<bigint, Asked>();
	/** The prefixes asked, indexed until #asked next changes. */
	#askedRegions?: Regions;
	/** Prefixes in effect on the peer's stream, changed only by ANNOUNCE_OK. */
	#active = new Set<Path.Valid>();
	/** Synced requests surviving the edit, indexed by path and hidden visibility. */
	#ready = new Map<Path.Valid, boolean>();
	#desired?: Map<Path.Valid, boolean>;
	/** Grant certified by the last OK, minus subsequent revocations. */
	#covered?: Path.Prefixes;
	/** What the grant shows beyond what #covered certifies, indexed. */
	#widening = new Regions([]);
	/** The widening's regions before and after the last grant change: the readers whose SYNCED it can move. */
	#rewidened: Path.Valid[] = [];
	#nextPrefix = 0n;
	/** One edit at a time, from collecting synchronous changes through ANNOUNCE_OK. */
	#editing?: { kind: "collecting" } | { kind: "sent"; remove: Set<bigint>; add: bigint[]; grant?: Path.Prefixes };
	/** The peer finished its stream: it answers nothing more. */
	#finished = false;
	/** This side finished its stream: it asks for nothing more. */
	#silent = false;
	/** The grant showed a reader more since the last edit: the next goes even when it changes
	 * nothing, since its ANNOUNCE_OK follows what the change shows under a wider prefix. */
	#regranted = false;
	/** What our grant lets us subscribe to, as last seen. */
	#granted?: Path.Prefixes;

	// Each live claim holds one of the session's announce slots.
	#claims: SlotMap<bigint, Live>;
	// An unavailable claim still occupies its identity even before it enters the ranking.
	#identities = new Map<Path.Valid, Set<Identity.Valid>>();
	// The claims shown at each path, ranked as a reader beneath the path shows them.
	#byPath = new Map<Path.Valid, Ranking<bigint>>();
	#history = new AnnounceHistory();

	// What crossing this link costs, known before the first claim arrives.
	#cost?: Cost;

	// Set once the session lets go of its claims, which then show nothing anew.
	#closing = false;
	#stopDrain?: Dispose;
	#stopGrant?: Dispose;

	constructor(session: Session) {
		this.#session = session;
		this.#claims = new SlotMap(session.slots);
		// A draining peer ranks its claims last from the GOAWAY itself.
		this.#stopDrain = session.goaway?.changed(() => this.#drain());
		this.#granted = session.grant?.peek()?.subscribe;
		this.#covered = this.#granted;
		this.#stopGrant = session.grant?.subscribe(() => this.#ask(false));
	}

	// A subscriber can attach a reader or a queued announce can change a claim before
	// the GOAWAY waiter runs. Drain the whole ranking before replay or mutation.
	#drain(): void {
		if (this.#closing || !this.#stopDrain || this.#session.goaway?.peek() === undefined) return;
		this.#stopDrain();
		this.#stopDrain = undefined;
		// As one change, so a path its claims cover never passes through another route: every
		// claim re-ranked before any reader of a path they share is told.
		this.#session.consumes.batch(() => {
			const touched = new Set<Path.Valid>();
			for (const [id, live] of this.#claims) {
				const path = this.#file(id, live, false);
				if (path !== undefined) touched.add(path);
			}
			for (const path of touched) this.#touch(path, false);
		});
	}

	// Note a grant change, read as it is set rather than when its listeners run, so a reader
	// attached between the two waits too. What it newly shows within a prefix asked may already be
	// in the peer's answer, unheard here: the next edit goes, since its answer follows the change,
	// and the readers there and any reader arriving before that answer wait for it. Elsewhere, and
	// on a narrowing, nothing new can arrive, and a reader stays synced. Mirrors rs/moq-net.
	#regrant(): void {
		const next = this.#session.grant?.peek()?.subscribe;
		const granted = this.#granted;
		if (next === granted || (next && granted?.equals(next))) return;
		this.#granted = next;
		if (next) {
			this.#covered = this.#covered?.intersect(next) ?? next;
			if (this.#editing?.kind === "sent") this.#editing.grant = this.#editing.grant?.intersect(next) ?? next;
		}
		const widened = this.#widening.paths;
		this.#widening = new Regions(gained(this.#covered, next));
		this.#rewidened = [...widened, ...this.#widening.paths];
		// Only the prefixes asked and the readers a region the grant now shows overlaps, found by
		// lookup, so a change elsewhere visits none of them.
		const regions = gained(granted, next);
		if (regions.length === 0) return;
		this.#askedRegions ??= new Regions(Array.from(this.#asked.values(), (asked) => asked.path));
		const asked = this.#askedRegions;
		if (regions.some((region) => asked.touches(region))) this.#regranted = true;
		for (const scope of this.#touching(regions)) {
			this.#regranted = true;
			for (const reader of scope.readers) reader.announced.behind();
		}
	}

	/** Feed `announced` what the stream carries for `request`, until its last consumer leaves. */
	attach(announced: announce.Producer, request: Request): void {
		if (this.#closing) {
			announced.close();
			return;
		}
		this.#drain();
		const reader: Reader = { ...request, announced, reported: new Map() };
		const { prefix, hidden } = request;
		let scope = this.#scopes.get(prefix);
		if (!scope) {
			scope = { prefix, readers: new Set(), hidden: 0 };
			this.#scopes.set(prefix, scope);
			this.#matching = undefined;
		}
		if (!reader.claims) {
			scope.root ??= { front: new Front(prefix, this.#byPath), readers: 0 };
			scope.root.readers++;
		}
		scope.readers.add(reader);
		if (hidden) scope.hidden++;
		// What the stream already carries shows before the reader counts as synced.
		const paths = new Set<Path.Valid>();
		for (const path of this.#byPath.keys()) {
			const at = presentedAt(reader, path);
			if (at !== undefined) paths.add(at);
		}
		for (const path of paths) this.#refresh(reader, path, false);
		this.#ask(scope.readers.size === 1 || (hidden && scope.hidden === 1));
		if ((this.#desired || this.#silent || this.#finished) && this.#answered(prefix)) announced.synced();
		void race([announced.closed]).then(() => {
			if (this.#closing) return;
			scope.readers.delete(reader);
			if (!reader.claims && scope.root && --scope.root.readers === 0) scope.root = undefined;
			if (hidden) scope.hidden--;
			if (scope.readers.size === 0) {
				this.#scopes.delete(prefix);
				this.#matching = undefined;
			}
			this.#ask(scope.readers.size === 0 || (hidden && scope.hidden === 0));
		});
	}

	// The covering set of what the readers want: no prefix at or below another. A prefix asks for
	// hidden claims when a reader beneath it does, or sits behind a hidden segment itself.
	#wanted(): Map<Path.Valid, boolean> {
		const wanted = new Map<Path.Valid, boolean>();
		for (const [prefix, scope] of this.#scopes) {
			let top = prefix;
			for (const above of coveringPrefixes(prefix)) if (this.#scopes.has(above)) top = above;
			const hidden = scope.hidden > 0 || hiddenBelow(top, prefix);
			wanted.set(top, (wanted.get(top) ?? false) || hidden);
		}
		// The whole set has to fit one request: past that, everything is asked for at the root.
		if (!requestFits(wanted.keys(), this.#session.version)) {
			const hidden = [...wanted].some(([prefix, hidden]) => hidden || hiddenBelow(Path.empty(), prefix));
			return new Map([[Path.empty(), hidden]]);
		}
		return wanted;
	}

	// Sending the first reader alone would cost every sibling a second round trip.
	// Keep only the current demand and fold the rest of this turn into one edit.
	#ask(changed: boolean): void {
		if (this.#finished || this.#silent || this.#closing) return;
		const previous = this.#granted;
		this.#regrant();
		if ((changed || previous !== this.#granted) && this.#desired) {
			if (changed) this.#desired = undefined;
			// Reconsider deferred SYNCEDs once per burst even if the wire is busy: every reader's
			// after a demand change, and after a grant change only those its widening moved past.
			if (this.#editing?.kind === "sent") {
				const rewidened = changed ? undefined : this.#rewidened;
				queueMicrotask(() => this.#release(rewidened && this.#touching(rewidened)));
			}
		}
		if (this.#editing) return;
		if (!changed && !this.#regranted) return;
		this.#editing = { kind: "collecting" };
		queueMicrotask(() => this.#send());
	}

	#send() {
		if (this.#finished || this.#silent || this.#closing) return;
		this.#regrant();
		this.#desired ??= this.#wanted();
		const wanted = new Map(this.#desired);
		const remove: bigint[] = [];
		for (const [id, asked] of this.#asked) {
			if (wanted.get(asked.path) === asked.hidden) wanted.delete(asked.path);
			else {
				remove.push(id);
				this.#ready.delete(asked.path);
			}
		}
		if (remove.length === 0 && !wanted.size && !this.#regranted) {
			this.#editing = undefined;
			this.#release();
			return;
		}
		const add: Add[] = [...wanted].map(([prefix, hidden]) => ({ prefix, hidden }));
		this.#regranted = false;
		const added: bigint[] = [];
		for (const { prefix, hidden } of add) {
			const id = this.#nextPrefix++;
			this.#asked.set(id, { path: prefix, hidden, state: "pending" });
			this.#askedRegions = undefined;
			added.push(id);
		}
		this.#editing = { kind: "sent", remove: new Set(remove), add: added, grant: this.#granted };
		this.#release();
		console.debug(`announced: remove=${remove.join(",")} add=${add.map(({ prefix }) => prefix).join(",")}`);
		// However large, the edit goes whole, in as many messages as it takes. A peer that stopped
		// the stream is leaving, which the session's own handling of the stop ends these routes for.
		for (const part of requestParts(remove, add, this.#session.version)) {
			this.#session.send(part).catch((err: unknown) => {
				if (!peerEnded(this.#session.quic, err)) this.close(error(err));
			});
		}
	}

	// A late SYNCED can only certify the exact request current demand will keep.
	#answered(prefix: Path.Valid): boolean {
		if (this.#finished || this.#silent) return true;
		if (!this.#ready.size) return false;
		if (this.#widening.touches(prefix)) return false;
		this.#desired ??= this.#wanted();
		for (const path of coveringPrefixes(prefix)) {
			const hidden = this.#desired.get(path);
			if (hidden !== undefined) return this.#ready.get(path) === hidden;
		}
		return false;
	}

	// The reader scopes at, above, or beneath any of `regions`, each once.
	#touching(regions: readonly Path.Valid[]): Set<Scope> {
		this.#matching ??= overlapping(this.#scopes);
		const scopes = new Set<Scope>();
		for (const region of regions) for (const scope of this.#matching(region)) scopes.add(scope);
		return scopes;
	}

	#release(scopes: Iterable<Scope> = this.#scopes.values()) {
		if (this.#closing) return;
		for (const scope of scopes) {
			if (!this.#answered(scope.prefix)) continue;
			for (const reader of scope.readers) reader.announced.synced();
		}
	}

	/** This side finished its stream: the prefixes asked of the peer stay as they are. */
	silence(): void {
		this.#silent = true;
		this.#release();
	}

	/** The peer finished its stream: it is leaving, its claims go, and it answers nothing more. */
	finish(): void {
		this.#drain();
		this.#finished = true;
		for (const id of [...this.#claims.keys()]) this.#end(id, true);
		this.#release();
	}

	/** The session ended: every reader ends with `err`, and every claim goes. */
	close(err?: Error): void {
		if (this.#closing) return;
		this.#closing = true;
		this.#stopDrain?.();
		this.#stopGrant?.();
		for (const live of this.#claims.values()) {
			if (live.path !== undefined && live.taken) this.#session.consumes.withdraw(live.path, live.owner);
		}
		for (const live of this.#claims.values()) this.#session.bytes.release(live.bytes);
		this.#claims.clear();
		this.#identities.clear();
		this.#byPath.clear();
		const scopes = this.#scopes;
		this.#scopes = new Map();
		this.#matching = undefined;
		this.#ready.clear();
		for (const scope of scopes.values()) {
			for (const reader of scope.readers) reader.announced.close(err);
		}
	}

	#claim(id: bigint): Live {
		const found = this.#claims.get(id);
		if (!found) throw new ProtocolViolation(`unknown announce id ${id}`);
		return found;
	}

	// A claim through this session: its cost plus this link's; ranked below every available claim
	// while the peer or a node on its way drains, then by the lowest priority on its way, this
	// link's included; and unavailable while no route reaches it.
	#candidate(live: Live, claim: Claim): WireRoute {
		if (this.#cost === undefined) throw new Error("a claim before the link was priced");
		return this.#session.drained(
			WireRoute.normalize({
				identity: live.identity,
				epoch: claim.epoch,
				cost: Cost.charged(claim.cost, this.#cost),
				claimed: true,
				priority: Math.min(this.#session.priority, claim.priority),
				above: claim.above,
				draining: claim.draining || undefined,
				available: !claim.unavailable,
			}),
		);
	}

	// Whether `live` is shown: at a path this node can hold, on a run that was told available.
	#shown(live: Live): live is Live & { path: Path.Valid } {
		return live.path !== undefined && live.taken;
	}

	// Bring what the session shows of the claim `id` in line with `live`, which `was` shown or
	// not before the change. `restart` marks another epoch, whose consumes subscribe fresh, and
	// `lost` a claim let go rather than withdrawn.
	#serve(id: bigint, live: Live, restart: boolean, lost: boolean, was = this.#shown(live)) {
		const path = this.#file(id, live, restart, was);
		if (path !== undefined) this.#touch(path, lost, live.identity);
	}

	// File the claim `id` as `live` in the rankings and the consume cache, telling no reader;
	// returns the path whose readers must be told, unless nothing changed.
	#file(id: bigint, live: Live, restart: boolean, was = this.#shown(live)): Path.Valid | undefined {
		const path = live.path;
		if (path === undefined) return;
		const consumes = this.#session.consumes;
		this.#matching ??= overlapping(this.#scopes);
		let filed = this.#byPath.get(path);
		if (this.#shown(live)) {
			// A claim shown anew or restarted ranks as the newest; a re-price keeps its place, as
			// the consume cache does. See mostSpecific.
			if (!was || restart) live.ref = {};
			const route = this.#candidate(live, live.claim);
			const filing = { prefix: path, depth: Path.parts(path).length, arrival: arrival(live.ref), route };
			if (!filed) {
				filed = new Ranking(path);
				this.#byPath.set(path, filed);
			}
			filed.set(id, filing);
			// Shown too at the root of each reader the path covers.
			for (const scope of this.#matching(path)) {
				if (Path.hasPrefix(path, scope.prefix)) scope.root?.front.update(live.identity);
			}
			consumes.announce(path, live.owner, route, restart);
		} else if (was) {
			filed?.delete(id);
			if (filed?.size === 0) this.#byPath.delete(path);
			for (const scope of this.#matching(path)) {
				if (Path.hasPrefix(path, scope.prefix)) scope.root?.front.update(live.identity);
			}
			consumes.withdraw(path, live.owner);
		} else {
			return;
		}
		return path;
	}

	// The claim `id` is gone: its publisher withdrew it unless `lost`.
	#end(id: bigint, lost: boolean) {
		const live = this.#claim(id);
		this.#history.end(id);
		if (live.path !== undefined) {
			const identities = this.#identities.get(live.path);
			identities?.delete(live.identity);
			if (!identities?.size) this.#identities.delete(live.path);
		}
		this.#claims.delete(id);
		this.#session.bytes.release(live.bytes);
		const was = this.#shown(live);
		live.taken = false;
		this.#serve(id, live, false, lost, was);
	}

	// Report to `reader` the best claim at `path`, or with `claims` each identity's, and each
	// one's end. A change to one claim changes only its identity's pick, so with `claims` and
	// `only` just that identity's is reported. `lost` marks the claims leaving as let go rather
	// than withdrawn, so they go offline rather than ending.
	#refresh(reader: Reader, path: Path.Valid, lost: boolean, only?: Identity.Valid) {
		const { announced } = reader;
		if (announced.closed.peek() !== undefined) return;
		// At the reader's own prefix, the same pick a consume of `path` makes from the cache: each
		// claim at or above it, ranked where it is filed, and shown as the peer presents a claim
		// covering more than a requested prefix. Beneath it, the best claim filed at `path`, as the
		// origin's listing shows each row: each carries its Above, so the reader holds every filing.
		const root = path === reader.prefix;
		const filings = root ? [...coveringPrefixes(path)] : [path];
		const scoped = reader.claims && only !== undefined;
		const now = new Map<Identity.Valid | undefined, WireRoute>();
		if (visible(reader, path)) {
			if (!reader.claims) {
				const best = (root ? this.#scopes.get(path)?.root?.front : this.#byPath.get(path))?.best();
				if (best) now.set(undefined, this.#presented(best, path));
			} else {
				const identities = scoped
					? [only]
					: new Set(filings.flatMap((at) => [...(this.#byPath.get(at)?.identities() ?? [])]));
				// Each identity's pick, as a consume pinned to it makes.
				for (const identity of identities) {
					const own: Filed<Filing & { key: bigint }>[] = [];
					for (const at of filings) {
						for (const row of this.#byPath.get(at)?.of(identity, path) ?? []) {
							// Newest first at each filing, as mostSpecific numbers them.
							own.push({ ...row, order: -row.arrival, candidate: row });
						}
					}
					const best = bestOfTier(path, own)?.candidate;
					if (best) now.set(identity, this.#presented(best, path));
				}
			}
		}

		const prev = reader.reported.get(path) ?? new Map<Identity.Valid | undefined, WireRoute>();
		// Arrivals first, so a reader sees a claim replaced rather than the path gone between.
		for (const [key, next] of now) {
			const was = prev.get(key);
			if (was && routesEqual(was, next)) continue;
			const event: announce.RouteEvent =
				was && (was.identity !== next.identity || was.epoch !== next.epoch)
					? { prefix: path, kind: "restart", route: next, old: was, lost }
					: { prefix: path, kind: was ? "update" : "start", route: next };
			console.debug(`announced: broadcast=${path} ${event.kind} identity=${next.identity}`);
			announced.append(event);
		}
		for (const [key, was] of scoped ? [[only, prev.get(only)] as const] : prev) {
			if (!was || now.has(key)) continue;
			console.debug(`announced: broadcast=${path} active=false lost=${lost}`);
			announced.append({ prefix: path, kind: lost ? "offline" : "end", route: was });
		}
		if (scoped) {
			const next = now.get(only);
			if (next) prev.set(only, next);
			else prev.delete(only);
		}
		const reported = scoped ? prev : now;
		if (reported.size > 0) reader.reported.set(path, reported);
		else reader.reported.delete(path);
	}

	// How the claim filed as `row` is shown at `path`: that many segments more above it than
	// where it is filed, so a claim exactly there still outranks it.
	#presented(row: Filing & { key: bigint }, path: Path.Valid): WireRoute {
		const by = BigInt(Path.parts(path).length - row.depth);
		if (by === 0n) return row.route;
		const live = this.#claim(row.key);
		return this.#candidate(live, { ...live.claim, above: live.claim.above + by });
	}

	// Report the claims at `path` to every reader it shows under: at the path itself for a reader
	// above it, and at the reader's own prefix for one below. With `only`, the claim that changed
	// carries that identity.
	#touch(path: Path.Valid, lost: boolean, only?: Identity.Valid) {
		this.#matching ??= overlapping(this.#scopes);
		for (const scope of this.#matching(path)) {
			for (const reader of scope.readers) {
				const at = Path.hasPrefix(reader.prefix, path) ? path : reader.prefix;
				this.#refresh(reader, at, lost, only);
			}
		}
	}

	#requested(path: Path.Valid): boolean {
		for (const prefix of coveringPrefixes(path)) if (this.#active.has(prefix)) return true;
		return false;
	}

	// ANNOUNCE_OK: the last edit takes effect on the peer's stream. Both ends drop every claim
	// within a prefix it removed, and the peer tells again what an added prefix covers.
	#ok() {
		const editing = this.#editing;
		if (editing?.kind !== "sent") throw new ProtocolViolation("ANNOUNCE_OK with no ANNOUNCE_REQUEST unanswered");
		this.#editing = undefined;
		const removed: Path.Valid[] = [];
		for (const id of editing.remove) {
			const asked = this.#asked.get(id);
			if (asked) {
				this.#ready.delete(asked.path);
				this.#active.delete(asked.path);
				removed.push(asked.path);
			}
			this.#asked.delete(id);
			this.#askedRegions = undefined;
		}
		// Whether a prefix in effect before the edit survives it: the peer's claims within one stay.
		const survives = this.#active.size > 0;
		for (const id of editing.add) {
			const asked = this.#asked.get(id);
			if (!asked) throw new Error("an added prefix");
			asked.state = "live";
			this.#active.add(asked.path);
		}
		if (removed.length > 0) {
			for (const [id, live] of [...this.#claims]) {
				const { path } = live;
				// A claim whose path could not be resolved lies in a prefix this side cannot name.
				// The peer may still hold it, and ends it by its id, so it goes only when no earlier
				// prefix is left for it to lie in.
				const within = path === undefined ? !survives : removed.some((prefix) => Path.hasPrefix(prefix, path));
				// The peer never ended it: it only stopped telling this session.
				if (within) this.#end(id, true);
			}
		}
		this.#covered = editing.grant;
		this.#widening = new Regions(gained(this.#covered, this.#granted));
		// What the readers want may have moved while the peer answered.
		this.#send();
	}

	/**
	 * Apply one message the peer sent on its Announce Stream as a publisher. Once the peer left,
	 * whatever it still sends about the claims that ended with it is moot.
	 */
	async receive(msg: AnnounceBroadcast): Promise<void> {
		if (this.#closing || this.#finished) return;
		this.#drain();
		switch (msg.status) {
			case "ok":
				this.#ok();
				break;
			case "synced": {
				const asked = this.#asked.get(msg.prefix);
				if (!asked || asked.state === "pending")
					throw new ProtocolViolation(`SYNCED for unknown Prefix ID ${msg.prefix}`);
				if (asked.state === "synced")
					throw new ProtocolViolation(`duplicate SYNCED for Prefix ID ${msg.prefix}`);
				asked.state = "synced";
				if (this.#editing?.kind === "sent" && this.#editing.remove.has(msg.prefix)) break;
				this.#ready.set(asked.path, asked.hidden);
				// A grant may have changed before its signal callback ran.
				this.#ask(false);
				this.#matching ??= overlapping(this.#scopes);
				this.#release(this.#matching(asked.path));
				break;
			}
			case "request":
				// The peer's own request is answered by the publisher half.
				break;
			case "start": {
				if (!this.#active.size) throw new ProtocolViolation("claim without an acknowledged prefix");
				// Every claim, and every change to one, arrives after the first start.
				this.#cost ??= await this.#session.cost();
				if (this.#closing || this.#finished) return;
				// Every claim's path is relative to the session, whichever requested prefix it lies in.
				const path = this.#history.start(msg);
				const id = this.#history.next - 1n;
				if (path === undefined) console.warn(`refusing a claim: claim=${id} reason=path`);
				else {
					checkAbove(path, msg.claim.above);
					if (!this.#requested(path))
						throw new ProtocolViolation(`claim outside requested prefixes: ${path}`);
					if (this.#identities.get(path)?.has(msg.identity))
						throw new ProtocolViolation(`${path} claimed twice for one identity`);
				}
				const live: Live = {
					path,
					identity: msg.identity,
					claim: msg.claim,
					taken: false,
					owner: {},
					ref: {},
					bytes: path === undefined ? 0 : Path.byteLength(path),
				};
				this.#claims.set(id, live);
				// A few bytes naming a base can resolve to a long path, so what it holds is
				// charged by the path, not by the message.
				try {
					this.#session.bytes.acquire(live.bytes);
				} catch (err) {
					this.#claims.delete(id);
					throw err;
				}
				if (path !== undefined) {
					const identities = this.#identities.get(path) ?? new Set<Identity.Valid>();
					identities.add(msg.identity);
					this.#identities.set(path, identities);
				}
				live.taken = !msg.claim.unavailable;
				this.#serve(id, live, false, false, false);
				break;
			}
			case "change": {
				const live = this.#claim(msg.id);
				if (live.path !== undefined) checkAbove(live.path, msg.claim.above);
				const was = this.#shown(live);
				const run = live.claim.epoch !== msg.claim.epoch || live.claim.above !== msg.claim.above;
				const restart = live.claim.epoch !== msg.claim.epoch;
				live.claim = msg.claim;
				// The bit counts only on a run this node already holds: another run is taken once
				// it is told available, and the one held before it is lost.
				live.taken = run ? !msg.claim.unavailable : live.taken || !msg.claim.unavailable;
				this.#serve(msg.id, live, restart, true, was);
				break;
			}
			case "endedId":
				this.#end(msg.id, msg.lost ?? false);
				break;
			case "skipped":
			case "active":
			case "update":
			case "ended":
				// Lite-07 names every claim's identity, ends one by its Announce ID, and decoding
				// refuses an unknown type, which only lite-06 skips.
				throw new ProtocolViolation(`${msg.status} announcement on lite-07`);
		}
	}
}

// Whether `reader` reports a claim at `path`. A path holding a `*` is kept on record but never
// reported: no origin accepts one, and an older subscriber would read it as a wildcard.
function visible(reader: Reader, path: Path.Valid): boolean {
	const matches = Path.hasPrefix(reader.prefix, path) || (reader.covering && Path.hasPrefix(path, reader.prefix));
	return matches && !path.includes("*") && (reader.hidden || !hiddenBelow(reader.prefix, path));
}

// Where `reader` is shown a claim at `path`: there when it lies within the reader's prefix, at
// the prefix itself when it covers more, and nowhere otherwise.
function presentedAt(reader: Reader, path: Path.Valid): Path.Valid | undefined {
	if (Path.hasPrefix(reader.prefix, path)) return path;
	return Path.hasPrefix(path, reader.prefix) ? reader.prefix : undefined;
}

/** A set of paths, indexed for whether a path lies at, above, or beneath one, without a scan of them. */
class Regions {
	readonly paths: readonly Path.Valid[];
	readonly #index?: ReturnType<typeof overlapping<object>>;

	constructor(paths: Path.Valid[]) {
		this.paths = paths;
		if (paths.length > 0) this.#index = overlapping(new Map(paths.map((path) => [path, {}])));
	}

	touches(path: Path.Valid): boolean {
		return this.#index !== undefined && !this.#index(path).next().done;
	}
}

// The prefixes holding what the grant `next` shows that `before` did not: each of its prefixes
// `before` does not cover, less any too long for a path, which covers nothing a peer could name.
// Empty for a narrowing. Mirrors rs/moq-net's `Permit::beyond`.
function gained(before: Path.Prefixes | undefined, next: Path.Prefixes | undefined): Path.Valid[] {
	if (!before) return [];
	if (!next) return [Path.empty()];
	return next
		.toArray()
		.filter((prefix) => !before.matches(prefix.text))
		.map((prefix) => prefix.text as Path.Valid)
		.filter((region) => Path.check(region) === undefined);
}
