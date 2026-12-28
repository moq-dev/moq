import type { Effect } from "@moq/signals";
import type { Watched } from "../status.ts";
import { notice } from "./notice.ts";

/** Shows when the player needs an update, or cannot decode the video or, lacking video, the audio. */
export function unsupportedIndicator(parent: Effect, watch: Watched): HTMLElement {
	return notice(parent, (effect) => {
		const state = effect.get(watch.out.state);
		if (state.kind !== "unsupported") return;
		if (state.reason === "catalog") return { text: "Update your player to watch this broadcast" };
		const codecs = state.codecs?.length ? `: ${state.codecs.join(", ")}` : "";
		return { text: `This ${state.reason} codec is not supported by your browser${codecs}` };
	});
}
