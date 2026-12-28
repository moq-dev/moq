# `@moq/room` `Local`

```ts
import { Audio } from "@moq/publish";
import { Broadcast } from "@moq/publish";
import { Getter } from "@moq/signals";
import { Signal } from "@moq/signals";
import { SignalInit } from "@moq/signals";
import { Video } from "@moq/publish";

export namespace Local {
	export interface Audio {
		readonly blocked: Getter<boolean>;
		readonly config: Signal<Audio.Config | undefined>;
		readonly error: Getter<Error | undefined>;
		retry(): void;
		readonly root: Getter<AudioNode | undefined>;
		readonly volume: Signal<number>;
	}
	export interface AudioProps {
		config?: SignalInit<Audio.Config | undefined>;
		volume?: SignalInit<number>;
	}
	export interface Camera {
		readonly broadcast: Broadcast;
		readonly capture: Video.Capture;
		readonly enabled: Signal<boolean>;
		readonly error: Getter<Error | undefined>;
		retry(): void;
		readonly source: import("@moq/publish").Source.Camera;
	}
	export interface CameraProps {
		constraints?: SignalInit<Video.Constraints | undefined>;
		enabled?: SignalInit<boolean>;
		renditions?: Local.Renditions;
	}
	export interface Microphone extends Local.Audio {
		readonly enabled: Signal<boolean>;
		readonly source: import("@moq/publish").Source.Microphone;
	}
	export interface MicrophoneProps extends Local.AudioProps {
		constraints?: SignalInit<Audio.Constraints | undefined>;
		enabled?: SignalInit<boolean>;
	}
	export type Renditions = Readonly<Record<string, SignalInit<Video.Config | undefined>>>;
	export interface Screen {
		readonly audio: Local.Audio;
		readonly broadcast: Broadcast;
		readonly capture: Video.Capture;
		readonly enabled: Signal<boolean>;
		readonly error: Getter<Error | undefined>;
		retry(): void;
		readonly source: import("@moq/publish").Source.Screen;
	}
	export interface ScreenProps {
		audio?: Local.AudioProps & {
			constraints?: SignalInit<Audio.Constraints | boolean | undefined>;
		};
		constraints?: SignalInit<Video.Constraints | boolean | undefined>;
		enabled?: SignalInit<boolean>;
		renditions?: Local.Renditions;
	}
}
```
