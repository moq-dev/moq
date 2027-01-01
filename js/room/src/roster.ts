import * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal, type SignalInputs } from "@moq/signals";
import { type Alias, aliases, confirm, reconcile } from "./flow.ts";
import { type Kind, parse } from "./path.ts";
import type { RemoteInput } from "./remote.ts";
import { pick, reader, type Source } from "./source.ts";

// Announcements are peer-controlled. Keep a large, documented ceiling so a hostile origin cannot
// make the room retain an unbounded participant map or slot graph.
const MAX_REMOTE_PARTICIPANTS = 1_024;

/** Signals the roster reads. */
export type RosterInput = {
	/** The local participant's identity, normally `local.identity`. Announcements under it are skipped. */
	identity: Getter<Moq.Path.Valid | undefined>;
};

/** The roster's writable settings: set one any time, or pass a Signal to share it. */
export type RosterControls = {
	/** Whether discovery is active. Defaults to true. */
	enabled: Signal<boolean>;
	/** Announce prefix relative to the origin. Defaults to empty, the whole root. */
	prefix: Signal<Moq.Path.Valid>;
};

class Slot {
	#aliases: Alias<Moq.Path.Valid>[] = [];
	readonly path = new Signal<Moq.Path.Valid | undefined>(undefined);

	update(event: Moq.Announce.Event, synced: boolean) {
		this.#set(aliases(this.#aliases, event.prefix, event.kind === "present", synced));
	}

	confirm() {
		this.#set(confirm(this.#aliases));
	}

	hold() {
		this.#set(this.#aliases.map((alias) => ({ path: alias.path, state: "held" as const })));
	}

	#set(next: Alias<Moq.Path.Valid>[]) {
		this.#aliases = next;
		this.path.set(next[0]?.path);
	}
}

type Slots = Record<Kind, Slot>;
type PendingAnnouncement = { event: Moq.Announce.Event; kind: Kind; synced: boolean };

/** Participants discovered by a roster. */
export type RosterOutput = {
	/**
	 * Each remote participant by room-relative identity, with separate camera and screen signals
	 * using origin-relative paths. The first announced alias stays selected until withdrawn. A
	 * reconnect withdraws nothing listed before it that the new connection still announces, on
	 * versions that report an initial set. The roster retains at most 1,024 remote participants.
	 */
	participants: Getter<ReadonlyMap<Moq.Path.Valid, Participant>>;
};
/** Constructor options for {@link Roster}: where participants are read from, and the settings. */
export type RosterProps = Source & Inputs<RosterInput> & SignalInputs<RosterControls>;
/** A participant's discovered camera and screen paths. */
export type Participant = Readonlys<Pick<RemoteInput, Kind>>;

/** Discover remote participants without subscribing to media or metadata. */
export class Roster implements Readonly<RosterControls> {
	readonly #participants = new Signal(new Map<Moq.Path.Valid, Participant>());
	readonly #slots = new Map<Moq.Path.Valid, Slots>();
	readonly #overflow = new Map<Moq.Path.Valid, Map<Moq.Path.Valid, PendingAnnouncement>>();
	#refused = false;
	#warnedOverflow = false;
	readonly #signals: Effect;

