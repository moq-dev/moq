import * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal, type SignalInputs } from "@moq/signals";
import { type Alias, aliases, confirm, reconcile } from "./flow.ts";
import { type Kind, parse } from "./path.ts";
import type { RemoteInput } from "./remote.ts";
import { pick, reader, type Source } from "./source.ts";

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

	#set(next: Alias<Moq.Path.Valid>[]) {
		this.#aliases = next;
		this.path.set(next[0]?.path);
	}
}

type Slots = Record<Kind, Slot>;

/** Participants discovered by a roster. */
export type RosterOutput = {
	/**
	 * Each remote participant by room-relative identity, with separate camera and screen signals
	 * using origin-relative paths. The first announced alias stays selected until withdrawn. A
	 * reconnect withdraws nothing listed before it that the new connection still announces, on
	 * versions that report an initial set.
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
			const announced = origin.announced(prefix);
			effect.cleanup(() => announced.close());

			let local = this.in.identity.peek();
			effect.watch(this.in.identity, (next) => {
				const previous = local;
				local = next;
				if (previous) this.#reconcile(previous, next);
				if (next) this.#reconcile(next, next);
			});
			// A reconnect retracts every path until its initial set lands: keep the aliases live
			// before then, and drop only those it never confirmed.
			effect.watch(announced.synced, (synced) => {
				if (synced) this.#confirm(local);
			});
			effect.spawn(this.#run.bind(this, announced, prefix, () => local, effect));
			effect.cleanup(() => {
				this.#participants.set(new Map());
				this.#slots.clear();
				this.onchange?.();
			});
		});
	}

	async #run(
		announced: Moq.Announce.Consumer,
		prefix: Moq.Path.Valid,
		local: () => Moq.Path.Valid | undefined,
		effect: Effect,
	): Promise<void> {
		const abort = effect.abort;
		for (;;) {
			const update = await effect.race([announced.next()]);
			if (!update || abort.aborted) break;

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
			slots[parsed.kind].update(update, announced.synced.peek());
			this.#settle(parsed.identity, slots, local());
		}
	}

	#confirm(local: Moq.Path.Valid | undefined) {
		for (const [identity, slots] of [...this.#slots]) {
			slots.camera.confirm();
			slots.screen.confirm();
			this.#settle(identity, slots, local);
		}
	}

	#settle(identity: Moq.Path.Valid, slots: Slots, local: Moq.Path.Valid | undefined) {
		if (!slots.camera.path.peek() && !slots.screen.path.peek()) this.#slots.delete(identity);
		this.#reconcile(identity, local);
	}

	#reconcile(identity: Moq.Path.Valid, local: Moq.Path.Valid | undefined) {
		const slots = this.#slots.get(identity);
		const present = this.#participants.peek().has(identity);
		const change = reconcile(!!slots, identity === local, present);
		if (change === "keep") return;
		if (change === "create" && slots) {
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
