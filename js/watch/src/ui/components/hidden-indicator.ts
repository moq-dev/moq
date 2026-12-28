import type { Effect } from "@moq/signals";
import { isOn, type Watched } from "../status.ts";
import { notice } from "./notice.ts";

/** Explains why video isn't downloading when the `visible` gate holds it back. */
export function hiddenIndicator(parent: Effect, watch: Watched): HTMLElement {
	return notice(parent, (effect) => {
		const state = effect.get(watch.out.state);
		const hidden = isOn(state) ? state.videoHidden : undefined;
		if (!hidden) return;
		return {
			text: hidden === "tab" ? "Video paused while the tab is hidden." : "Video paused while off-screen.",
		};
	});
}
