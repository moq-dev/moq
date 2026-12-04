/**
 * A room is a path prefix. Participants are discovered from the announce
 * stream; identity is the path before `camera`/`screen`.
 *
 * @module
 */

import * as Moq from "@moq/net";
import { Effect, type Getter, type GetterInit, getter, Signal } from "@moq/signals";
import { type Kind, parse } from "./path.ts";
import { Remote } from "./remote.ts";

// The announced broadcasts Room feeds one Remote.
type Slots = Record<Kind, Signal<Moq.Path.Valid | undefined>>;

/** Constructor options for {@link Room}. */
export interface RoomProps {
	/**
	 * Reconnecting connection whose URL (and token root) already carry the room
	 * prefix. Announcements are relative to that prefix.
	 */
	connection: Moq.Connection;
	/**
	 * Local participant identity. Announcements under this identity are skipped
	 * so the local camera/screen do not appear as remotes.
	 */
	identity?: GetterInit<Moq.Path.Valid | undefined>;
	/** When false, the announce loop is idle. Defaults to true. */
	enabled?: GetterInit<boolean>;
	/**
	 * Announce prefix relative to the connection URL. Defaults to empty (the
	 * whole root). A connection whose URL is broader than one room (a preview
	 * of several rooms) passes the room name here.
	 */
	prefix?: GetterInit<Moq.Path.Valid | undefined>;
}

/**
 * Runs the announce loop and exposes remote participants as a signal map keyed
 * by identity.
 */
export class Room {
	/** Connection supplying room announcements. */
	readonly connection: Moq.Connection;
	/** Local identity excluded from the roster. */
	readonly identity: Getter<Moq.Path.Valid | undefined>;
	/** Whether room discovery is active. */
	readonly enabled: Getter<boolean>;
	/** Room prefix relative to the connection root. */
	readonly prefix: Getter<Moq.Path.Valid | undefined>;

	#remotes = new Signal(new Map<Moq.Path.Valid, Remote>());
	#slots = new Map<Moq.Path.Valid, Slots>();
	#signals = new Effect();

	constructor(props: RoomProps) {
		this.connection = props.connection;
		this.identity = getter(props.identity);
		this.enabled = getter(props.enabled ?? true);
		this.prefix = getter(props.prefix);

		this.#signals.run((effect) => {
			if (!effect.get(this.enabled)) return;

			const origin = effect.get(this.connection.origin);
			if (!origin) return;
			const prefix = effect.get(this.prefix) ?? Moq.Path.empty();
			const announced = origin.announced(prefix);
			effect.cleanup(() => announced.close());

			let local = this.identity.peek();
			effect.subscribe(this.identity, (next) => {
				const previous = local;
				local = next;
				if (previous) this.#reconcile(previous, next);
				if (next) this.#reconcile(next, next);
			});
			effect.spawn(this.#run.bind(this, announced, prefix, () => local, effect));
			effect.cleanup(() => {
				for (const remote of this.#remotes.peek().values()) remote.close();
				this.#remotes.set(new Map());
				this.#slots.clear();
			});
		});
	}

	/** Remote participants, keyed by identity. */
	get remotes(): Getter<ReadonlyMap<Moq.Path.Valid, Remote>> {
		return this.#remotes;
	}

	async #run(
		announced: Moq.Announce.Consumer,
		prefix: Moq.Path.Valid,
		local: () => Moq.Path.Valid | undefined,
		effect: Effect,
	): Promise<void> {
		for (;;) {
			const update = await effect.race(announced.next());
			if (!update) break;

			// What lies beneath the prefix names the participant.
			const suffix = Moq.Path.stripPrefix(prefix, update.prefix);
			if (suffix === null) continue;
			const parsed = parse(suffix);
			if (!parsed) continue;

			let slots = this.#slots.get(parsed.identity);
			if (!slots) {
				if (update.kind !== "present") continue;
				slots = {
					camera: new Signal<Moq.Path.Valid | undefined>(undefined),
					screen: new Signal<Moq.Path.Valid | undefined>(undefined),
				};
				this.#slots.set(parsed.identity, slots);
			}
			slots[parsed.kind].set(update.kind === "present" ? update.prefix : undefined);
			if (!slots.camera.peek() && !slots.screen.peek()) this.#slots.delete(parsed.identity);
			this.#reconcile(parsed.identity, local());
		}
	}

	#reconcile(identity: Moq.Path.Valid, local: Moq.Path.Valid | undefined) {
		const slots = this.#slots.get(identity);
		const remote = this.#remotes.peek().get(identity);
		if (slots && identity !== local) {
			if (remote) return;
			const created = new Remote({ identity, connection: this.connection, ...slots });
			this.#remotes.mutate((remotes) => remotes.set(identity, created));
		} else if (remote) {
			remote.close();
			this.#remotes.mutate((remotes) => remotes.delete(identity));
		}
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#signals.close();
	}
}
