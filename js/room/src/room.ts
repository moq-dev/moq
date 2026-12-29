/**
 * A room is a path prefix. Participants are discovered from the announce
 * stream; identity is the path before `camera`/`screen`.
 *
 * @module
 */

import type * as Moq from "@moq/net";
import { type Getter, type Readonlys, Signal } from "@moq/signals";
import { Remote } from "./remote.ts";
import { Roster, type RosterControls, type RosterInput, type RosterProps } from "./roster.ts";
import { pick, type Source } from "./source.ts";

/** Constructor options for {@link Room}: where participants are read from, and the settings. */
export type RoomProps = RosterProps;

/** Signals the room derives. */
export type RoomOutput = {
	/**
	 * Remote participants, keyed by identity. One listed before the connection dropped, whose
	 * broadcast stays live, keeps its remote across the reconnect, on versions that report an
	 * initial set.
	 */
	remotes: Getter<ReadonlyMap<Moq.Path.Valid, Remote>>;
};

/**
 * Runs the announce loop and exposes remote participants as a signal map keyed
 * by identity.
 */
export class Room implements Readonly<RosterControls> {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<RosterInput>;
	/** Whether discovery is active. */
	readonly enabled: Signal<boolean>;
	/** Announce prefix relative to the origin. */
	readonly prefix: Signal<Moq.Path.Valid>;

	readonly #source: Source;
	readonly #roster: Roster;
	readonly #out = { remotes: new Signal(new Map<Moq.Path.Valid, Remote>()) };
	/** The derived outputs, read-only. */
	readonly out: Readonlys<RoomOutput> = this.#out;

	constructor(props: RoomProps) {
		this.#source = pick(props);
		this.#roster = new Roster(props);
		this.in = this.#roster.in;
		this.enabled = this.#roster.enabled;
		this.prefix = this.#roster.prefix;
		this.#roster.onchange = this.#run.bind(this);
	}

	#run(identity?: Moq.Path.Valid) {
		if (identity !== undefined) {
			this.#reconcile(identity);
			return;
		}

		for (const remote of this.#out.remotes.peek().values()) remote.close();
		this.#out.remotes.set(new Map());
	}

	#reconcile(identity: Moq.Path.Valid) {
		const paths = this.#roster.out.participants.peek().get(identity);
		if (paths) {
			const remote = new Remote({ ...this.#source, identity, ...paths });
			this.#out.remotes.mutate((map) => map.set(identity, remote));
		} else {
			this.#out.remotes.peek().get(identity)?.close();
			this.#out.remotes.mutate((map) => map.delete(identity));
		}
	}

	/** Release all participants' subscriptions and media resources. */
	close() {
		this.#roster.close();
	}
}
