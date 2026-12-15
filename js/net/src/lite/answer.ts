// Lite-07: what this session sends on its Announce Stream as a publisher, answering the prefixes
// the peer asks for from this origin's own claims.
//
// A browser forwards nothing and declares no Node ID, so it sends claims and never routes: one
// per broadcast the peer is shown, at no cost. The peer edits its prefixes in place: each edit
// takes effect at the ANNOUNCE_OK answering it, where both ends drop every claim within a prefix
// it removed, and the answer then tells what the added prefixes cover.
//
// A prefix wider than our grant is answered region by region, as if the peer had asked for each
// granted region inside it: a claim above a region is presented at the region. A claim is shown
// where the grant covers some path beneath it. A grant change is answered before the ANNOUNCE_OK of
// the next edit.

import { type GetPromise, type Getter, race } from "@moq/signals";
import type { Grant } from "../auth.ts";
import { ProtocolViolation } from "../error.ts";
import type * as Identity from "../identity.ts";
import { coveringPrefixes, hiddenBelow, overlapping, presented, within } from "../internal.ts";
import * as Path from "../path.ts";
import { type Advertised, type Advertisements, type OriginConsumer, sameIdentity } from "../wire.ts";
import { type Add, type AnnounceBroadcast, type Claim, claimsEqual, ownClaim, requestFits } from "./announce.ts";
import type { AnnounceStream } from "./announce_stream.ts";
import type { Version } from "./version.ts";

/** What the session answers its peer from. */
export interface Publish {
	version: Version;
	/** The origin's claims, or undefined once it closed. */
	advertised: Getter<Advertisements | undefined>;
	/** The origin's scope, when the session publishes one. */
	origin?: Pick<OriginConsumer, "covers" | "shows" | "allowed" | "root">;
	/** Our grant: only what it lets us publish is announced. */
	grant?: Getter<Grant | undefined>;
	/** Resolves once the tokens this session presented at setup are answered, so nothing is
	 * announced before the grant it would be checked against. */
	ready: Promise<void>;
	/** Settles when the session starts leaving. */
	closing: GetPromise<true>;
	stream: AnnounceStream;
}

/** A prefix the peer asked for. */
interface Prefix {
	path: Path.Valid;
	hidden: boolean;
}

/** A claim the peer holds: its Announce ID, the broadcast it serves, and what it was sent. */
interface Sent {
	id: bigint;
	snap: Advertised;
	claim: Claim;
}

/** Answers the prefixes a lite-07 peer asks for. @internal */
export class Answer {
	#publish: Publish;
	/** The prefixes in effect, by Prefix ID. */
	#prefixes = new Map<bigint, Prefix>();
	#nextPrefix = 0n;
	/** The peer's edit not answered yet. */
	#request?: { remove: bigint[]; add: [bigint, Prefix][] };
	/** The ANNOUNCE_REQUESTs of an edit that continues: its removes and its adds so far. */
	#parts?: { remove: bigint[]; add: Add[] };
	/** The claims the peer holds, by their path from the session's root. */
	#live = new Map<Path.Valid, Sent>();
	#nextAnnounce = 0n;
	/** The session is leaving: nothing more is sent. */
	#withdrawn = false;
	#closed = false;

	// Anything that may change what the peer is owed marks the answer dirty and wakes the loop,
	// which alone writes. A change landing mid-sync leaves it dirty for the next pass.
	#dirty = true;
	#notify?: () => void;
	#running?: Promise<void>;

	constructor(publish: Publish) {
		this.#publish = publish;
	}

