import { Duration } from "@moq/clock";
import type * as Moq from "@moq/net";
import type { Effect, Signal } from "@moq/signals";

/**
 * Where a track's media stands: the newest frame published so far, or its last once `final`. Undefined
 * until the track publishes past what it had at the join, as one that finished never does, or for one
 * that ended empty.
 * @internal
 */
export type Edge = { at?: Duration; final: boolean };

/**
 * Follow where a track's media ends, whatever a player downloaded of it.
 *
 * It joins the live edge for each frame's timestamp alone, so on moq-lite-07 no payload is sent for it.
 * A recording's newest group answers the join like a live one's.
 * @internal
 */
export function watchEdge(effect: Effect, track: Moq.Meta.Consumer, priority: number, edge: Signal<Edge>): void {
	const signal = effect.abort;
	const live = { min: Duration.ZERO, max: Duration.ZERO };
	const sub = track.subscribe({ ranges: [{ start: { live }, priority }] }).ordered();
	effect.cleanup(() => sub.close());

	// A join delivers its newest group from the start, and reads the same whether the track is live or has
	// finished, so only what follows it shows a live edge.
	const opening = sub.largest().catch(() => undefined);
	let newest: Duration | undefined;

	const read = async (group: Moq.Meta.Group) => {
		try {
			const largest = await opening;
			for (;;) {
				const header = await group.nextHeader();
				if (!header || signal.aborted) return;
				const at = Duration.micros(header.timestamp.asMicros());
				newest = newest?.max(at) ?? at;
				if (
					largest &&
					(group.start < largest.group || (group.start === largest.group && group.index <= largest.frame + 1))
				)
					continue;
				if (!edge.peek().at?.ge(newest)) edge.set({ at: newest, final: false });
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
				const group = await sub.nextGroup();
				if (signal.aborted) return group?.close();
				if (!group) break;
				const task = read(group);
				groups.add(task);
				void task.then(() => groups.delete(task));
			}
			// Only a track its publisher finished ends the read cleanly.
			await Promise.all(groups);
			if (!signal.aborted) edge.set({ at: newest, final: true });
		} catch (err) {
			// The media reads the same track, and reports why it failed.
			if (!signal.aborted) console.debug("live edge unknown", err);
		}
	});
}
