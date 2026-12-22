import type { Effect } from "@moq/signals";
import type { Indicators } from "../indicators.ts";
import { notice } from "./notice.ts";

/** Shows when the player needs an update, or cannot decode the video or, lacking video, the audio. */
export function unsupportedIndicator(parent: Effect, indicators: Indicators): HTMLElement {
	return notice(parent, (effect) => {
		const text = effect.get(indicators)?.unsupported;
		return text ? { text } : undefined;
	});
}
