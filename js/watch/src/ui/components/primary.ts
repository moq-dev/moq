import type { Effect, Getter } from "@moq/signals";
import type MoqWatch from "../../element.ts";

type Source = {
	out: {
		catalog: Getter<{ renditions: Record<string, { codec: string }> } | undefined>;
		error: Getter<Error | undefined>;
	};
};

/** Why video stopped, unless the publisher has since withdrawn or muted it. */
export function videoError(effect: Effect, { video }: Pick<MoqWatch, "video">): Error | undefined {
	return effect.get(video.source.out.config) && effect.get(video.out.error);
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
