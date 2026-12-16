# `@moq/publish`

```ts
export namespace Audio {
	export type Aac = Audio.AacConfig | "aac";
	export type AacConfig = {
		bitrate?: number;
		mime: "aac";
	};
	export interface AudioFrame {
		channels: Float32Array[];
		timestamp: Clock.Duration;
	}
	export class Capture {
		constructor(props?: Audio.CaptureProps);
		readonly channelCount: Signals.Signal<number | undefined>;
		close(): void;
		readonly in: Signals.Readonlys<Audio.CaptureInput>;
		readonly out: Signals.Readonlys<Audio.CaptureOutput>;
		readonly sampleRate: Signals.Signal<number | undefined>;
	}
	export type CaptureInput = {
		enabled: Signals.Getter<boolean>;
		source: Signals.Getter<Audio.Source | undefined>;
	};
	export type CaptureOutput = {
		format: Signals.Getter<Audio.Format | undefined>;
		frames: Signals.Getter<Fanout<Audio.AudioFrame> | undefined>;
		root: Signals.Getter<AudioNode | undefined>;
	};
	export type CaptureProps = Signals.Inputs<Audio.CaptureInput> & {
		channelCount?: Signals.Signal<number | undefined> | number;
		sampleRate?: Signals.Signal<number | undefined> | number;
	};
	export type Codec = Audio.Aac | Audio.Opus;
	export type CodecMime = "aac" | "opus";
	export interface Config {
		codec?: Audio.Codec;
		join?: Clock.Duration;
		lang?: string;
	}
	export type Constraints = Omit<MediaTrackConstraints, "aspectRatio" | "backgroundBlur" | "displaySurface" | "facingMode" | "frameRate" | "height" | "width">;
	export class Encoder {
		constructor(name: string, props?: Audio.EncoderProps);
		get capture(): Audio.Capture | undefined;
		close(): void;
		readonly config: Signals.Signal<Audio.Config | undefined>;
		readonly in: Signals.Readonlys<Audio.EncoderInput>;
		readonly muted: Signals.Signal<boolean>;
		readonly name: string;
		readonly out: Signals.Readonlys<Audio.EncoderOutput>;
		readonly volume: Signals.Signal<number>;
	}
	export type EncoderInput = {
		bandwidth: Signals.Getter<Net.Bandwidth.Handle | undefined>;
		broadcast: Signals.Getter<Broadcast | undefined>;
		capture: Signals.Getter<Audio.Capture | undefined>;
		enabled: Signals.Getter<boolean>;
	};
	export type EncoderOutput = {
		active: Signals.Getter<boolean>;
		catalog: Signals.Getter<Hang.Catalog.AudioConfig | undefined>;
		error: Signals.Getter<Error | undefined>;
		root: Signals.Getter<AudioNode | undefined>;
		stats: Signals.Getter<Audio.Stats>;
	};
	export type EncoderProps = Signals.Inputs<Audio.EncoderInput> & {
		config?: Audio.Config | Signals.Signal<Audio.Config | undefined>;
		muted?: Signals.Signal<boolean> | boolean;
		volume?: Signals.Signal<number> | number;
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
		frameDuration?: Clock.Duration;
		mime: "opus";
		packetlossperc?: number;
		useinbandfec?: boolean;
	};
	export type Rendition = import("@moq/publish").Rendition<Hang.Catalog.AudioConfig>;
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
	export type Stats = Required<Pick<Hang.Stats.RenditionInput, "bytes" | "frames">> & {
		bitrate?: NonNullable<Hang.Stats.RenditionInput["bitrate"]>;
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

export class Broadcast {
	constructor(props?: BroadcastProps);
	static readonly CATALOG_TRACK: "catalog.json";
	audio(name: string): Rendition<Hang.Catalog.AudioConfig>;
	readonly catalog: CatalogProducer;
	close(): void;
	readonly in: Signals.Readonlys<BroadcastInput>;
	readonly out: Signals.Readonlys<BroadcastOutput>;
	text(name: string): Rendition<Hang.Catalog.TextConfig>;
	video(name: string): Rendition<Hang.Catalog.VideoConfig>;
}

export type BroadcastInput = {
	announce: Signals.Getter<boolean>;
	display: Signals.Getter<undefined | {
		height: number;
		width: number;
	}>;
	echoPath: Signals.Getter<Net.Path.Relative | undefined>;
	enabled: Signals.Getter<boolean>;
	flip: Signals.Getter<boolean>;
	maxAge: Signals.Getter<Clock.Duration | null | undefined>;
	name: Signals.Getter<Net.Path.Valid>;
	onDemand: Signals.Getter<OnDemand>;
	origin: Signals.Getter<Net.Origin.Table | undefined>;
	probe: Signals.Getter<Net.Connection.Probe | undefined>;
	rotation: Signals.Getter<number>;
	sample: Signals.Getter<Net.Connection.Sample | undefined>;
	stats: Signals.Getter<boolean>;
};

export type BroadcastOutput = {
	active: Signals.Getter<Net.Broadcast.Producer | undefined>;
	join: Signals.Getter<Clock.Duration | undefined>;
};

export type BroadcastProps = Signals.Inputs<BroadcastInput>;

export interface CatalogProducer {
	mutate(fn: (catalog: Hang.Catalog.Root) => void): void;
}

export * as Clock from "@moq/clock";

export interface Fanout<T> {
	subscribe(effect: Signals.Effect, queue?: number): ReadableStream<T>;
}

export * as Hang from "@moq/hang";

export type Kind = "audio" | "text" | "video";

export namespace MediaClock {
	export function capture(at: Clock.Instant): Clock.Duration;
	export function now(): Clock.Duration;
}

export * as Net from "@moq/net";

export type OnDemand = "all" | "off" | "retain";

export namespace Preview {
	export type Backend = "2d" | "auto" | "webgpu";
	export type Canvas = HTMLCanvasElement | OffscreenCanvas;
	export type Mode = "encoded" | "none" | "source";
	export class Renderer {
		constructor(props?: Preview.RendererProps);
		close(): void;
		readonly in: Signals.Readonlys<Preview.RendererInput>;
		readonly out: Signals.Readonlys<Preview.RendererOutput>;
	}
	export type RendererInput = {
		backend: Signals.Getter<Preview.Backend>;
		canvas: Signals.Getter<Preview.Canvas | undefined>;
		display: Signals.Getter<undefined | {
			height: number;
			width: number;
		}>;
		enabled: Signals.Getter<boolean>;
		encoder: Signals.Getter<Video.Encoder | undefined>;
		flip: Signals.Getter<boolean>;
		frames: Signals.Getter<Fanout<VideoFrame> | undefined>;
		mode: Signals.Getter<Preview.Mode>;
		rotation: Signals.Getter<number>;
	};
	export type RendererOutput = {
		error: Signals.Getter<Error | undefined>;
	};
	export type RendererProps = Signals.Inputs<Preview.RendererInput>;
}

export class Rendition<Config> {
	close(): void;
	readonly config: Signals.Signal<Config | undefined>;
	readonly join: Signals.Signal<Clock.Duration | undefined>;
	readonly kind: Kind;
	readonly name: string;
	readonly stats: Signals.Signal<undefined | {
		bitrate?: null | number | undefined;
		bytes?: number | undefined;
		frames?: number | undefined;
		keyframes?: number | undefined;
		skipped?: number | undefined;
	}>;
	readonly track: Signals.Getter<Net.Track.Producer | undefined>;
}

export * as Signals from "@moq/signals";

export namespace Source {
	export class Camera {
		constructor(props?: Source.CameraProps);
		static readonly DEFAULT_CONSTRAINTS: Video.Constraints;
		close(): void;
		readonly constraints: Signals.Signal<Video.Constraints | undefined>;
		readonly device: Source.Device<"video">;
		readonly in: Signals.Readonlys<Source.CameraInput>;
		readonly out: Signals.Readonlys<Source.CameraOutput>;
		retry(): void;
	}
	export type CameraInput = {
		enabled: Signals.Getter<boolean>;
	};
	export type CameraOutput = {
		orientation: Signals.Getter<number>;
		source: Signals.Getter<Source.Media | undefined>;
		state: Signals.Getter<Source.State>;
	};
	export interface CameraProps extends Signals.Inputs<Source.CameraInput> {
		constraints?: Signals.Signal<Video.Constraints | undefined> | Video.Constraints;
		device?: Source.DeviceProps;
	}
	export class Device<Kind extends "audio" | "video"> {
		constructor(kind: Kind, props?: Source.DeviceProps);
		close(): void;
		readonly in: Signals.Readonlys<Source.DeviceInput>;
		readonly kind: Kind;
		readonly out: Signals.Readonlys<Source.DeviceOutput>;
		readonly preferred: Signals.Signal<string | undefined>;
		requestPermission(): void;
	}
	export type DeviceInput = {
		enabled: Signals.Getter<boolean>;
	};
	export type DeviceOutput = {
		active: Signals.Getter<string | undefined>;
		available: Signals.Getter<MediaDeviceInfo[] | undefined>;
		default: Signals.Getter<string | undefined>;
		permission: Signals.Getter<boolean>;
		requested: Signals.Getter<string | undefined>;
	};
	export interface DeviceProps extends Signals.Inputs<Source.DeviceInput> {
		preferred?: Signals.Signal<string | undefined> | string;
	}
	export type End = {
		reason: "dismissed";
	} | {
		error: Error;
		reason: "error";
	} | {
		reason: "stopped";
	};
	export class File {
		constructor(props?: Source.FileProps);
		close(): void;
		readonly file: Signals.Signal<globalThis.File | undefined>;
		readonly in: Signals.Readonlys<Source.FileInput>;
		readonly out: Signals.Readonlys<Source.FileOutput>;
		prompt(): void;
	}
	export type FileInput = {
		enabled: Signals.Getter<boolean>;
	};
	export type FileOutput = {
		source: Signals.Getter<Source.Media | undefined>;
		state: Signals.Getter<Source.State>;
	};
	export interface FileProps extends Signals.Inputs<Source.FileInput> {
		file?: globalThis.File | Signals.Signal<globalThis.File | undefined>;
	}
	export type Media = {
		audio?: Audio.Source;
		video?: Video.Source;
	};
	export class Microphone {
		constructor(props?: Source.MicrophoneProps);
		close(): void;
		readonly constraints: Signals.Signal<Audio.Constraints | undefined>;
		readonly device: Source.Device<"audio">;
		readonly in: Signals.Readonlys<Source.MicrophoneInput>;
		readonly out: Signals.Readonlys<Source.MicrophoneOutput>;
		retry(): void;
	}
	export type MicrophoneInput = {
		enabled: Signals.Getter<boolean>;
	};
	export type MicrophoneOutput = {
		source: Signals.Getter<Source.Media | undefined>;
		state: Signals.Getter<Source.State>;
	};
	export interface MicrophoneProps extends Signals.Inputs<Source.MicrophoneInput> {
		constraints?: Audio.Constraints | Signals.Signal<Audio.Constraints | undefined>;
		device?: Source.DeviceProps;
	}
	export class Screen {
		constructor(props?: Source.ScreenProps);
		readonly audio: Signals.Signal<Audio.Constraints | boolean | undefined>;
		close(): void;
		readonly in: Signals.Readonlys<Source.ScreenInput>;
		readonly out: Signals.Readonlys<Source.ScreenOutput>;
		readonly video: Signals.Signal<Video.Constraints | boolean | undefined>;
	}
	export type ScreenInput = {
		enabled: Signals.Getter<boolean>;
	};
	export type ScreenOutput = {
		source: Signals.Getter<Source.Media | undefined>;
		state: Signals.Getter<Source.State>;
	};
	export interface ScreenProps extends Signals.Inputs<Source.ScreenInput> {
		audio?: Audio.Constraints | Signals.Signal<Audio.Constraints | boolean | undefined> | boolean;
		video?: Signals.Signal<Video.Constraints | boolean | undefined> | Video.Constraints | boolean;
	}
	export type State = {
		kind: "ended";
	} & Source.End | {
		kind: "live";
		media: Source.Media;
	} | {
		kind: "off";
	} | {
		kind: "prompting";
	};
}

export namespace Video {
	export class Capture {
		constructor(props?: Video.CaptureProps);
		close(): void;
		readonly in: Signals.Readonlys<Video.CaptureInput>;
		readonly out: Signals.Readonlys<Video.CaptureOutput>;
	}
	export type CaptureInput = {
		orientation: Signals.Getter<number>;
		source: Signals.Getter<Video.Source | undefined>;
	};
	export type CaptureOutput = {
		display: Signals.Getter<undefined | {
			height: number;
			scale?: number;
			width: number;
		}>;
		frames: Signals.Getter<Fanout<VideoFrame> | undefined>;
		rotation: Signals.Getter<number>;
	};
	export type CaptureProps = Signals.Inputs<Video.CaptureInput>;
	export interface Config {
		bitrateScale?: number;
		codec?: string;
		frameRate?: number;
		join?: Clock.Duration;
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
		readonly config: Signals.Signal<Video.Config | undefined>;
		cut(): void;
		readonly in: Signals.Readonlys<Video.EncoderInput>;
		readonly name: string;
		readonly out: Signals.Readonlys<Video.EncoderOutput>;
	}
	export type EncoderInput = {
		bandwidth: Signals.Getter<Net.Bandwidth.Handle | undefined>;
		broadcast: Signals.Getter<Broadcast | undefined>;
		capture: Signals.Getter<Video.Capture | undefined>;
		enabled: Signals.Getter<boolean>;
	};
	export type EncoderOutput = {
		active: Signals.Getter<boolean>;
		catalog: Signals.Getter<Hang.Catalog.VideoConfig | undefined>;
		error: Signals.Getter<Error | undefined>;
		resolved: Signals.Getter<VideoEncoderConfig | undefined>;
		stats: Signals.Getter<Video.Stats>;
	};
	export type EncoderProps = Signals.Inputs<Video.EncoderInput> & {
		config?: Signals.Signal<Video.Config | undefined> | Video.Config;
	};
	export interface FrameSource {
		frameRate?: number;
		frames: ReadableStream<VideoFrame>;
	}
	export type Rendition = import("@moq/publish").Rendition<Hang.Catalog.VideoConfig>;
	export type Source = Video.FrameSource | Video.SourceConfig | Video.StreamTrack;
	export interface SourceConfig {
		scale?: number;
		track: Video.StreamTrack;
	}
	export type Stats = Required<Pick<Hang.Stats.RenditionInput, "bytes" | "frames" | "keyframes" | "skipped">> & {
		bitrate?: NonNullable<Hang.Stats.RenditionInput["bitrate"]>;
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

export function assets(url: URL | string): void;

export function latestFrame(effect: Signals.Effect, frames: Fanout<VideoFrame> | Signals.Getter<Fanout<VideoFrame> | undefined>): Signals.Getter<VideoFrame | undefined>;
```
