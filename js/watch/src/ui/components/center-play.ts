import type { Effect } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { icon, play } from "../icons.ts";
import { primary, videoError } from "./primary.ts";

/** A large centered play button shown while paused and playback can start. */
export function centerPlay(parent: Effect, watch: MoqWatch): HTMLElement {
	const button = document.createElement("button");
	button.type = "button";
	button.className = "center-play flex-center";
	button.title = "Play";
	button.setAttribute("aria-label", "Play");
	button.replaceChildren(icon(play));

	parent.run((effect) => {
		const paused = effect.get(watch.controls.paused);
		const sourceError = effect.get(primary(effect, watch).source.out.error) ?? videoError(effect, watch);
		const broadcast = watch.out.broadcast ? effect.get(watch.out.broadcast) : watch.broadcast;
		const refused = effect.get(broadcast.out.error);
		const unsupported = effect.get(broadcast.out.status) === "unsupported";
		const disconnected = effect.get(effect.get(watch.out.connection).error);
		button.style.display = paused && !sourceError && !refused && !unsupported && !disconnected ? "" : "none";
	});

	parent.event(button, "click", () => {
		watch.paused = false;
	});

	return button;
}
