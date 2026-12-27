# `@moq/publish/element`

```ts
import { Audio } from "@moq/publish";
import { Broadcast } from "@moq/publish";
import { Connection } from "@moq/net";
import { Effect } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Path } from "@moq/net";
import { Preview } from "@moq/publish";
import { Readonlys } from "@moq/signals";
import { Signal } from "@moq/signals";
import { Source } from "@moq/publish";
import { Video } from "@moq/publish";

export type AnnounceMode = "always" | "source";

export type IdleMode = "hold" | "release";

export type SourceType = "camera" | "file" | "screen";

export type Visible = "always" | "never";

export default class extends HTMLElement {
	constructor();
	get announce(): AnnounceMode;
	set announce(value: AnnounceMode);
	attributeChangedCallback(name: "announce" | "backend" | "echo-path" | "idle" | "invisible" | "muted" | "name" | "preview" | "source" | "stats" | "url" | "versions" | "visible", oldValue: null | string, newValue: null | string): void;
	readonly audio: Audio.Encoder;
	get backend(): Preview.Backend;
	set backend(value: Preview.Backend);
	readonly broadcast: Broadcast;
	readonly cameraError: Getter<Error | undefined>;
	close(): void;
	connectedCallback(): void;
	get connection(): Connection;
	set connection(value: Connection | undefined);
	readonly controls: {
		announce: Signal<AnnounceMode>;
		audio: {
			muted: Signal<boolean>;
		};
		echoPath: Signal<Path.Relative | undefined>;
		idle: Signal<IdleMode>;
		source: Signal<File | SourceType | undefined>;
		stats: Signal<boolean>;
		video: {
			backend: Signal<Preview.Backend>;
			preview: Signal<Preview.Mode>;
			visible: Signal<Visible>;
		};
	};
	disconnectedCallback(): void;
	get echoPath(): Path.Relative | undefined;
	set echoPath(value: string | undefined);
	get idle(): IdleMode;
	set idle(value: IdleMode);
	get muted(): boolean;
	set muted(value: boolean);
	get name(): Path.Valid;
	set name(value: Path.Valid | string);
	static observedAttributes: readonly ["url", "versions", "name", "muted", "visible", "invisible", "source", "preview", "backend", "announce", "stats", "echo-path", "idle"];
	readonly out: {
		readonly connection: Getter<Connection>;
	};
	get preview(): Preview.Mode;
	set preview(value: Preview.Mode);
	readonly signals: Effect;
	get source(): File | SourceType | undefined;
	set source(value: File | SourceType | undefined);
	readonly sources: Readonlys<{
		audio: Signal<Source.Microphone | Source.Screen | undefined>;
		file: Signal<Source.File | undefined>;
		video: Signal<Source.Camera | Source.Screen | undefined>;
	}>;
	get stats(): boolean;
	set stats(value: boolean);
	get url(): URL | undefined;
	set url(value: URL | string | undefined);
	get versions(): readonly string[] | undefined;
	set versions(value: readonly string[] | undefined);
	readonly video: Video.Encoder;
	get visible(): Visible;
	set visible(value: Visible);
}
```
