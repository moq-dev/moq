import { controlButton } from "@moq/browser/ui";
import type { Effect } from "@moq/signals";
import type MoqPublish from "../../element.ts";
import { icon, micOff, microphone } from "../icons.ts";

/** Toggles whether audio is published (publish.muted). Red when muted. */
export function audioToggle(parent: Effect, publish: MoqPublish): HTMLElement {
	const button = controlButton(microphone, "Mute audio");

	parent.run((effect) => {
		const hasSource = effect.get(publish.controls.source) !== undefined;
		const muted = effect.get(publish.controls.audio.muted);
		button.disabled = !hasSource;
		button.classList.toggle("control--off", hasSource && muted);
		button.title = muted ? "Unmute audio" : "Mute audio";
		button.setAttribute("aria-label", button.title);
		button.replaceChildren(icon(muted ? micOff : microphone));
	});

	parent.event(button, "click", () => {
		publish.muted = !publish.muted;
	});

	return button;
}
