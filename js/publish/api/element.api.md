# `@moq/publish/element`

```ts
import { Audio } from "@moq/publish";
import { Broadcast } from "@moq/publish";
import { Net } from "@moq/publish";
import { Preview } from "@moq/publish";
import { Signals } from "@moq/publish";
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
	close(): void;
	connectedCallback(): void;
	readonly connection: Net.Connection;
	readonly controls: {
		announce: Signals.Signal<AnnounceMode>;
		audio: {
			muted: Signals.Signal<boolean>;
		};
		echoPath: Signals.Signal<Net.Path.Relative | undefined>;
		idle: Signals.Signal<IdleMode>;
		source: Signals.Signal<File | SourceType | undefined>;
		stats: Signals.Signal<boolean>;
		video: {
			backend: Signals.Signal<Preview.Backend>;
			preview: Signals.Signal<Preview.Mode>;
			visible: Signals.Signal<Visible>;
		};
	};
	disconnectedCallback(): void;
	get echoPath(): Net.Path.Relative | undefined;
	set echoPath(value: string | undefined);
	get idle(): IdleMode;
	set idle(value: IdleMode);
	get muted(): boolean;
	set muted(value: boolean);
	get name(): Net.Path.Valid;
	set name(value: Net.Path.Valid | string);
	static observedAttributes: readonly ["url", "versions", "name", "muted", "visible", "invisible", "source", "preview", "backend", "announce", "stats", "echo-path", "idle"];
	get preview(): Preview.Mode;
	set preview(value: Preview.Mode);
	readonly signals: Signals.Effect;
	get source(): File | SourceType | undefined;
	set source(value: File | SourceType | undefined);
	readonly sources: Signals.Readonlys<{
		audio: Signals.Signal<Source.Microphone | Source.Screen | undefined>;
		file: Signals.Signal<Source.File | undefined>;
		video: Signals.Signal<Source.Camera | Source.Screen | undefined>;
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
