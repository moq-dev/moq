# `@moq/publish` `Video`

```ts
import { Bandwidth } from "@moq/net";
import { Duration } from "@moq/clock";
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";
import { Signal } from "@moq/signals";
import { Stats } from "@moq/hang";
import { VideoConfig } from "@moq/hang/catalog";

export namespace Video {
	export class Capture {
		constructor(props?: Video.CaptureProps);
		close(): void;
		readonly in: Readonlys<Video.CaptureInput>;
		readonly out: Readonlys<Video.CaptureOutput>;
	}
	export type CaptureInput = {
		orientation: Getter<number>;
		source: Getter<Video.Source | undefined>;
	};
	export type CaptureOutput = {
		display: Getter<undefined | {
			height: number;
			scale?: number;
			width: number;
		}>;
		frames: Getter<Fanout<VideoFrame> | undefined>;
		rotation: Getter<number>;
	};
	export type CaptureProps = Inputs<Video.CaptureInput>;
	export interface Config {
		bitrateScale?: number;
		codec?: string;
		frameRate?: number;
		join?: Duration;
		maxBitrate?: number;
		maxPixels?: number;
		maxScale?: number;
	}
	export type Constraints = Omit<MediaTrackConstraints, "autoGainControl" | "channelCount" | "echoCancellation" | "noiseSuppression" | "sampleRate" | "sampleSize"> & {
		resizeMode?: "crop-and-scale" | "none";
	};
	export class Encoder {
		constructor(name: string, props?: Video.EncoderProps);
		get capture(): Video.Capture | undefined;
		close(): void;
		readonly config: Signal<Video.Config | undefined>;
		cut(): void;
		readonly in: Readonlys<Video.EncoderInput>;
		readonly name: string;
		readonly out: Readonlys<Video.EncoderOutput>;
		retry(): void;
	}
	export type EncoderInput = {
		bandwidth: Getter<Bandwidth.Handle | undefined>;
		broadcast: Getter<Broadcast | undefined>;
		capture: Getter<Video.Capture | undefined>;
		enabled: Getter<boolean>;
	};
	export type EncoderOutput = {
		active: Getter<boolean>;
		catalog: Getter<VideoConfig | undefined>;
		error: Getter<Error | undefined>;
		resolved: Getter<VideoEncoderConfig | undefined>;
		stats: Getter<Video.Stats>;
	};
	export type EncoderProps = Inputs<Video.EncoderInput> & {
		config?: Video.Config | Signal<Video.Config | undefined>;
	};
	export interface FrameSource {
		frameRate?: number;
		frames: ReadableStream<VideoFrame>;
	}
	export type Rendition = import("@moq/publish").Rendition<VideoConfig>;
	export type Source = Video.FrameSource | Video.SourceConfig | Video.StreamTrack;
	export interface SourceConfig {
		scale?: number;
		track: Video.StreamTrack;
	}
	export type Stats = Required<Pick<Stats.RenditionInput, "bytes" | "frames" | "keyframes" | "skipped">> & {
		bitrate?: NonNullable<Stats.RenditionInput["bitrate"]>;
	};
	export interface StreamTrack extends MediaStreamTrack {
		clone(): Video.StreamTrack;
		getSettings(): Video.TrackSettings;
		kind: "video";
	}
	export interface TrackSettings {
		aspectRatio: number;
		deviceId: string;
		facingMode: "environment" | "left" | "right" | "user";
		frameRate?: number;
		groupId: string;
		height: number;
		resizeMode: "crop-and-scale" | "none";
		width: number;
	}
}
```
