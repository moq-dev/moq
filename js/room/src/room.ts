/**
 * A room is a path prefix. Participants are discovered from the announce
 * stream; identity is the path before `camera`/`screen`.
 *
 * @module
 */

import * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { type Kind, parse } from "./path.ts";
import { Remote } from "./remote.ts";

class Slot {
	readonly #aliases = new Set<Moq.Path.Valid>();
	readonly path = new Signal<Moq.Path.Valid | undefined>(undefined);

	update(event: Moq.Announce.Event) {
		if (event.kind === "present") this.#aliases.add(event.prefix);
		else this.#aliases.delete(event.prefix);
		// Set iteration keeps the current player until its own path disappears.
		this.path.set(this.#aliases.values().next().value);
	}
}

type Slots = Record<Kind, Slot>;

/** Signals the room reads. */
export type RoomInput = {
	/**
	 * Read-side origin, normally a connection's `origin`, whose root (and token root) already carry
	 * the room prefix. Announcements are relative to that root. Idle while undefined.
	 */
	origin: Getter<Moq.Origin.Reader | undefined>;
	/** Where each member's player claims a viewer target, normally the connection's `viewers`; absent claims nothing. */
	viewers: Getter<Pick<Moq.Bandwidth.Viewers, "watch"> | undefined>;
	/**
	 * Local participant identity. Announcements under this identity are skipped
	 * so the local camera/screen do not appear as remotes.
	 */
	identity: Getter<Moq.Path.Valid | undefined>;
	/** When false, the announce loop is idle. Defaults to true. */
	enabled: Getter<boolean>;
	/**
	 * Announce prefix relative to the origin. Defaults to empty (the whole root). An origin broader
	 * than one room (a preview of several rooms) passes the room name here.
	 */
	prefix: Getter<Moq.Path.Valid | undefined>;
};

/** Constructor options for {@link Room}: its wired inputs. */
export type RoomProps = Inputs<RoomInput>;

/** Signals the room derives. */
export type RoomOutput = {
	/** Remote participants, keyed by identity. */
	remotes: Getter<ReadonlyMap<Moq.Path.Valid, Remote>>;
};

/**
 * Runs the announce loop and exposes remote participants as a signal map keyed
 * by identity.
 */
export class Room {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<RoomInput>;

	readonly #out = {
		remotes: new Signal(new Map<Moq.Path.Valid, Remote>()),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<RoomOutput> = this.#out;

	#slots = new Map<Moq.Path.Valid, Slots>();
	#signals = new Effect();

	constructor(props?: RoomProps) {
		this.in = {
			origin: getter(props?.origin),
			viewers: getter(props?.viewers),
			identity: getter(props?.identity),
			enabled: getter(props?.enabled ?? true),
			prefix: getter(props?.prefix),
		};

		this.#signals.run((effect) => {
			if (!effect.get(this.in.enabled)) return;

			const origin = effect.get(this.in.origin);
			if (!origin) return;
			const prefix = effect.get(this.in.prefix) ?? Moq.Path.empty();
			const announced = origin.announced(prefix);
			effect.cleanup(() => announced.close());

			let local = this.in.identity.peek();
			effect.watch(this.in.identity, (next) => {
				const previous = local;
				local = next;
				if (previous) this.#reconcile(previous, next);
				if (next) this.#reconcile(next, next);
			});
			effect.spawn(this.#run.bind(this, announced, prefix, () => local, effect));
			effect.cleanup(() => {
				for (const remote of this.#out.remotes.peek().values()) remote.close();
				this.#out.remotes.set(new Map());
				this.#slots.clear();
			});
		});
	}

	async #run(
		announced: Moq.Announce.Consumer,
		prefix: Moq.Path.Valid,
		local: () => Moq.Path.Valid | undefined,
		effect: Effect,
	): Promise<void> {
		for (;;) {
			const update = await effect.race([announced.next()]);
			if (!update) break;

			// What lies beneath the prefix names the participant.
			const suffix = Moq.Path.stripPrefix(prefix, update.prefix);
			if (suffix === null) continue;
			const parsed = parse(suffix);
			if (!parsed) continue;

			let slots = this.#slots.get(parsed.identity);
			if (!slots) {
				if (update.kind !== "present") continue;
				slots = { camera: new Slot(), screen: new Slot() };
				this.#slots.set(parsed.identity, slots);
			}
			slots[parsed.kind].update(update);
			if (!slots.camera.path.peek() && !slots.screen.path.peek()) this.#slots.delete(parsed.identity);
			this.#reconcile(parsed.identity, local());
		}
	}

	#reconcile(identity: Moq.Path.Valid, local: Moq.Path.Valid | undefined) {
		const slots = this.#slots.get(identity);
		const remote = this.#out.remotes.peek().get(identity);
		if (slots && identity !== local) {
			if (remote) return;
			const created = new Remote({
				identity,
				origin: this.in.origin,
				viewers: this.in.viewers,
				camera: slots.camera.path,
				screen: slots.screen.path,
			});
			this.#out.remotes.mutate((remotes) => remotes.set(identity, created));
		} else if (remote) {
			remote.close();
			this.#out.remotes.mutate((remotes) => remotes.delete(identity));
		}
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#signals.close();
	}
}
