import type { Effect } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import type { Indicators } from "../indicators.ts";
import { notice } from "./notice.ts";

/** Says the connection failed, with a Retry button, or why the origin refused the broadcast. */
export function refusedIndicator(parent: Effect, watch: MoqWatch, indicators: Indicators): HTMLElement {
	return notice(parent, (effect) => {
		const refused = effect.get(indicators)?.refused;
		if (!refused) return;
		const connection = effect.get(watch.out.connection);
		// Only the connection can be redialed from here.
		return { text: refused, retry: effect.get(connection.error) ? () => connection.retry() : undefined };
	});
}
