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
import { affected, PathIndex, RouteCursor } from "../advertisements.ts";
import type { Grant } from "../auth.ts";
import { Cursor, changes, members } from "../auth_tally.ts";
import { ProtocolViolation } from "../error.ts";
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
	#grant = new Cursor();
	#matching = overlapping(new Map<Path.Valid, Prefix>());
	#cursor = new RouteCursor();
	#claims = new PathIndex();
	#regions = new PathIndex();
	// Live names belonging to each disjoint read, so losing one never scans its siblings.
	#byRead = new Map<Path.Valid, { prefix: Prefix; paths: Set<Path.Valid> }>();
	#full = true;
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
		// An empty edit orders the peer's OK after a regrant. It touches no requests.
		if (!more && !remove.length && !add.length) {
			this.#request = { remove, add: [] };
			this.#notify?.();
			return this.#running;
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
		const stops = [advertised.subscribe(() => this.#poke()), changes(grant)?.subscribe(() => this.#poke())];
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
		await this.#sync();
		if (!request.remove.length && !request.add.length) {
			this.#request = undefined;
			await this.#publish.stream.send({ status: "ok" });
			return;
		}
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
		this.#matching = overlapping(new Map(Array.from(this.#prefixes.values(), (prefix) => [prefix.path, prefix])));
		this.#full = true;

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
		const { gone, came } = this.#grant.read(this.#publish.grant, "publish");
		const grant = members(this.#publish.grant, "publish");
		const changed = this.#cursor.read(table);
		const full = this.#full || !changed;
		this.#full = false;
		if (!changed) {
			this.#claims = new PathIndex();
			for (const path of table?.keys() ?? []) this.#claims.set(path, true);
		} else {
			for (const path of changed) this.#claims.set(path, !!table?.has(path));
		}
		const previous = new Set<Path.Valid>();
		if (full) {
			this.#regions = new PathIndex();
			this.#byRead.clear();
		} else {
			for (const read of this.#reads(gone).keys()) {
				for (const path of this.#byRead.get(read)?.paths ?? []) previous.add(path);
				this.#byRead.delete(read);
				this.#regions.set(read, false);
			}
		}
		// The claims the peer is shown, by their path from the session's root: the table under each
		// prefix, less the hidden ones it did not ask for and whatever our grant does not let us publish.
		const latest = new Map<Path.Valid, Advertised>();
		// A claim is filed where its route serves the whole subtree, so it is shown where some path it
		// covers is in the handle's scope and our grant, if any, lets us publish it, as one at `a` serves
		// `a/b` though `a` itself is not granted. A claim from an exact handle is not shown at all for
		// now: the peer would read it as serving every path beneath, and the claim carries no limit to
		// tell it otherwise. A broadcast serves only its own path anyway.
		const shows = (candidate: Advertised, path: Path.Valid) => {
			if (candidate.only && !candidate.exact) return false;
			if (origin && !origin.shows(path)) return false;
			const served = within(path, [origin?.allowed]);
			if (!grant) return served === undefined || served.size > 0;
			if (served === undefined) return grant.overlaps(path);
			return served.toArray().some((prefix) => grant.overlaps(prefix.text));
		};
		// Whether the advertisement a claim the peer holds came from is still in the table, as when
		// its presentation moved: the claim is lost to the peer rather than ended, since its publisher
		// never withdrew it. Another path's advertisement of the same identity proves nothing.
		// A claim's filings are fixed, and only a covering filing could have supplied this path.
		const stillAdvertised = (path: Path.Valid, sent: Sent) => {
			for (const prefix of coveringPrefixes(path)) {
				if (table?.get(prefix)?.some((snap) => snap.ref === sent.snap.ref && sameIdentity(snap, sent.snap)))
					return true;
			}
			return false;
		};
		// New reads need every overlapping claim. Existing reads need just the affected suffixes.
		const reads = this.#reads(full ? this.#grant.held.values() : came);
		const touched = new Map<Path.Valid, Path.Valid[]>();
		if (!full) {
			for (const path of changed) {
				for (const read of this.#regions.overlap(path)) {
					const paths = touched.get(read);
					if (paths) paths.push(path);
					else touched.set(read, [path]);
				}
			}
		}
		for (const [read, prefix] of reads) {
			this.#regions.set(read, true);
			this.#byRead.set(read, { prefix, paths: new Set() });
		}
		for (const read of [...reads.keys(), ...touched.keys()]) {
			const region = this.#byRead.get(read);
			if (!region || !table) continue;
			const { prefix, paths } = region;
			const delta = touched.get(read);
			const { rows, suffixes } = affected(table, read, delta ?? this.#claims.overlap(read));
			if (delta) {
				for (const suffix of suffixes) {
					const path = Path.join(read, suffix);
					paths.delete(path);
					previous.add(path);
				}
			}
			const carries = (covered: Path.Valid) => prefix.hidden || !hiddenBelow(prefix.path, covered);
			for (const [suffix, snap] of presented(read, rows, carries, {
				root: origin?.root,
				keepAbove: true,
				shows,
			})) {
				const path = Path.join(read, suffix);
				latest.set(path, snap);
				paths.add(path);
			}
		}

		const msgs: AnnounceBroadcast[] = [];
		const end = (path: Path.Valid, sent: Sent, lost: boolean) => {
			this.#live.delete(path);
			console.debug(`announce: broadcast=${path} active=false lost=${lost}`);
			msgs.push({ status: "endedId", id: sent.id, lost });
		};
		for (const path of full ? this.#live.keys() : previous) {
			const sent = this.#live.get(path);
			if (!sent) continue;
			// No longer granted, it is lost to the peer: its publisher never ended it.
			if (!latest.has(path)) end(path, sent, !shows(sent.snap, path) || stillAdvertised(path, sent));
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
				if (sent) msgs.push({ status: "endedId", id: sent.id, lost: stillAdvertised(path, sent) });
			} else if (!claimsEqual(sent.claim, claim)) {
				this.#live.set(path, { id: sent.id, snap, claim });
				msgs.push({ status: "change", id: sent.id, claim });
			} else {
				sent.snap = snap;
			}
		}
		return msgs;
	}

	#reads(regions: Iterable<Path.Prefix>): Map<Path.Valid, Prefix> {
		const reads = new Map<Path.Valid, Prefix>();
		if (!this.#prefixes.size) return reads;
		for (const region of regions) {
			const path = region.text as Path.Valid;
			if (Path.check(path) !== undefined) continue;
			for (const prefix of this.#matching(path)) {
				reads.set(Path.hasPrefix(path, prefix.path) ? prefix.path : path, prefix);
			}
		}
		return reads;
	}
}