	/** Synchronous membership changes for Room, before signal batching. Undefined clears all remotes. @internal */
	onchange?: (identity?: Moq.Path.Valid) => void;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<RosterInput>;
	/** Whether discovery is active. */
	readonly enabled: Signal<boolean>;
	/** Announce prefix relative to the origin. */
	readonly prefix: Signal<Moq.Path.Valid>;
	/** Derived roster state. */
	readonly out: Readonlys<RosterOutput> = { participants: this.#participants };

	constructor(props: RosterProps) {
		const read = reader(pick(props));
		this.in = { identity: getter(props.identity) };
		this.enabled = Signal.from(props.enabled ?? true);
		this.prefix = Signal.from(props.prefix ?? Moq.Path.empty());
		this.#signals = new Effect();

		this.#signals.run((effect) => {
			if (!effect.get(this.enabled)) return;

			const origin = read(effect);
			if (!origin) return;
			const prefix = effect.get(this.prefix);
			let announced = origin.announced(prefix);
			let unwatchSynced: (() => void) | undefined;
			let local = this.in.identity.peek();
			const watchSynced = () => {
				unwatchSynced?.();
				unwatchSynced = effect.run((watch) => {
					if (watch.get(announced.synced)) this.#confirm(local, reopen);
				});
			};
			const reopen = () => {
				for (const slots of this.#slots.values()) {
					slots.camera.hold();
					slots.screen.hold();
				}
				announced.close();
				announced = origin.announced(prefix);
				watchSynced();
			};
			effect.cleanup(() => announced.close());

			effect.watch(this.in.identity, (next) => {
				const previous = local;
				local = next;
				if (previous) this.#reconcile(previous, next);
				if (next) this.#reconcile(next, next);
				this.#drainOverflow(next, false);
				this.#drainRetained(next);
				if (this.#refused && this.#remoteSize(next) < MAX_REMOTE_PARTICIPANTS) {
					this.#refused = false;
					reopen();
				}
			});
			// A reconnect retracts every path until its initial set lands: keep the aliases live
			// before then, and drop only those it never confirmed.
			watchSynced();
			effect.spawn(
				this.#run.bind(
					this,
					() => announced,
					reopen,
					prefix,
					() => local,
					effect,
				),
			);
			effect.cleanup(() => {
				this.#participants.set(new Map());
				this.#slots.clear();
				this.#overflow.clear();
				this.#refused = false;
				this.#warnedOverflow = false;
				this.onchange?.();
			});
		});
	}

	async #run(
		current: () => Moq.Announce.Consumer,
		reopen: () => void,
		prefix: Moq.Path.Valid,
		local: () => Moq.Path.Valid | undefined,
		effect: Effect,
	): Promise<void> {
		const abort = effect.abort;
		let announced = current();
		for (;;) {
			const update = await effect.race([announced.next()]);
			if (!update || abort.aborted) {
				const next = current();
				if (!abort.aborted && next !== announced) {
					announced = next;
					continue;
				}
				break;
			}

			// What lies beneath the prefix names the participant.
			const suffix = Moq.Path.stripPrefix(prefix, update.prefix);
			if (suffix === null) continue;
			const parsed = parse(suffix);
			if (!parsed) continue;

			let slots = this.#slots.get(parsed.identity);
			if (!slots) {
				if (update.kind !== "present") {
					const pending = this.#overflow.get(parsed.identity);
					pending?.delete(update.prefix);
					if (pending?.size === 0) this.#overflow.delete(parsed.identity);
					continue;
				}
				const identity = local();
				if (parsed.identity !== identity && this.#remoteSize(identity) >= MAX_REMOTE_PARTICIPANTS) {
					this.#queueOverflow(parsed.identity, parsed.kind, update, announced.synced.peek());
					continue;
				}
				slots = { camera: new Slot(), screen: new Slot() };
				this.#slots.set(parsed.identity, slots);
			}
			slots[parsed.kind].update(update, announced.synced.peek());
			this.#settle(parsed.identity, slots, local(), reopen);
		}
	}

	#confirm(local: Moq.Path.Valid | undefined, reopen: () => void) {
		for (const [identity, slots] of [...this.#slots]) {
			slots.camera.confirm();
			slots.screen.confirm();
			this.#settle(identity, slots, local, undefined, false);
		}
		this.#drainOverflow(local, true);
		this.#drainRetained(local);
		if (this.#refused && this.#remoteSize(local) < MAX_REMOTE_PARTICIPANTS) {
			this.#refused = false;
			reopen();
		}
	}

	#settle(
		identity: Moq.Path.Valid,
		slots: Slots,
		local: Moq.Path.Valid | undefined,
		reopen?: () => void,
		drain = true,
	) {
		if (!slots.camera.path.peek() && !slots.screen.path.peek()) this.#slots.delete(identity);
		this.#reconcile(identity, local);
		if (drain) this.#drainOverflow(local, false);
		if (drain) this.#drainRetained(local);
		if (reopen && this.#refused && this.#remoteSize(local) < MAX_REMOTE_PARTICIPANTS) {
			this.#refused = false;
			reopen();
		}
	}

	#drainOverflow(local: Moq.Path.Valid | undefined, confirmPending: boolean) {
		while (this.#remoteSize(local) < MAX_REMOTE_PARTICIPANTS) {
			const next = this.#overflow.entries().next().value as
				| [Moq.Path.Valid, Map<Moq.Path.Valid, PendingAnnouncement>]
				| undefined;
			if (!next) return;
			const [identity, pending] = next;
			this.#overflow.delete(identity);
			const slots = this.#slots.get(identity) ?? { camera: new Slot(), screen: new Slot() };
			this.#slots.set(identity, slots);
			for (const { event, kind, synced: entrySynced } of pending.values()) slots[kind].update(event, entrySynced);
			if (confirmPending) {
				slots.camera.confirm();
				slots.screen.confirm();
			}
			if (!slots.camera.path.peek() && !slots.screen.path.peek()) this.#slots.delete(identity);
			else this.#reconcile(identity, local);
		}
	}

	// A former local identity may still have live slots after it becomes remote. Promote it once a
	// participant place opens, without retaining a second unbounded queue of refused identities.
	#drainRetained(local: Moq.Path.Valid | undefined): void {
		for (const [identity, slots] of this.#slots) {
			if (identity === local || this.#participants.peek().has(identity)) continue;
			if (!slots.camera.path.peek() && !slots.screen.path.peek()) continue;
			if (this.#remoteParticipantSize(local) >= MAX_REMOTE_PARTICIPANTS) return;
			this.#reconcile(identity, local);
		}
	}

	#queueOverflow(identity: Moq.Path.Valid, kind: Kind, event: Moq.Announce.Event, synced: boolean) {
		if (this.#overflow.size < MAX_REMOTE_PARTICIPANTS || this.#overflow.has(identity)) {
			const pending = this.#overflow.get(identity) ?? new Map<Moq.Path.Valid, PendingAnnouncement>();
			pending.set(event.prefix, { event, kind, synced });
			this.#overflow.set(identity, pending);
		} else {
			this.#refused = true;
		}
		if (!this.#warnedOverflow) {
			console.warn(`room roster reached its ${MAX_REMOTE_PARTICIPANTS} participant limit`);
			this.#warnedOverflow = true;
		}
	}

	#remoteSize(local: Moq.Path.Valid | undefined): number {
		return this.#slots.size - (local !== undefined && this.#slots.has(local) ? 1 : 0);
	}

	#remoteParticipantSize(local: Moq.Path.Valid | undefined): number {
		return this.#participants.peek().size - (local !== undefined && this.#participants.peek().has(local) ? 1 : 0);
	}

	#reconcile(identity: Moq.Path.Valid, local: Moq.Path.Valid | undefined) {
		const slots = this.#slots.get(identity);
		const present = this.#participants.peek().has(identity);
		const change = reconcile(!!slots, identity === local, present);
		if (change === "keep") return;
		if (change === "create" && slots) {
			if (!present && this.#remoteParticipantSize(local) >= MAX_REMOTE_PARTICIPANTS) {
				return;
			}
			const paths = { camera: slots.camera.path, screen: slots.screen.path };
			this.#participants.mutate((map) => map.set(identity, paths));
		} else {
			this.#participants.mutate((map) => map.delete(identity));
		}
		this.onchange?.(identity);
	}

	/** Stop discovery and clear the participant map. */
	close() {
		this.#signals.close();
	}
}
