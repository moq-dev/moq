import { type Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { notice } from "./notice.ts";
import { videoError } from "./primary.ts";

/** Explains why video isn't downloading when the `visible` gate holds it back. */
export function hiddenIndicator(parent: Effect, watch: MoqWatch): HTMLElement {
	// The renderer folds tab visibility into one boolean, so track it separately to name the cause.
	const hidden = new Signal(document.hidden);
	parent.event(document, "visibilitychange", () => hidden.set(document.hidden));

	return notice(parent, (effect) => {
		const gated = !effect.get(watch.renderer.out.visible);
		const playing = !effect.get(watch.controls.paused);
		const video = effect.get(watch.video.source.out.catalog) !== undefined;
		const broadcast = watch.out.broadcast ? effect.get(watch.out.broadcast) : watch.broadcast;
		const status = effect.get(broadcast.out.status);
		const online = status === "loading" || status === "live";
		const supported = !effect.get(watch.video.source.out.error) && !videoError(effect, watch);
		// `never` is a deliberate choice, not a surprise worth explaining.
		const chosen = effect.get(watch.controls.video.visible) === "never";
		if (!(gated && playing && video && online && supported && !chosen)) return;

		return {
			text: effect.get(hidden) ? "Video paused while the tab is hidden." : "Video paused while off-screen.",
		};
	});
}
