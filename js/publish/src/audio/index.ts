import type * as Catalog from "@moq/hang/catalog";
import type { Rendition as BaseRendition } from "../rendition.ts";

export {
	type AudioFrame,
	Capture,
	type CaptureInput,
	type CaptureOutput,
	type CaptureProps,
	type Format,
} from "./capture.ts";
export {
	type Aac,
	type AacConfig,
	type Codec,
	type Config,
	Encoder,
	type EncoderInput,
	type EncoderOutput,
	type EncoderProps,
	type Opus,
	type OpusConfig,
	type Stats,
} from "./encoder.ts";
export type {
	CodecMime,
	Constraints,
	Kind,
	SampleSource,
	Source,
	SourceConfig,
	StreamTrack,
	TrackSettings,
} from "./types.ts";

/** A registered audio rendition on a Broadcast. See {@link BaseRendition}. */
export type Rendition = BaseRendition<Catalog.AudioConfig>;
