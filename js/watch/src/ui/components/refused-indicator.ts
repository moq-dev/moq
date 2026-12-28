import type { Effect, Getter } from "@moq/signals";
import type { Watched } from "../status.ts";
import { notice } from "./notice.ts";

/** Says the connection failed, with a Retry button, or why the origin refused the broadcast. */
export function refusedIndicator(
	parent: Effect,
	watch: Watched & { out: { connection: Getter<{ retry(): void }> } },
): HTMLElement {
	return notice(parent, (effect) => {
		const state = effect.get(watch.out.state);
		if (state.kind !== "failed") return;
		if (state.source === "broadcast") return { text: `This broadcast was refused: ${state.message}` };
		if (state.source !== "connection") return;
		// The error means nothing to a viewer, and the connection already logged it.
		return { text: "Could not connect", retry: () => watch.out.connection.peek().retry() };
	});
}
