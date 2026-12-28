import type { Effect, Getter } from "@moq/signals";
import { isOn, type Watched } from "../status.ts";

/** Prompts for the gesture that unlocks audio while the browser blocks it. */
export function tapForSound(
	parent: Effect,
	watch: Watched & { audio: { out: { context: Getter<AudioContext | undefined> } } },
): HTMLElement {
	const button = document.createElement("button");
	button.type = "button";
	button.className = "tap-for-sound";
	button.textContent = "Tap for sound";

	parent.run((effect) => {
		const state = effect.get(watch.out.state);
		button.style.display = isOn(state) && state.audioBlocked ? "" : "none";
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
