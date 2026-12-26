import { sleep } from "@moq/clock";
import type * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Json from "@moq/json";
import type * as Moq from "@moq/net";
import { type Getter, race, Signal } from "@moq/signals";
import type { Kind, Rendition } from "./rendition.ts";

/**
 * @internal What a rendition's producer keeps for one catalog ID in one network broadcast. A new
 * network broadcast starts a new slot, so what the producer advertised, and how it failed, start over
 * with it. A class, so a signal holding one changes with each new slot.
 */
export class Slot<Config = unknown> {
	/** The track and immutable config the catalog committed together. */
	readonly listed = new Signal<{ name: string; identity: Identity } | undefined>(undefined);

	/** Open the replacement before it is discoverable, under a name reserved by this publication. */
	prepare?: (media: Identity) => void;
	readonly prepared = new Signal<
		{ track: Moq.Track.Producer; identity: Identity; ready: Signal<boolean> } | undefined
	>(undefined);

	/** The replaced track its producer still encodes, and ends itself once its subscribers move on. */
	outgoing?: Moq.Track.Producer;

	/**
	 * End the open group of `track` whole, since it is about to end for good. Set by the producer
	 * writing it. While its codec still holds frames of that group, returns a promise settled once they
	 * are written and the group ended, or the codec failed and the group is left to reset.
	 *
	 * With `taken`, only the producer is leaving: the track stays open for another to continue, so a
	 * break is marked after the group. Aborting it says another did, which ends the group at once, at
	 * the last frame written.
	 */
	drain?: (track: Moq.Track.Producer, taken?: AbortSignal) => Promise<void> | undefined;

	/** Retire an unlisted replacement superseded by another config or owner. */
	discard(): void {
		const pending = this.prepared.peek();
		if (!pending) return;
		this.prepared.set(undefined);
		pending.track.finish();
		pending.track.close();
	}

	/** The largest accepted probe (video): its coded size, and the pixel alignment `encoder` needs once known. */
	ceiling?: { width: number; height: number; encoder: string; align?: number };

	/** The largest bitrate and frame rate advertised, since the catalog may only raise them. */
	bitrate = 0;
	framerate = 0;

	/** The last config published while enabled, which a disabled rendition keeps advertising. */
	last?: Config;

	/**
	 * The producer's terminal failure. It ends the track and keeps the rendition down until it clears,
	 * when the rendition recovers under a fresh track name.
	 */
	readonly error = new Signal<Error | undefined>(undefined);
}

/** @internal One catalog ID's rendition in a network broadcast. */
export type Entry = {
	readonly id: string;
	readonly kind: Kind;
	// The track name the catalog lists: the ID itself until new media or a replacement renames it.
	name: string;
	// The network track serving it. Kept after its rendition leaves, so registering the ID again
	// continues it.
	track?: Moq.Track.Producer;
	// The registration that last served `track`.
	owner?: Rendition<unknown>;
	// What the registration's producer keeps for this ID.
	readonly slot: Slot;
	// Set while the codec of a producer that left still holds frames for `track`.
	leaving?: { taken: AbortController; drained: Promise<void> };
};

/** @internal What the catalog lists for a rendition: its kind and its config's media identity. */
export type Listing = { kind: Kind; identity: Identity };

/**
 * @internal The renditions of one network broadcast, keyed by catalog ID. A new network broadcast
 * starts a new publication, so every name, kind, track, and slot starts over with it.
 */
export class Publication {
	// Each catalog ID that holds or held a rendition here.
	readonly #entries = new Map<string, Entry>();

	// Every track name handed out here, with the catalog ID owning it and the identity it was first
	// listed with (none for a replacement never listed). Kept after the ID leaves, so a name always
	// means the same content: an encoder may cache groups on a track before anyone can find it, and
	// a late subscriber or a fetch reads them under the catalog's config.
	readonly #names = new Map<string, { id: string; identity?: Identity }>();

	readonly #renames = new Signal(0);

