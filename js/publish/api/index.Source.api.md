# `@moq/publish` `Source`

```ts
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";
import { Signal } from "@moq/signals";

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
		error: Getter<Error | undefined>;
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
		error: Getter<Error | undefined>;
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
		error: Getter<Error | undefined>;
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
		error: Getter<Error | undefined>;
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
```
