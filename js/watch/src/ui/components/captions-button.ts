import { controlButton } from "@moq/browser/ui";
import type { Effect } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { renderable } from "../../text/source.ts";
import { captions as captionsIcon } from "../icons.ts";

/**
 * CC button toggling captions on and off.
 *
 * Hidden entirely when the broadcast publishes no text rendition the player can render, so a
 * caption-less stream gets no dead control. Toggling on selects the first; the Captions tab in the
 * settings panel is where a viewer picks between several.
 */
export function captionsButton(parent: Effect, watch: MoqWatch): HTMLElement {
	const button = controlButton(captionsIcon, "Captions");

	parent.run((effect) => {
		const available = Object.values(effect.get(watch.text.out.available)).some(renderable);
		const selected = effect.get(watch.controls.text.target);
		const on = selected !== undefined;

		// `.control` sets `display: flex`, which beats the UA rule for the `hidden` attribute, so
		// drop it out of layout the same way the live badge does.
		button.style.display = available ? "" : "none";
		button.classList.toggle("control--active", on);
		button.title = on ? "Turn off captions" : "Turn on captions";
		button.setAttribute("aria-label", button.title);
		button.setAttribute("aria-pressed", String(on));
	});

	parent.event(button, "click", () => {
		// Toggling on picks the first one it can render; the settings tab handles choosing among several.
		const first = Object.entries(watch.text.out.available.peek()).find(([, config]) => renderable(config))?.[0];
		watch.captions = watch.controls.text.target.peek() !== undefined ? undefined : first;
	});

	return button;
}