	/** Bumped on every rename, so the catalog fold and the track loop pick up the new name. */
	readonly renames: Getter<number> = this.#renames;

	/**
	 * The catalog's `sync.interval` in milliseconds, fixed when the catalog first lists a video
	 * or audio rendition here, since an export numbers this network broadcast's segments on it.
	 */
	join?: Catalog.U53;

	// Names outside this publication that a minted name must also avoid.
	readonly #reserved: () => Iterable<string>;

	/**
	 * Seeded with the latest catalog fold, so from here a name keeps the identity it is first listed
	 * with. `reserved` lists the other names a replacement must not take.
	 */
	constructor(listed: Map<string, Listing>, reserved: () => Iterable<string>) {
		this.#reserved = reserved;
		for (const [id, { kind, identity }] of listed) {
			this.#entries.set(id, { id, kind, name: id, slot: new Slot() });
			this.#names.set(id, { id, identity });
		}
	}

	/** Throw unless `id` may register as `kind`. */
	check(id: string, kind: Kind): void {
		// An ID keeps its track, so it keeps its kind: different media takes a different ID.
		const previous = this.#entries.get(id)?.kind;
		if (previous !== undefined && previous !== kind) {
			throw new Error(`rendition ${id} was registered as ${previous}, not ${kind}`);
		}
		// A replacement track holds or held the name, so another rendition's media owns it.
		const owner = this.#names.get(id)?.id;
		if (owner !== undefined && owner !== id) {
			throw new Error(`rendition ${id} names another rendition's replacement track`);
		}
	}

	/** The entry for `rendition`'s catalog ID, created on first sight. */
	entry(rendition: Rendition<unknown>): Entry {
		let entry = this.#entries.get(rendition.name);
		if (!entry) {
			entry = { id: rendition.name, kind: rendition.kind, name: rendition.name, slot: new Slot() };
			this.#entries.set(rendition.name, entry);
			this.#names.set(rendition.name, { id: rendition.name });
		}
		return entry;
	}

	/** Reserve a replacement without moving the catalog or retiring the outgoing track. */
	prepare(entry: Entry, media: Identity, create: (name: string) => Moq.Track.Producer): void {
		const slot = entry.slot;
		if (Json.deepEqual(slot.prepared.peek()?.identity, media)) return;
		slot.discard();
		if (Json.deepEqual(slot.listed.peek()?.identity, media)) return;
		const name = this.#mint(entry.id);
		const track = create(name);
		this.#names.set(name, { id: entry.id, identity: media });
		slot.prepared.set({ track, identity: media, ready: new Signal(false) });
	}

	/**
	 * The track name `rendition` would serve its config's `identity` under: its current one, or a
	 * fresh one for a new identity. Everything else updates the served track in place. Changes
	 * nothing until {@link commit}, so a catalog edit that fails leaves the tracks alone.
	 */
	name(rendition: Rendition<unknown>, identity: Identity): string {
		const entry = this.#entries.get(rendition.name);
		const prepared = entry?.slot.prepared.peek();
		if (prepared && Json.deepEqual(prepared.identity, identity)) return prepared.track.name;
		const current = entry?.name ?? rendition.name;
		const listed = this.#names.get(current)?.identity;
		if (listed && !Json.deepEqual(listed, identity)) return this.#mint(rendition.name);
		return current;
	}

	/** Record that the catalog lists `rendition` under `name` with `identity`. */
	commit(rendition: Rendition<unknown>, name: string, identity: Identity): void {
		const entry = this.entry(rendition);
		if (entry.name !== name) this.#move(entry, name);
		const listed = this.#names.get(name);
		if (listed && !listed.identity) listed.identity = identity;
		entry.slot.listed.set({ name, identity });
	}

	/**
	 * Move `entry` to a fresh track name, such as for a replacement registration after its track
	 * closed. The track loop ends its old track, so that track's subscribers follow the catalog.
	 */
	rename(entry: Entry): void {
		this.#move(entry, this.#mint(entry.id));
	}

