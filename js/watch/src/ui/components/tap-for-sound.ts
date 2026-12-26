import type { Effect } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import type { Indicators } from "../indicators.ts";

/** Prompts for the gesture that unlocks audio while the browser blocks it. */
export function tapForSound(parent: Effect, watch: MoqWatch, indicators: Indicators): HTMLElement {
	const button = document.createElement("button");
	button.type = "button";
	button.className = "tap-for-sound";
	button.textContent = "Tap for sound";

	parent.run((effect) => {
		button.style.display = effect.get(indicators)?.audioBlocked ? "" : "none";
	});

	// The decoder resumes on any pointer or key press. Assistive technology may send only a click.
	parent.event(button, "click", () => {
		watch.audio.out.context
			.peek()
			?.resume()
			.catch(() => {});
	});

	return button;
}
