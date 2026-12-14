/**
 * A room is a path prefix. Participants are discovered from the announce
 * stream; identity is the path before `camera`/`screen`.
 *
 * @module
 */

import type * as Moq from "@moq/net";
import { type Getter, getter, type Inputs, type Readonlys } from "@moq/signals";
import { Remote } from "./remote.ts";
import { Discovery } from "./roster.ts";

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

	readonly #discovery: Discovery<Remote>;
	/** The derived outputs, read-only. */
	readonly out: Readonlys<RoomOutput>;

	constructor(props?: RoomProps) {
		const viewers = getter(props?.viewers);
		this.#discovery = new Discovery(
			props,
			(identity, paths) => new Remote({ identity, origin: this.in.origin, viewers, ...paths }),
			(remote) => remote.close(),
		);
		this.in = { ...this.#discovery.in, viewers };
		this.out = { remotes: this.#discovery.participants };
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#discovery.close();
	}
}
