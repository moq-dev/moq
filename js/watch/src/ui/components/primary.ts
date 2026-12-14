import type { Effect, Getter } from "@moq/signals";
import type MoqWatch from "../../element.ts";

/** The source that speaks for the broadcast: video, or audio when there is no video rendition. */
export type Primary = {
	kind: "video" | "audio";
	catalog: Getter<{ renditions: Record<string, { codec: string }> } | undefined>;
	/** Why no rendition can be chosen; a `NotSupportedError` means none can be decoded. */
	error: Getter<Error | undefined>;
};

/** Pick the {@link Primary} source, tracking the video catalog so the pick follows it. */
export function primary(effect: Effect, watch: Pick<MoqWatch, "video" | "audio">): Primary {
	// The reachability filter can leave a video section with no renditions, which counts as no video.
	const video = effect.get(watch.video.source.out.catalog);
	const hasVideo = Object.keys(video?.renditions ?? {}).length > 0;
	const { out } = hasVideo ? watch.video.source : watch.audio.source;
	return { kind: hasVideo ? "video" : "audio", catalog: out.catalog, error: out.error };
}
