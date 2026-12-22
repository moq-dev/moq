# `@moq/publish`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Bandwidth } from "@moq/net";
import { Connection } from "@moq/net";
import { Duration } from "@moq/clock";
import { Effect } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Instant } from "@moq/clock";
import { Origin } from "@moq/net";
import { Path } from "@moq/net";
import { Readonlys } from "@moq/signals";
import { Root } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { Stats } from "@moq/hang";
import { TextConfig } from "@moq/hang/catalog";
import { Track } from "@moq/net";
import { VideoConfig } from "@moq/hang/catalog";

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
		codec?: Audio.Codec;
		join?: Duration;
		lang?: string;
	}
	export type Constraints = Omit<MediaTrackConstraints, "aspectRatio" | "backgroundBlur" | "displaySurface" | "facingMode" | "frameRate" | "height" | "width">;
	export class Encoder {
		constructor(name: string, props?: Audio.EncoderProps);
		get capture(): Audio.Capture | undefined;
		close(): void;
		readonly config: Signal<Audio.Config | undefined>;
		readonly in: Readonlys<Audio.EncoderInput>;
		readonly muted: Signal<boolean>;
		readonly name: string;
		readonly out: Readonlys<Audio.EncoderOutput>;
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

export class Broadcast {
	constructor(props?: BroadcastProps);
	static readonly CATALOG_TRACK: "catalog.json";
	audio(name: string): Rendition<AudioConfig>;
	readonly catalog: CatalogProducer;
	close(): void;
	readonly in: Readonlys<BroadcastInput>;
	readonly out: Readonlys<BroadcastOutput>;
	text(name: string): Rendition<TextConfig>;
	video(name: string): Rendition<VideoConfig>;
}

export type BroadcastInput = {
	announce: Getter<boolean>;
	bandwidth?: Getter<Bandwidth.Handle | undefined>;
	display: Getter<undefined | {
		height: number;
		width: number;
	}>;
	echoPath: Getter<Path.Relative | undefined>;
	enabled: Getter<boolean>;
	flip: Getter<boolean>;
	maxAge: Getter<Duration | null | undefined>;
	name: Getter<Path.Valid>;
	onDemand: Getter<OnDemand>;
	origin: Getter<Origin.Table | undefined>;
	probe: Getter<Connection.Probe | undefined>;
	rotation: Getter<number>;
	sample: Getter<Connection.Sample | undefined>;
	stats: Getter<boolean>;
	thumbnail?: Getter<boolean>;
};

export type BroadcastOutput = {
	active: Getter<import("@moq/net").Broadcast.Producer | undefined>;
	bandwidth?: Getter<Bandwidth.Handle | undefined>;
	join: Getter<Duration | undefined>;
	renditions?: Getter<ReadonlyMap<string, RenditionInfo>>;
};

export type BroadcastProps = Inputs<BroadcastInput>;

export interface CatalogProducer {
	mutate(fn: (catalog: Root) => void): void;
}

export * as Clock from "@moq/clock";

export class EchoBandwidth {
	constructor(origin: Origin.Reader, prefix: Path.Valid);
	readonly allocator: Bandwidth.Allocator;
	close(): void;
}

export interface Fanout<T> {
	subscribe(effect: Effect, queue?: number): ReadableStream<T>;
}

export * as Hang from "@moq/hang";

export type Kind = "audio" | "text" | "video";

export namespace MediaClock {
	export function capture(at: Instant): Duration;
	export function now(): Duration;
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
		readonly in: Readonlys<Preview.RendererInput>;
		readonly out: Readonlys<Preview.RendererOutput>;
	}
	export type RendererInput = {
		backend: Getter<Preview.Backend>;
		canvas: Getter<Preview.Canvas | undefined>;
		display: Getter<undefined | {
			height: number;
			width: number;
		}>;
		enabled: Getter<boolean>;
		encoder: Getter<Video.Encoder | undefined>;
		flip: Getter<boolean>;
		frames: Getter<Fanout<VideoFrame> | undefined>;
		mode: Getter<Preview.Mode>;
		rotation: Getter<number>;
	};
	export type RendererOutput = {
		error: Getter<Error | undefined>;
	};
	export type RendererProps = Inputs<Preview.RendererInput>;
}

export class Rendition<Config> {
	close(): void;
	readonly config: Signal<Config | undefined>;
	readonly join: Signal<Duration | undefined>;
	readonly kind: Kind;
	readonly name: string;
	readonly stats: Signal<undefined | {
		bitrate?: null | number | undefined;
		bytes?: number | undefined;
		frames?: number | undefined;
		keyframes?: number | undefined;
		skipped?: number | undefined;
	}>;
	readonly track: Getter<Track.Producer | undefined>;
}