	#move(entry: Entry, name: string): void {
		this.#names.set(name, { id: entry.id });
		entry.name = name;
		this.#renames.update((n) => n + 1);
	}

	// The next unused `<id>/<n>` track name. This publisher owns the namespace and reserves `<id>/` for
	// the rendition (see `Broadcast.out.active`), so skipping every name handed out here and every reserved
	// one is enough to never reuse one.
	#mint(id: string): string {
		const taken = new Set([...this.#names.keys(), ...this.#entries.keys(), ...this.#reserved()]);
		for (let n = 1; ; n++) {
			const name = `${id}/${n}`;
			if (!taken.has(name)) return name;
		}
	}

	/**
	 * The producer of `id` is leaving. Its track stays open for a later registration to continue, once
	 * the frames its codec still holds are written.
	 */
	leave(id: string): void {
		const entry = this.#entries.get(id);
		if (!entry) return;
		const { slot, track } = entry;
		slot.discard();
		if (slot.outgoing && slot.outgoing !== track) void end(slot.outgoing, slot.drain?.(slot.outgoing));
		if (!track) return;
		const taken = new AbortController();
		const drained = slot.drain?.(track, taken.signal);
		if (!drained) return;
		const leaving = {
			taken,
			drained: bounded(drained).then((late) => {
				if (entry.leaving !== leaving) return;
				entry.leaving = undefined;
				if (late) retire(track);
			}),
		};
		entry.leaving = leaving;
	}

	/** Another producer registered `id`, so nothing of the last one's may land on the track any more. */
	take(id: string): void {
		const entry = this.#entries.get(id);
		const leaving = entry?.leaving;
		if (!leaving) return;
		entry.leaving = undefined;
		leaving.taken.abort();
	}

	/** End every track, after the frames its codec still holds. */
	close(): void {
		for (const { slot, track, leaving } of this.#entries.values()) {
			slot.prepare = undefined;
			slot.discard();
			for (const ending of new Set([slot.outgoing, track])) {
				if (!ending) continue;
				void end(ending, (ending === track ? leaving?.drained : undefined) ?? slot.drain?.(ending));
			}
		}
	}
}

// Wait for `drained`, returning whether it took too long. No player waits longer than this for a
// frame, so neither does the end behind a stuck codec.
async function bounded(drained: Promise<void>): Promise<boolean> {
	const timeout = new AbortController();
	const late = await race([
		drained.then(() => false),
		sleep(Container.DELAY_MAX, { signal: timeout.signal, ref: false }).then(
			() => true,
			() => false,
		),
	]);
	timeout.abort();
	return late;
}

/** @internal End `track` for good, once its producer ended its open group whole. */
export async function end(track: Moq.Track.Producer, drained: Promise<void> | undefined): Promise<void> {
	if (drained !== undefined) await bounded(drained);
	retire(track);
}

/** @internal End `track` now. A group left open resets, which is what one missing frames must read as. */
export function retire(track: Moq.Track.Producer): void {
	track.finish();
	track.close();
}

/**
 * The fields that require a new track name because they configure the decoder, demuxer, or cue
 * parser. Mirrors the `same_identity` methods in Rust hang.
 */
export type Identity = Record<string, unknown>;

const IDENTITY: Record<Kind, readonly string[]> = {
	video: ["codec", "description", "container", "displayAspectWidth", "displayAspectHeight", "interlaced"],
	audio: ["codec", "description", "container", "sampleRate", "numberOfChannels"],
	text: ["format", "container", "channel"],
};

/**
 * @internal The identity of a `kind` config. Cloned, so a producer mutating a config it shares (such
 * as its container) can't rewrite what a name was served with.
 */
export function identity(kind: Kind, config: unknown): Identity {
	const source = config as Record<string, unknown>;
	const fields: Identity = {};
	for (const field of IDENTITY[kind]) fields[field] = source[field];
	return structuredClone(fields);
}
