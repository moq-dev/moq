import { controlButton } from "@moq/browser/ui";
import type { Effect } from "@moq/signals";
import type MoqPublish from "../../element.ts";
import { camera, cameraOff, icon } from "../icons.ts";

/** Toggles whether video is published (publish.visible). Red when off. */
export function videoToggle(parent: Effect, publish: MoqPublish): HTMLElement {
	const button = controlButton(camera, "Hide video");

	parent.run((effect) => {
		const hasSource = effect.get(publish.controls.source) !== undefined;
		const hidden = effect.get(publish.controls.video.visible) === "never";
		button.disabled = !hasSource;
		button.classList.toggle("control--off", hasSource && hidden);
		button.title = hidden ? "Show video" : "Hide video";
		button.setAttribute("aria-label", button.title);
		button.replaceChildren(icon(hidden ? cameraOff : camera));
	});

	parent.event(button, "click", () => {
		publish.visible = publish.visible === "never" ? "always" : "never";
	});

	return button;
}