	#poke() {
		this.#dirty = true;
		this.#notify?.();
	}

	/** Whether the peer's edit continues in its next message, which must be its next ANNOUNCE_REQUEST. */
	continuing(): boolean {
		return this.#parts !== undefined;
	}

	/**
	 * ANNOUNCE_REQUEST: the peer edits the prefixes it asks for, over as many messages as `more`
	 * says. Returns the loop answering it, started by the first request and running until the
	 * session leaves.
	 */
	request(more: boolean, remove: bigint[], add: Add[]): Promise<void> {
		this.#running ??= this.#run();
		if (this.#withdrawn || this.#closed) return this.#running;
		// One edit at a time, so a peer that never reads its answers leaves one here beside the
		// one being answered.
		if (this.#request) throw new ProtocolViolation("ANNOUNCE_REQUEST before the last was answered");
		if (this.#parts) {
			remove = [...this.#parts.remove, ...remove];
			add = [...this.#parts.add, ...add];
			this.#parts = undefined;
		}
		const left = new Map(this.#prefixes);
		// Parts that could never make a valid edit fail before more of them pile up: their Adds
		// alone already pass the set's limit, or they remove more than the set holds.
		if (
			remove.length > left.size ||
			!requestFits(
				add.map(({ prefix }) => prefix),
				this.#publish.version,
			)
		)
			throw new ProtocolViolation("ANNOUNCE_REQUEST parts past the limit");
		if (more) {
			this.#parts = { remove, add };
			return this.#running;
		}
		for (const id of remove) {
			if (!left.delete(id)) throw new ProtocolViolation(`ANNOUNCE_REQUEST removes unknown Prefix ID ${id}`);
		}
		const set = new Set<Path.Valid>();
		for (const prefix of left.values()) set.add(prefix.path);
		for (const { prefix } of add) {
			if (set.has(prefix)) throw new ProtocolViolation(`ANNOUNCE_REQUEST adds ${prefix} twice`);
			set.add(prefix);
		}
		// No prefix in the set lies below another, and the whole set fits one message.
		for (const prefix of set) {
			for (const above of coveringPrefixes(prefix)) {
				if (above !== prefix && set.has(above))
					throw new ProtocolViolation(`ANNOUNCE_REQUEST nests ${prefix} below ${above}`);
			}
		}
		if (!requestFits(set, this.#publish.version)) throw new ProtocolViolation("ANNOUNCE_REQUEST set too large");
		// Each added prefix takes the next Prefix ID, in the order the edit names them.
		const added = add.map(({ prefix, hidden }): [bigint, Prefix] => [this.#nextPrefix++, { path: prefix, hidden }]);
		this.#request = { remove, add: added };
		this.#notify?.();
		return this.#running;
	}

	/** The session ended: stop answering. */
	close() {
		this.#closed = true;
		this.#notify?.();
	}

	async #run(): Promise<void> {
		const { advertised, grant, closing, ready } = this.#publish;
		// Woken by the origin's claims or our grant.
		const stops = [advertised, grant].map((source) => source?.subscribe(() => this.#poke()));
		try {
			const settled = ready.then(() => "ready" as const);
			if ((await race([settled, closing])) !== "ready") return;
			for (;;) {
				if (this.#closed) return;
				// The session is leaving: finishing the stream ends everything the peer was sent.
				if (closing.peek()) {
					this.#withdrawn = true;
					this.#live.clear();
					return;
				}
				const request = this.#request;
				if (request) {
					await this.#edit(request);
					continue;
				}
				if (this.#dirty) {
					await this.#sync();
					continue;
				}
				const woke = new Promise<void>((resolve) => {
					this.#notify = resolve;
				});
				await race([woke, closing]);
				this.#notify = undefined;
			}
		} finally {
			for (const stop of stops) stop?.();
		}
	}

	// Put the peer's request in effect: answer it, drop what the removed prefixes covered, tell
	// what the added ones cover, and close each added prefix's initial set.
	async #edit(request: { remove: bigint[]; add: [bigint, Prefix][] }) {
		// A grant change the peer may have seen before this edit is answered before it.
		if (this.#dirty) await this.#sync();
		const removed: Path.Valid[] = [];
		for (const id of request.remove) {
			const prefix = this.#prefixes.get(id);
			if (prefix) removed.push(prefix.path);
			this.#prefixes.delete(id);
		}
		// Both ends drop every claim the removed prefixes covered.
		for (const path of [...this.#live.keys()]) {
			if (removed.some((prefix) => Path.hasPrefix(prefix, path))) this.#live.delete(path);
		}
		for (const [id, prefix] of request.add) this.#prefixes.set(id, prefix);

		// Held until now, so an edit sent before this answer is refused rather than checked
		// against stale prefixes. Let go before the answer is written: the peer may send its
		// next edit the moment it reads it, which can be before the write returns here.
		this.#request = undefined;
		await this.#publish.stream.send({ status: "ok" });
		await this.#sync();
		const synced = request.add.map(([prefix]) => ({ status: "synced", prefix }) as const);
		if (synced.length > 0) await this.#publish.stream.send(...synced);
	}

	// Bring the claims the peer holds in line with the origin's.
	async #sync() {
		this.#dirty = false;
		const msgs = this.#changes();
		if (msgs.length > 0) await this.#publish.stream.send(...msgs);
	}

	// How the claims the peer holds differ from what the requested prefixes show it now.
	#changes(): AnnounceBroadcast[] {
		const { advertised, origin } = this.#publish;
		const table = origin ? advertised.peek() : undefined;
		const grant = this.#publish.grant?.peek();
		const granted = grant && regions(grant.publish);
		// The claims the peer is shown, by their path from the session's root: the table under each
		// prefix, less the hidden ones it did not ask for and whatever our grant does not let us publish.
		const latest = new Map<Path.Valid, Advertised>();
		// A claim is filed where its route serves the whole subtree, so it is shown where some path it
		// covers is in the handle's scope and our grant, if any, lets us publish it, as one at `a` serves
		// `a/b` though `a` itself is not granted. A claim from an exact handle serves only its paths, so
		// one of those must be in the handle's scope, as the older publishers check. Such a claim is not
		// shown at all for now: the peer would read it as serving every path beneath, and the claim
		// carries no limit to tell it otherwise. A broadcast serves only its own path anyway.
		const shows = (candidate: Advertised, path: Path.Valid) => {
			if (candidate.only && !candidate.exact) return false;
			if (origin && !origin.shows(path, candidate)) return false;
			const served = within(path, [origin?.allowed]);
			if (!grant) return served === undefined || served.size > 0;
			if (served === undefined) return grant.publish.overlaps(path);
			return served.toArray().some((prefix) => grant.publish.overlaps(prefix.text));
		};
		// Whether the advertisement a claim the peer holds came from is still in the table, as when
		// its presentation moved: the claim is lost to the peer rather than ended, since its publisher
		// never withdrew it. Another path's advertisement of the same identity proves nothing.
		// Indexed once per diff, and only when a claim leaves.
		let advertisements: Map<object, Set<Identity.Valid | undefined>> | undefined;
		const stillAdvertised = (sent: Sent) => {
			if (!advertisements) {
				advertisements = new Map();
				for (const candidates of table?.values() ?? []) {
					for (const snap of candidates) {
						const identities = advertisements.get(snap.ref) ?? new Set();
						identities.add(snap.route.identity);
						advertisements.set(snap.ref, identities);
					}
				}
			}
			return advertisements.get(sent.snap.ref)?.has(sent.snap.route.identity) ?? false;
		};
		// A shared stream may carry thousands of disjoint prefixes. Partition
		// the table once, preserving its order and copying covering claims to
		// every affected prefix. A single watch can read the table directly.
		const scoped = new Map<Path.Valid, Map<Path.Valid, readonly Advertised[]>>();
		if (table?.size && this.#prefixes.size > 1) {
			for (const prefix of this.#prefixes.values()) scoped.set(prefix.path, new Map());
			const matching = overlapping(scoped);
			for (const [path, claims] of table) {
				for (const scope of matching(path)) scope.set(path, claims);
			}
		}
		for (const prefix of this.#prefixes.values()) {
			if (!table?.size) break;
			const carries = (covered: Path.Valid) => prefix.hidden || !hiddenBelow(prefix.path, covered);
			for (const read of reads(prefix.path, granted)) {
				// A claim covering what is read from above keeps how many segments broader than it it is.
				for (const [suffix, snap] of presented(read, scoped.get(prefix.path) ?? table, carries, {
					root: origin?.root,
					keepAbove: true,
					shows,
				})) {
					latest.set(Path.join(read, suffix), snap);
				}
			}
		}

		const msgs: AnnounceBroadcast[] = [];
		const end = (path: Path.Valid, sent: Sent, lost: boolean) => {
			this.#live.delete(path);
			console.debug(`announce: broadcast=${path} active=false lost=${lost}`);
			msgs.push({ status: "endedId", id: sent.id, lost });
		};
		for (const [path, sent] of [...this.#live]) {
			// No longer granted, it is lost to the peer: its publisher never ended it.
			if (!latest.has(path)) end(path, sent, !shows(sent.snap, path) || stillAdvertised(sent));
		}
		for (const [path, snap] of latest) {
			const { identity, epoch, cost } = snap.route;
			if (identity === undefined) continue;
			// A claim above the session's root covers all of what the peer sees, so it is no more
			// above the path than the path is deep.
			const depth = BigInt(Path.parts(path).length);
			const above = snap.route.above ?? 0n;
			const claim = { ...ownClaim(epoch ?? 0n, above < depth ? above : depth), cost };
			const sent = this.#live.get(path);
			if (!sent || !sameIdentity(sent.snap, snap)) {
				this.#live.set(path, { id: this.#nextAnnounce++, snap, claim });
				console.debug(`announce: broadcast=${path} active=true identity=${identity}`);
				// Every claim's path is relative to the session, whichever prefix it answers.
				msgs.push({ status: "start", suffix: path, identity, claim });
				// Another identity is another claim, started before the one it replaces ends, so
				// the peer sees the broadcast restart rather than go.
				if (sent) msgs.push({ status: "endedId", id: sent.id, lost: false });
			} else if (!claimsEqual(sent.claim, claim)) {
				this.#live.set(path, { id: sent.id, snap, claim });
				msgs.push({ status: "change", id: sent.id, claim });
			} else {
				sent.snap = snap;
			}
		}
		return msgs;
	}
}

// The regions `prefixes` confine the peer to, or undefined when they allow every path: the
// prefixes themselves, already none within another. One too long or deep to be a path holds none.
// Mirrors rs/moq-net's `Permit::regions`.
function regions(prefixes: Path.Prefixes): Path.Valid[] | undefined {
	if (prefixes.matches(Path.empty())) return undefined;
	return prefixes
		.toArray()
		.map((prefix) => prefix.text as Path.Valid)
		.filter((region) => Path.check(region) === undefined);
}

// What answers the requested `prefix`: the prefix itself when a region holds it or nothing confines
// the peer, and otherwise each region inside it.
function reads(prefix: Path.Valid, granted: Path.Valid[] | undefined): Path.Valid[] {
	if (!granted || granted.some((region) => Path.hasPrefix(region, prefix))) return [prefix];
	return granted.filter((region) => Path.hasPrefix(prefix, region));
}
