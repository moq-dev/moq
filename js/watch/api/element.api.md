# `@moq/watch/element`

```ts
import { Audio } from "@moq/watch";
import { Broadcast } from "@moq/watch";
import { CatalogFormat } from "@moq/watch";
import { Clock } from "@moq/watch";
import { Delay } from "@moq/watch";
import { Hang } from "@moq/watch";
import { Net } from "@moq/watch";
import { Signals } from "@moq/watch";
import { Sync } from "@moq/watch";
import { Text } from "@moq/watch";
import { Timeline } from "@moq/watch";
import { TimelineDelay } from "@moq/watch";
import { Video } from "@moq/watch";

export class MoqSync extends HTMLElement {
	constructor();
	attributeChangedCallback(name: "delay" | "cap", oldValue: string | null, newValue: string | null): void;
	get cap(): Clock.Duration;
	set cap(value: Clock.Duration);
	close(): void;
	connectedCallback(): void;
	readonly controls: {
		cap: Signals.Signal<Clock.Duration>;
		delay: Signals.Signal<TimelineDelay>;
	};
	get delay(): TimelineDelay;
	set delay(value: TimelineDelay);
	disconnectedCallback(): void;
	static observedAttributes: readonly ["delay", "cap"];
	get timeline(): Timeline;
}

export default class extends HTMLElement {
	constructor();
	attributeChangedCallback(name: "delay" | "url" | "lookahead" | "stretch" | "echo" | "name" | "follow" | "volume" | "muted" | "paused" | "visible" | "backend" | "versions" | "video-priority" | "audio-priority" | "announced" | "buffer" | "catalog-format" | "captions", oldValue: string | null, newValue: string | null): void;
	readonly audio: Audio.Decoder;
	get audioPriority(): number;
	set audioPriority(value: number);
	get backend(): Video.Backend;
	set backend(value: Video.Backend);
	readonly broadcast: Broadcast;
	get captions(): string | undefined;
	set captions(value: string | undefined);
	get catalog(): Hang.Catalog.Root | undefined;
	set catalog(value: Hang.Catalog.Root | undefined);
	get catalogFormat(): CatalogFormat | undefined;
	set catalogFormat(value: CatalogFormat | undefined);
	connectedCallback(): void;
	readonly connection: Net.Connection;
	readonly controls: {
		audio: {
			muted: Signals.Signal<boolean>;
			priority: Signals.Signal<number>;
			target: Signals.Signal<Audio.Target | undefined>;
			volume: Signals.Signal<number>;
		};
		delay: Signals.Signal<Delay>;
		lookahead: Signals.Signal<Clock.Duration>;
		paused: Signals.Signal<boolean>;
		stretch: Signals.Signal<Clock.Duration>;
		text: {
			target: Signals.Signal<string | undefined>;
		};
		video: {
			backend: Signals.Signal<Video.Backend>;
			priority: Signals.Signal<number>;
			target: Signals.Signal<Video.Target | undefined>;
			visible: Signals.Signal<Video.Visible>;
		};
		viewer: {
			max: Signals.Signal<number | undefined>;
		};
	};
	get delay(): Delay;
	set delay(value: Delay);
	disconnectedCallback(): void;
	get echo(): string | undefined;
	set echo(value: string | undefined);
	readonly emitter: Audio.Emitter;
	get follow(): boolean;
	set follow(value: boolean);
	get lookahead(): Clock.Duration;
	set lookahead(value: Clock.Duration);
	get muted(): boolean;
	set muted(value: boolean);
	get name(): Net.Path.Valid;
	set name(value: string | Net.Path.Valid);
	static observedAttributes: readonly ["url", "versions", "name", "paused", "volume", "muted", "visible", "backend", "video-priority", "audio-priority", "follow", "announced", "buffer", "delay", "lookahead", "stretch", "catalog-format", "captions", "echo"];
	get paused(): boolean;
	set paused(value: boolean);
	readonly renderer: Video.Renderer;
	reset(): void;
	readonly signals: Signals.Effect;
	get stretch(): Clock.Duration;
	set stretch(value: Clock.Duration);
	readonly sync: Sync;
	readonly text: Text.Source;
	readonly textRenderer: Text.Renderer;
	get url(): URL | undefined;
	set url(value: string | URL | undefined);
	get versions(): readonly string[] | undefined;
	set versions(value: readonly string[] | undefined);
	readonly video: Video.Decoder;
	get videoPriority(): number;
	set videoPriority(value: number);
	get visible(): Video.Visible;
	set visible(value: Video.Visible);
	get volume(): number;
	set volume(value: number);
}
```
