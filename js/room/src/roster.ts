import * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Readonlys, Signal } from "@moq/signals";
import { aliases, reconcile } from "./flow.ts";
import { type Kind, parse } from "./path.ts";
import type { RemoteInput } from "./remote.ts";
import type { RoomInput, RoomProps } from "./room.ts";

class Slot {
	#aliases: Moq.Path.Valid[] = [];
	readonly path = new Signal<Moq.Path.Valid | undefined>(undefined);

	update(event: Moq.Announce.Event) {
		this.#aliases = aliases(this.#aliases, event.prefix, event.kind === "present");
		this.path.set(this.#aliases[0]);
	}
}

type Slots = Record<Kind, Slot>;

type Paths = Readonlys<Pick<RemoteInput, Kind>>;

/** Discover remote participants without subscribing to media or metadata. */
export class Roster {
	readonly #participants = new Signal(new Map<Moq.Path.Valid, Paths>());
	readonly #slots = new Map<Moq.Path.Valid, Slots>();
	readonly #signals = new Effect();

	/** Synchronous membership changes for Room, before signal batching. Undefined clears all remotes. @internal */
	onchange?: (identity?: Moq.Path.Valid) => void;

	/** Room discovery inputs, including the optional local identity to omit. */
	readonly in: Readonlys<Omit<RoomInput, "viewers">>;
	/**
	 * Observe participants for joins and leaves. Each room-relative identity has
	 * separate camera and screen signals with origin-relative paths. The first
	 * announced alias stays selected until withdrawn.
	 */
	readonly out: {
		/** Each remote participant by room-relative identity, with its camera and screen broadcast paths. */
		readonly participants: Getter<ReadonlyMap<Moq.Path.Valid, Readonlys<Pick<RemoteInput, Kind>>>>;
	} = { participants: this.#participants };

	constructor(props?: Omit<RoomProps, "viewers">) {
		this.in = {
			origin: getter(props?.origin),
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
			slots[parsed.kind].update(update);
			if (!slots.camera.path.peek() && !slots.screen.path.peek()) this.#slots.delete(parsed.identity);
			this.#reconcile(parsed.identity, local());
		}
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
