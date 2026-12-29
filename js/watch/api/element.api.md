# `@moq/watch/element`

```ts
import { Audio } from "@moq/watch";
import { Broadcast } from "@moq/watch";
import { BroadcastReader } from "@moq/watch";
import { CatalogFormat } from "@moq/watch";
import { Connection } from "@moq/net";
import { Delay } from "@moq/watch";
import { Duration } from "@moq/clock";
import { Effect } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Mode } from "@moq/watch";
import { Path } from "@moq/net";
import { PlayerQuality } from "@moq/watch";
import { Root } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { Sync } from "@moq/watch";
import { Text } from "@moq/watch";
import { Timeline } from "@moq/watch";
import { TimelineDelay } from "@moq/watch";
import { Video } from "@moq/watch";
import { Wall } from "@moq/clock";

export class MoqSync extends HTMLElement {
	constructor();
	attributeChangedCallback(name: "cap" | "delay", oldValue: null | string, newValue: null | string): void;
	get cap(): Duration;
	set cap(value: Duration);
	close(): void;
	connectedCallback(): void;
	readonly controls: {
		cap: Signal<Duration>;
		delay: Signal<TimelineDelay>;
	};
	get delay(): TimelineDelay;
	set delay(value: TimelineDelay);
	disconnectedCallback(): void;
	static observedAttributes: readonly ["delay", "cap"];
	get timeline(): Timeline;
}

export { PlayerSecondaryError } from "@moq/watch";

export { PlayerState } from "@moq/watch";

export default class extends HTMLElement {
	constructor();
	get archive(): Path.Valid | undefined;
	set archive(value: Path.Valid | string | undefined);
	attributeChangedCallback(name: "archive" | "audio-priority" | "backend" | "captions" | "catalog-format" | "delay" | "delay-max" | "delay-min" | "echo" | "follow" | "lookahead" | "mode" | "muted" | "name" | "paused" | "speed" | "stretch" | "url" | "versions" | "video-priority" | "visible" | "volume", oldValue: null | string, newValue: null | string): void;
	readonly audio: Audio.Decoder;
	get audioPriority(): number;
	set audioPriority(value: number);
	get backend(): Video.Backend;
	set backend(value: Video.Backend);
	readonly broadcast: Broadcast;
	get captions(): string | undefined;
	set captions(value: string | undefined);
	get catalog(): Root | undefined;
	set catalog(value: Root | undefined);
	get catalogFormat(): CatalogFormat | undefined;
	set catalogFormat(value: CatalogFormat | undefined);
	close(): void;
	connectedCallback(): void;
	get connection(): Connection;
	set connection(value: Connection | undefined);
	readonly controls: {
		audio: {
			muted: Signal<boolean>;
			pan: Signal<number | undefined>;
			priority: Signal<number>;
			target: Signal<Audio.Target | undefined>;
			volume: Signal<number>;
		};
		delay: Signal<Delay>;
		lookahead: Signal<Duration>;
		mode: Signal<Mode>;
		paused: Signal<boolean>;
		speed: Signal<number>;
		stretch: Signal<Duration>;
		text: {
			target: Signal<string | undefined>;
		};
		video: {
			backend: Signal<Video.Backend>;
			priority: Signal<number>;
			target: Signal<Video.Target | undefined>;
			visible: Signal<Video.Visible>;
		};
		viewer: {
			max: Signal<number | undefined>;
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
	get lookahead(): Duration;
	set lookahead(value: Duration);
	get mode(): Mode;
	set mode(value: Mode);
	get muted(): boolean;
	set muted(value: boolean);
	get name(): Path.Valid;
	set name(value: Path.Valid | string);
	static observedAttributes: readonly ["url", "versions", "name", "archive", "mode", "speed", "paused", "volume", "muted", "visible", "backend", "video-priority", "audio-priority", "follow", "delay", "delay-min", "delay-max", "lookahead", "stretch", "catalog-format", "captions", "echo"];
	readonly out: {
		readonly broadcast: Getter<BroadcastReader>;
		readonly connection: Getter<Connection>;
		readonly quality: Getter<PlayerQuality>;
		readonly state: Getter<import("@moq/watch").PlayerState>;
	};
	get paused(): boolean;
	set paused(value: boolean);
	readonly renderer: Video.Renderer;
	reset(): void;
	seek(timestamp: Duration | Wall): void;
	readonly signals: Effect;
	get speed(): number;
	set speed(value: number);
	get stretch(): Duration;
	set stretch(value: Duration);
	readonly sync: Sync;
	readonly text: Text.Source;
	readonly textRenderer: Text.Renderer;
	get url(): URL | undefined;
	set url(value: URL | string | undefined);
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
