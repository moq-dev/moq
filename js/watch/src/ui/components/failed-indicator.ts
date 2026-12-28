import type { Effect } from "@moq/signals";
import type { Watched } from "../status.ts";
import { type Notice, notice } from "./notice.ts";

/** Says that the broadcast is there and could not play, with a Retry button where retrying can help. */
export function failedIndicator(parent: Effect, watch: Watched & { video: { retry(): void } }): HTMLElement {
	return notice(parent, (effect): Notice | undefined => {
		const state = effect.get(watch.out.state);
		if (state.kind !== "failed") return undefined;
		switch (state.source) {
			case "video":
				return { text: "Could not play this video", retry: () => watch.video.retry() };
			case "renderer":
				return { text: "Could not play this video" };
			case "audio":
				return { text: "Could not play this audio" };
			case "catalog":
				return { text: "Could not read this broadcast" };
			default:
				return undefined;
		}
	});
}
