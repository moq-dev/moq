import type { Effect, Getter } from "@moq/signals";
import type MoqWatch from "../../element.ts";

type Source = {
	out: {
		catalog: Getter<{ renditions: Record<string, { codec: string }> } | undefined>;
		error: Getter<Error | undefined>;
	};
};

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
