import type { Effect, Getter } from "@moq/signals";
import type MoqWatch from "../../element.ts";

type Source = {
	pending: Getter<boolean>;
	out: {
		catalog: Getter<{ renditions: Record<string, { codec: string }> } | undefined>;
		available: Getter<Record<string, unknown>>;
		error: Getter<Error | undefined>;
	};
};

/** A nonempty catalog can have no playable renditions while probes are still running. */
export function unsupported(effect: Effect, source: Source): boolean {
	return (
		Object.keys(effect.get(source.out.catalog)?.renditions ?? {}).length > 0 &&
		!effect.get(source.pending) &&
		Object.keys(effect.get(source.out.available)).length === 0
	);
}

/** Video speaks for the broadcast unless the reachability filter left no video renditions. */
export function primary(
	effect: Effect,
	watch: Pick<MoqWatch, "video" | "audio">,
): {
	kind: "video" | "audio";
	source: Source;
} {
	const video = effect.get(watch.video.source.out.catalog);
	const kind = Object.keys(video?.renditions ?? {}).length > 0 ? "video" : "audio";
	return { kind, source: watch[kind].source };
}
