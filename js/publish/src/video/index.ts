import type * as Catalog from "@moq/hang/catalog";
import type { Rendition as BaseRendition } from "../rendition.ts";

export { Capture, type CaptureInput, type CaptureOutput, type CaptureProps } from "./capture.ts";
export {
	type Config,
	Encoder,
	type EncoderInput,
	type EncoderOutput,
	type EncoderProps,
	type Stats,
} from "./encoder.ts";
export type { Constraints, FrameSource, Source, SourceConfig, StreamTrack, TrackSettings } from "./types.ts";

/** A registered video rendition on a Broadcast. See {@link BaseRendition}. */
export type Rendition = BaseRendition<Catalog.VideoConfig>;