export type RenditionInfo = { [K in Kind]: {
	readonly config: Getter<undefined | {
		audio: AudioConfig;
		text: TextConfig;
		video: VideoConfig;
	}[K]>;
	readonly kind: K;
	readonly name: string;
	readonly stats: Getter<Stats.RenditionInput | undefined>;
} }[Kind];

export * as Signals from "@moq/signals";

export namespace Source {
	export class Camera {
		constructor(props?: Source.CameraProps);
		static readonly DEFAULT_CONSTRAINTS: Video.Constraints;
		close(): void;
		readonly constraints: Signal<Video.Constraints | undefined>;
		readonly device: Source.Device<"video">;
		readonly in: Readonlys<Source.CameraInput>;
		readonly out: Readonlys<Source.CameraOutput>;
		retry(): void;
	}
	export type CameraInput = {
		enabled: Getter<boolean>;
	};
	export type CameraOutput = {
		orientation: Getter<number>;
		source: Getter<Source.Media | undefined>;
		state: Getter<Source.State>;
	};
	export interface CameraProps extends Inputs<Source.CameraInput> {
		constraints?: Video.Constraints | Signal<Video.Constraints | undefined>;
		device?: Source.DeviceProps;
	}
	export class Device<Kind extends "audio" | "video"> {
		constructor(kind: Kind, props?: Source.DeviceProps);
		close(): void;
		readonly in: Readonlys<Source.DeviceInput>;
		readonly kind: Kind;
		readonly out: Readonlys<Source.DeviceOutput>;
		readonly preferred: Signal<string | undefined>;
		requestPermission(): void;
	}
	export type DeviceInput = {
		enabled: Getter<boolean>;
	};
	export type DeviceOutput = {
		active: Getter<string | undefined>;
		available: Getter<MediaDeviceInfo[] | undefined>;
		default: Getter<string | undefined>;
		permission: Getter<boolean>;
		requested: Getter<string | undefined>;
	};
	export interface DeviceProps extends Inputs<Source.DeviceInput> {
		preferred?: Signal<string | undefined> | string;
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
		readonly file: Signal<globalThis.File | undefined>;
		readonly in: Readonlys<Source.FileInput>;
		readonly out: Readonlys<Source.FileOutput>;
		prompt(): void;
	}
	export type FileInput = {
		enabled: Getter<boolean>;
	};
	export type FileOutput = {
		source: Getter<Source.Media | undefined>;
		state: Getter<Source.State>;
	};
	export interface FileProps extends Inputs<Source.FileInput> {
		file?: globalThis.File | Signal<globalThis.File | undefined>;
	}
	export type Media = {
		audio?: Audio.Source;
		video?: Video.Source;
	};
	export class Microphone {
		constructor(props?: Source.MicrophoneProps);
		close(): void;
		readonly constraints: Signal<Audio.Constraints | undefined>;
		readonly device: Source.Device<"audio">;
		readonly in: Readonlys<Source.MicrophoneInput>;
		readonly out: Readonlys<Source.MicrophoneOutput>;
		retry(): void;
	}
	export type MicrophoneInput = {
		enabled: Getter<boolean>;
	};
	export type MicrophoneOutput = {
		source: Getter<Source.Media | undefined>;
		state: Getter<Source.State>;
	};
	export interface MicrophoneProps extends Inputs<Source.MicrophoneInput> {
		constraints?: Audio.Constraints | Signal<Audio.Constraints | undefined>;
		device?: Source.DeviceProps;
	}
	export class Screen {
		constructor(props?: Source.ScreenProps);
		readonly audio: Signal<Audio.Constraints | boolean | undefined>;
		close(): void;
		readonly in: Readonlys<Source.ScreenInput>;
		readonly out: Readonlys<Source.ScreenOutput>;
		readonly video: Signal<Video.Constraints | boolean | undefined>;
	}
	export type ScreenInput = {
		enabled: Getter<boolean>;
	};
	export type ScreenOutput = {
		source: Getter<Source.Media | undefined>;
		state: Getter<Source.State>;
	};
	export interface ScreenProps extends Inputs<Source.ScreenInput> {
		audio?: Audio.Constraints | Signal<Audio.Constraints | boolean | undefined> | boolean;
		video?: Video.Constraints | Signal<Video.Constraints | boolean | undefined> | boolean;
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

export function assets(url: URL | string): void;

export function latestFrame(effect: Effect, frames: Fanout<VideoFrame> | Getter<Fanout<VideoFrame> | undefined>): Getter<VideoFrame | undefined>;
```
