import type { Effect } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import type { Indicators } from "../indicators.ts";
import { notice } from "./notice.ts";

/** Says that the video failed to decode, with a Retry button. */
export function failedIndicator(parent: Effect, watch: MoqWatch, indicators: Indicators): HTMLElement {
	return notice(parent, (effect) => {
		const text = effect.get(indicators)?.failed;
		return text ? { text, retry: () => watch.video.retry() } : undefined;
	});
}
