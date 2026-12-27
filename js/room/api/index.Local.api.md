# `@moq/room` `Local`

```ts
import { Audio } from "@moq/publish";
import { Broadcast } from "@moq/publish";
import { Getter } from "@moq/signals";
import { Signal } from "@moq/signals";
import { Source } from "@moq/publish";
import { Video } from "@moq/publish";

export namespace Local {
	export interface Camera {
		readonly broadcast: Broadcast;
		readonly capture: Video.Capture;
		readonly enabled: Signal<boolean>;
		readonly error?: Getter<Error | undefined>;
		retry?(): void;
		readonly source: Source.Camera;
	}
	export interface Microphone {
		readonly blocked?: Getter<boolean>;
		readonly config: Signal<Audio.Config | undefined>;
		readonly enabled: Signal<boolean>;
		readonly error?: Getter<Error | undefined>;
		retry?(): void;
		readonly root: Getter<AudioNode | undefined>;
		readonly source: Source.Microphone;
		readonly volume: Signal<number>;
	}
	export interface Screen {
		readonly audio: {
			readonly blocked?: Getter<boolean>;
			readonly config: Signal<Audio.Config | undefined>;
			readonly error?: Getter<Error | undefined>;
			retry?(): void;
			readonly root: Getter<AudioNode | undefined>;
		};
		readonly broadcast: Broadcast;
		readonly capture: Video.Capture;
		readonly enabled: Signal<boolean>;
		readonly error?: Getter<Error | undefined>;
		retry?(): void;
		readonly source: Source.Screen;
	}
}
```
