import { Duration } from "@moq/clock";
import type * as Moq from "@moq/net";
import type { Effect, Signal } from "@moq/signals";

/** Where a track's media stands: the newest frame published so far, or its last once the track finished. @internal */
export type Edge = { at: Duration; final: boolean };

/**
 * Follow where a track's media ends, whatever a player downloaded of it.
 *
 * It joins the live edge for each frame's timestamp alone, so on moq-lite-07 no payload is sent for it.
 * A recording's newest group answers the join like a live one's.
 * @internal
 */
export function watchEdge(
	effect: Effect,
	track: Moq.Meta.Consumer,
	priority: number,
	edge: Signal<Edge | undefined>,
): void {
	const signal = effect.abort;
	const live = { min: Duration.ZERO, max: Duration.ZERO };
	const sub = track.subscribe({ ranges: [{ start: { live }, priority }] });
	effect.cleanup(() => sub.close());
	effect.cleanup(() => edge.set(undefined));

	const read = async (group: Moq.Meta.Group) => {
		try {
			for (;;) {
				const header = await group.nextHeader();
				if (!header || signal.aborted) return;
				const at = Duration.micros(header.timestamp.asMicros());
				const known = edge.peek();
				if (!known || at.gt(known.at)) edge.set({ at, final: false });
			}
		} catch (err) {
			// A group superseded mid-read. A newer one moves the edge on.
			if (!signal.aborted) console.debug("live edge group ended", err);
		} finally {
			group.close();
		}
	};

	effect.spawn(async () => {
		const groups = new Set<Promise<void>>();
		try {
			for (;;) {
				const group = await sub.recvGroup();
				if (signal.aborted) return group?.close();
				if (!group) break;
				const task = read(group);
				groups.add(task);
				void task.then(() => groups.delete(task));
			}
			// Only a track its publisher finished ends the read cleanly.
			await Promise.all(groups);
			if (!signal.aborted) edge.update((known) => known && { ...known, final: true });
		} catch (err) {
			// The media reads the same track, and reports why it failed.
			if (!signal.aborted) console.debug("live edge unknown", err);
		}
	});
}
