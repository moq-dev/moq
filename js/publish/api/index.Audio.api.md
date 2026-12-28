# `@moq/publish` `Audio`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Bandwidth } from "@moq/net";
import { Duration } from "@moq/clock";
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";
import { Signal } from "@moq/signals";
import { Stats } from "@moq/hang";

export namespace Audio {
	export type Aac = Audio.AacConfig | "aac";
	export type AacConfig = {
		bitrate?: number;
		mime: "aac";
	};
	export interface AudioFrame {
		channels: Float32Array[];
		timestamp: Duration;
	}
	export class Capture {
		constructor(props?: Audio.CaptureProps);
		readonly channelCount: Signal<number | undefined>;
		close(): void;
		readonly in: Readonlys<Audio.CaptureInput>;
		readonly out: Readonlys<Audio.CaptureOutput>;
		readonly sampleRate: Signal<number | undefined>;
	}
	export type CaptureInput = {
		enabled: Getter<boolean>;
		source: Getter<Audio.Source | undefined>;
	};
	export type CaptureOutput = {
		format: Getter<Audio.Format | undefined>;
		frames: Getter<Fanout<Audio.AudioFrame> | undefined>;
		root: Getter<AudioNode | undefined>;
	};
	export type CaptureProps = Inputs<Audio.CaptureInput> & {
		channelCount?: Signal<number | undefined> | number;
		sampleRate?: Signal<number | undefined> | number;
	};
	export type Codec = Audio.Aac | Audio.Opus;
	export type CodecMime = "aac" | "opus";
	export interface Config {
		autoselect?: boolean;
		codec?: Audio.Codec;
		join?: Duration;
		lang?: string;
		preference?: number;
	}
	export type Constraints = Omit<MediaTrackConstraints, "aspectRatio" | "backgroundBlur" | "displaySurface" | "facingMode" | "frameRate" | "height" | "width">;
	export class Encoder {
		constructor(name: string, props?: Audio.EncoderProps);
		get capture(): Audio.Capture | undefined;
		close(): void;
		readonly config: Signal<Audio.Config | undefined>;
		flush(): Promise<void>;
		readonly in: Readonlys<Audio.EncoderInput>;
		readonly muted: Signal<boolean>;
		readonly name: string;
		readonly out: Readonlys<Audio.EncoderOutput>;
		retry(): void;
		readonly volume: Signal<number>;
	}
	export type EncoderInput = {
		bandwidth: Getter<Bandwidth.Handle | undefined>;
		broadcast: Getter<Broadcast | undefined>;
		capture: Getter<Audio.Capture | undefined>;
		enabled: Getter<boolean>;
	};
	export type EncoderOutput = {
		active: Getter<boolean>;
		catalog: Getter<AudioConfig | undefined>;
		error: Getter<Error | undefined>;
		root: Getter<AudioNode | undefined>;
		stats: Getter<Audio.Stats>;
	};
	export type EncoderProps = Inputs<Audio.EncoderInput> & {
		config?: Audio.Config | Signal<Audio.Config | undefined>;
		muted?: Signal<boolean> | boolean;
		volume?: Signal<number> | number;
	};
	export interface Format {
		channelCount: number;
		sampleRate: number;
	}
	export type Kind = "music" | "voice";
	export type Opus = Audio.OpusConfig | "opus";
	export type OpusConfig = {
		bitrate?: number;
		complexity?: number;
		frameDuration?: Duration;
		mime: "opus";
		packetlossperc?: number;
		useinbandfec?: boolean;
	};
	export type Rendition = import("@moq/publish").Rendition<AudioConfig>;
	export interface SampleSource {
		channelCount: number;
		kind?: Audio.Kind;
		sampleRate: number;
		samples: ReadableStream<AudioData>;
	}
	export type Source = Audio.SampleSource | Audio.SourceConfig | Audio.StreamTrack;
	export interface SourceConfig {
		kind?: Audio.Kind;
		track: Audio.StreamTrack;
	}
	export type Stats = Required<Pick<Stats.RenditionInput, "bytes" | "frames">> & {
		bitrate?: NonNullable<Stats.RenditionInput["bitrate"]>;
	};
	export interface StreamTrack extends MediaStreamTrack {
		clone(): Audio.StreamTrack;
		getSettings(): Audio.TrackSettings;
		kind: "audio";
	}
	export interface TrackSettings {
		autoGainControl?: boolean;
		channelCount?: number;
		deviceId: string;
		echoCancellation?: boolean;
		groupId: string;
		noiseSuppression?: boolean;
		sampleRate: number;
		sampleSize?: number;
	}
}
```
