# `@moq/room`

```ts
import { Audio } from "@moq/watch";
import { Connection } from "@moq/net";
import { Getter } from "@moq/signals";
import { GetterInit } from "@moq/signals";
import { Path } from "@moq/net";
import { Readonlys } from "@moq/signals";
import { Root } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { Source } from "@moq/publish";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";
import { Window } from "@moq/json";

export namespace Chat {
	export type Event = Window.Event<string>;
	export const HISTORY: Clock.Duration;
	export const PRIORITY: 10;
	export class Publisher {
		constructor(track: Track.Producer);
		close(): void;
		static create(broadcast: import("@moq/net").Broadcast.Producer): Chat.Publisher;
		expire(): void;
		send(text: string): void;
	}
	export class Subscriber {
		constructor(track: Track.Subscriber);
		close(): void;
		next(): Promise<Timed<Chat.Event> | undefined>;
		static subscribe(broadcast: import("@moq/net").Broadcast.Consumer): Chat.Subscriber;
	}
	export const TRACK: "chat";
	export function info(): Pick<Track.Info, "priority" | "timescale">;
}

export type Claims = {
	publish: string[];
	root: string;
	subscribe: string[];
};

export * as Clock from "@moq/clock";

export namespace Local {
	export interface Camera {
		readonly broadcast: import("@moq/publish").Broadcast;
		readonly capture: import("@moq/publish").Video.Capture;
		readonly enabled: Signal<boolean>;
		readonly source: Source.Camera;
	}
	export interface Microphone {
		readonly enabled: Signal<boolean>;
		readonly join: Signal<Clock.Duration>;
		readonly root: Getter<AudioNode | undefined>;
		readonly source: Source.Microphone;
		readonly volume: Signal<number>;
	}
	export interface Screen {
		readonly audio: {
			readonly join: Signal<Clock.Duration>;
			readonly root: Getter<AudioNode | undefined>;
		};
		readonly broadcast: import("@moq/publish").Broadcast;
		readonly capture: import("@moq/publish").Video.Capture;
		readonly enabled: Signal<boolean>;
		readonly source: Source.Screen;
	}
}

export class Local {
	constructor(props: LocalProps);
	readonly camera: Local.Camera;
	readonly chatting: Signal<boolean>;
	close(): void;
	readonly enabled: Signal<boolean>;
	readonly identity: Getter<Path.Valid>;
	readonly microphone: Local.Microphone;
	get preview(): Getter<Metadata.Preview>;
	readonly screen: Local.Screen;
	readonly typing: Signal<boolean>;
	readonly user: Metadata.UserFields;
}

export interface LocalProps {
	camera?: {
		enabled?: boolean | Signal<boolean>;
	};
	connection: Connection;
	enabled?: boolean | Signal<boolean>;
	identity: GetterInit<Path.Valid>;
	microphone?: {
		enabled?: boolean | Signal<boolean>;
		join?: Clock.Duration | Signal<Clock.Duration>;
	};
	screen?: {
		audio?: {
			join?: Clock.Duration | Signal<Clock.Duration>;
		};
		enabled?: boolean | Signal<boolean>;
	};
	user?: Metadata.UserProps;
}

export class Member {
	constructor(props: MemberProps);
	readonly audio: Readonlys<{
		stats: Getter<Audio.Stats | undefined>;
		timestamp: Getter<Clock.Duration | undefined>;
	}>;
	readonly canvas: Signal<HTMLCanvasElement | undefined>;
	close(): void;
	readonly kind: Paths.Kind;
	readonly muted: Signal<boolean>;
	readonly path: Path.Valid;
	readonly preview: Getter<Metadata.Preview>;
	readonly user: Readonlys<Metadata.UserInput>;
	readonly video: Readonlys<{
		stats: Getter<import("@moq/watch").Video.Stats | undefined>;
		timestamp: Getter<Clock.Duration | undefined>;
	}>;
	readonly volume: Signal<number>;
}

export interface MemberProps {
	connection: Connection;
	kind: Paths.Kind;
	path: Path.Valid;
}

export namespace Metadata {
	export type Consumed = {
		close: () => void;
		preview: Getter<Metadata.Preview>;
		user: Readonlys<Metadata.UserInput>;
	};
	export type ExtendedCatalog = Root & {
		hang?: Metadata.HangCatalog;
	};
	export type HangCatalog = {
		preview?: Metadata.TrackRef;
		user?: Metadata.TrackRef;
	};
	export const PRIORITY: 90;
	export type Preview = {
		audio?: boolean;
		avatar?: string;
		chat?: boolean;
		name?: string;
		screen?: boolean;
		typing?: boolean;
		video?: boolean;
	};
	export type Served = {
		close: () => void;
	};
	export const TRACK: {
		readonly preview: "hang/preview.json";
		readonly user: "hang/user.json";
	};
	export type TrackRef = {
		track: string;
	};
	export type User = {
		avatar?: string;
		color?: string;
		id?: string;
		name?: string;
	};
	export type UserFields = {
		avatar: Signal<string | undefined>;
		color: Signal<string | undefined>;
		id: Signal<string | undefined>;
		name: Signal<string | undefined>;
	};
	export type UserInput = {
		avatar: Getter<string | undefined>;
		color: Getter<string | undefined>;
		id: Getter<string | undefined>;
		name: Getter<string | undefined>;
	};
	export type UserProps = {
		avatar?: string | Signal<string | undefined>;
		color?: string | Signal<string | undefined>;
		id?: string | Signal<string | undefined>;
		name?: string | Signal<string | undefined>;
	};
	export function consume(broadcast: import("@moq/watch").Broadcast): Metadata.Consumed;
	export function serve(broadcast: import("@moq/publish").Broadcast, { ... }: {
		preview: Getter<Metadata.Preview>;
		user: Metadata.UserInput;
	}): Metadata.Served;
	export function userFields(props?: Metadata.UserProps): Metadata.UserFields;
}

export namespace Paths {
	export const KIND: {
		readonly camera: "camera";
		readonly screen: "screen";
	};
	export type Kind = typeof Paths.KIND[keyof typeof Paths.KIND];
	export type Parsed = {
		identity: Path.Valid;
		kind: Paths.Kind;
	};
	export function broadcastPath(identity: Path.Valid, kind: Paths.Kind): Path.Valid;
	export function isKind(value: string): value is Paths.Kind;
	export function kindFromSegment(segment: string): Paths.Kind | undefined;
	export function parse(path: Path.Valid): Paths.Parsed | undefined;
}

export class Remote {
	constructor(props: RemoteProps);
	readonly camera: Getter<Member | undefined>;
	close(): void;
	readonly identity: Path.Valid;
	readonly preview: Getter<Metadata.Preview>;
	readonly screen: Getter<Member | undefined>;
	readonly user: Readonlys<Metadata.UserInput>;
}

export interface RemoteProps {
	camera?: GetterInit<Path.Valid | undefined>;
	connection: Connection;
	identity: Path.Valid;
	screen?: GetterInit<Path.Valid | undefined>;
}

export class Room {
	constructor(props: RoomProps);
	close(): void;
	readonly connection: Connection;
	readonly enabled: Getter<boolean>;
	readonly identity: Getter<Path.Valid | undefined>;
	readonly prefix: Getter<Path.Valid | undefined>;
	get remotes(): Getter<ReadonlyMap<Path.Valid, Remote>>;
}

export interface RoomProps {
	connection: Connection;
	enabled?: GetterInit<boolean>;
	identity?: GetterInit<Path.Valid | undefined>;
	prefix?: GetterInit<Path.Valid | undefined>;
}

export function claims(room: string, identity: string): Claims;
```
