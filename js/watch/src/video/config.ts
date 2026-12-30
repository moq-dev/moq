import * as Catalog from "@moq/hang/catalog";
import { DEFAULT_TIMESCALE } from "@moq/hang/catalog";

/** The catalog fields that determine the demuxer and WebCodecs decoder instance. */
export type DecoderConfig = Pick<
	Catalog.VideoConfig,
	"codec" | "container" | "description" | "displayAspectWidth" | "displayAspectHeight"
> & {
	start?: Catalog.VideoConfig["start"];
	timescale?: Catalog.VideoConfig["timescale"];
	optimizeForLatency: boolean;
	interlaced: boolean;
};

/** The routing and decoder state whose changes require a new playback pipeline. */
export type PlaybackIdentity = {
	broadcast: Catalog.VideoConfig["broadcast"];
	track: Catalog.VideoConfig["track"];
	decoder: DecoderConfig;
};

/** Reduce a rendition config to the fields that require a new playback pipeline. */
export function playbackIdentity(config: Catalog.VideoConfig): PlaybackIdentity {
	return {
		broadcast: config.broadcast,
		track: config.track,
		decoder: {
			codec: config.codec,
			container: config.container,
			description: config.description,
			displayAspectWidth: config.displayAspectWidth,
			displayAspectHeight: config.displayAspectHeight,
			optimizeForLatency: config.optimizeForLatency ?? true,
			interlaced: config.interlaced ?? false,
			...(config.start === undefined
				? {}
				: {
						start: config.start,
						timescale: config.timescale ?? Catalog.u53(DEFAULT_TIMESCALE),
					}),
		},
	};
}

/** Return a stable cache key for the fields used by the WebCodecs support probe. */
export function decoderConfigKey(config: Catalog.VideoConfig): string {
	return JSON.stringify(playbackIdentity(config).decoder);
}

// Chrome configures a hardware H.264 decoder that then fails the first interlaced picture: field
// coding only shows in the SPS, and Chrome falls back to software only when configure() fails.
export function hardwareAcceleration(config: { interlaced?: boolean }): HardwareAcceleration | undefined {
	return config.interlaced ? "prefer-software" : undefined;
}

/** WebCodecs throws a `TypeError` when only one display aspect dimension is set, so forward the pair or neither. */
export function displayAspect(config: { displayAspectWidth?: number; displayAspectHeight?: number }): {
	displayAspectWidth?: number;
	displayAspectHeight?: number;
} {
	const { displayAspectWidth, displayAspectHeight } = config;
	if (displayAspectWidth === undefined || displayAspectHeight === undefined) return {};
	return { displayAspectWidth, displayAspectHeight };
}
