import { Duration } from "@moq/clock";
import * as Hang from "@moq/hang";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { type Dispose, Effect, Signal } from "@moq/signals";

const thresholds = Hang.Health.defaultThresholds();

/** @internal */
export function estimate(current: Hang.Echo.Snapshot, previous: Hang.Echo.Snapshot | undefined, raw: number): number {
	let quarters = 4;
	const grade = (ratio: number, limits: Hang.Health.Limits) => {
		if (ratio >= limits.unhealthy) quarters = 2;
		else if (ratio >= limits.degraded) quarters = Math.min(quarters, 3);
	};
	const rtt = current.transport?.rtt;
	if (rtt) {
		if (rtt.asMillis() >= thresholds.transport.rtt.unhealthy.asMillis()) quarters = 2;
		else if (rtt.asMillis() >= thresholds.transport.rtt.degraded.asMillis()) quarters = 3;
	}
	const now = current.transport?.uptime?.asMillis();
	const was = previous?.transport?.uptime?.asMillis();
	for (const [name, rendition] of Object.entries(current.renditions ?? {})) {
		const before = previous?.renditions?.[name];
		if (!before) continue;
		if (now !== undefined && was !== undefined && now > was) {
			const stalled = (rendition.stalled?.asMillis() ?? 0) - (before.stalled?.asMillis() ?? 0);
			grade(stalled / (now - was), thresholds.viewer.stalled);
		}
		const frames = (rendition.frames ?? 0) - (before.frames ?? 0);
		if (frames > 0) grade(((rendition.late ?? 0) - (before.late ?? 0)) / frames, thresholds.viewer.late);
	}
	return Math.floor((raw * quarters) / 4);
}

/** A bandwidth cap learned from the sole viewer under a resolved feedback prefix. */
export class EchoBandwidth {
	readonly #signals = new Effect();
	readonly #cap = new Signal<number | undefined>(undefined);
	/** Compose with the publisher's uplink using Moq.Bandwidth.Allocator.capped. */
	readonly allocator = new Moq.Bandwidth.Allocator(this.#cap);

	constructor(origin: Moq.Origin.Reader, prefix: Moq.Path.Valid) {
		const announced = origin.announced(prefix, {
			hidden: prefix.split("/").some((part) => part.startsWith(".")),
		});
		this.#signals.cleanup(() => announced.close());
		const present = new Set<Moq.Path.Valid>();
		const sole = new Signal<Moq.Path.Valid | undefined>(undefined);
		this.#signals.spawn(async () => {
			for await (const event of announced) {
				if (!Hang.Echo.isEcho(event.prefix)) continue;
				if (event.kind === "present") present.add(event.prefix);
				else present.delete(event.prefix);
				sole.set(present.size === 1 ? present.values().next().value : undefined);
			}
			sole.set(undefined);
		});
		this.#signals.run((effect) => {
			const path = effect.get(sole);
			if (path === undefined) return;
			const following = origin.follow(path);
			effect.cleanup(() => following.close());
			effect.run((inner) => {
				const broadcast = inner.get(following.active);
				if (!broadcast) return;
				const snapshot = new Json.Snapshot.Consumer({
					track: broadcast.track(Hang.Echo.TRACK),
					schema: Hang.Echo.SnapshotSchema,
				});
				inner.cleanup(() => {
					snapshot.close();
					this.#cap.set(undefined);
				});
				inner.spawn(async () => {
					let previous: Hang.Echo.Snapshot | undefined;
					let raw: number | undefined;
					let cancel: Dispose | undefined;
					const expire = () => {
						raw = undefined;
						previous = undefined;
						this.#cap.set(undefined);
					};
					try {
						for (
							let next = await snapshot.latest();
							next && !inner.abort.aborted;
							next = await snapshot.latest()
						) {
							const { transport } = next.value;
							const age = transport?.age ?? Duration.millis(0);
							if (age.asMillis() >= thresholds.stale.asMillis()) {
								cancel?.();
								expire();
							} else if (transport?.rate !== undefined) {
								raw = transport.rate;
								cancel?.();
								cancel = inner.run((timer) => timer.timer(expire, thresholds.stale.sub(age)));
							}
							if (raw !== undefined) this.#cap.set(estimate(next.value, previous, raw));
							previous = next.value;
						}
					} catch (error) {
						if (!inner.abort.aborted) console.warn("viewer echo ended", error);
					} finally {
						cancel?.();
						if (!inner.abort.aborted) expire();
					}
				});
			});
		});
	}

	/** Stop following feedback and release the cap. */
	close(): void {
		this.#signals.close();
		this.allocator.close();
	}
}
