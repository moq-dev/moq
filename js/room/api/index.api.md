# `@moq/room`

```ts
import { Audio } from "@moq/publish";
import { Bandwidth } from "@moq/net";
import { Connection } from "@moq/net";
import { Duration } from "@moq/clock";
import { Getter } from "@moq/signals";
import { GetterInit } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Origin } from "@moq/net";
import { Path } from "@moq/net";
import { Player } from "@moq/watch";
import { Readonlys } from "@moq/signals";
import { Root } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { Source } from "@moq/publish";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";
import { Video } from "@moq/publish";
import { Window } from "@moq/json";

export namespace Chat {
	export class Consumer {
		constructor(track: Track.Subscriber);
		close(): void;
		next(): Promise<Timed<Chat.Event> | undefined>;
		static subscribe(broadcast: import("@moq/net").Broadcast.Consumer): Chat.Consumer;
	}
	export type Event = Window.Event<string>;
	export const HISTORY: Duration;
	export const PRIORITY: 10;
	export class Producer {
		constructor(track: Track.Producer);
		close(): void;
		static create(broadcast: import("@moq/net").Broadcast.Producer): Chat.Producer;
		expire(): void;
		send(text: string): void;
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
		readonly capture: Video.Capture;
		readonly enabled: Signal<boolean>;
		readonly error?: Getter<Error | undefined>;
		retry?(): void;
		readonly source: Source.Camera;
	}
	export interface Microphone {
		readonly config: Signal<Audio.Config | undefined>;
		readonly enabled: Signal<boolean>;
		readonly root: Getter<AudioNode | undefined>;
		readonly source: Source.Microphone;
		readonly volume: Signal<number>;
	}
	export interface Screen {
		readonly audio: {
			readonly config: Signal<Audio.Config | undefined>;
			readonly root: Getter<AudioNode | undefined>;
		};
		readonly broadcast: import("@moq/publish").Broadcast;
		readonly capture: Video.Capture;
		readonly enabled: Signal<boolean>;
		readonly error?: Getter<Error | undefined>;
		retry?(): void;
		readonly source: Source.Screen;
	}
}

export class Local {
	constructor(props: LocalProps);
	readonly camera: Local.Camera;
	readonly chatting: Signal<boolean>;
	close(): void;
	readonly enabled: Signal<boolean>;
	readonly in: Readonlys<LocalInput>;
	readonly microphone: Local.Microphone;
	readonly out: Readonlys<LocalOutput>;
	readonly screen: Local.Screen;
	readonly typing: Signal<boolean>;
	readonly user: Metadata.UserFields;
}

export type LocalInput = {
	bandwidth: Getter<Bandwidth.Handle | undefined>;
	echoPath?: Getter<Path.Relative | undefined>;
	identity: Getter<Path.Valid>;
	origin: Getter<Origin.Table | undefined>;
	probe?: Getter<Connection.Probe | undefined>;
	sample?: Getter<Connection.Sample | undefined>;
	stats?: Getter<boolean>;
};

export type LocalOutput = {
	preview: Getter<Metadata.Preview>;
};

export type LocalProps = Inputs<LocalInput> & {
	camera?: {
		enabled?: Signal<boolean> | boolean;
	};
	enabled?: Signal<boolean> | boolean;
	identity: GetterInit<Path.Valid>;
	microphone?: {
		config?: Audio.Config | Signal<Audio.Config | undefined>;
		enabled?: Signal<boolean> | boolean;
	};
	screen?: {
		audio?: {
			config?: Audio.Config | Signal<Audio.Config | undefined>;
		};
		enabled?: Signal<boolean> | boolean;
	};
	user?: Metadata.UserProps;
};

export class Member {
	constructor(props: MemberProps);
	readonly canvas: Signal<HTMLCanvasElement | undefined>;
	close(): void;
	readonly in: Readonlys<MemberInput>;
	readonly kind: Paths.Kind;
	readonly muted: Signal<boolean>;
	readonly out: Readonlys<MemberOutput>;
	readonly path: Path.Valid;
	readonly player: Player;
	readonly user: Readonlys<Metadata.UserInput>;
	readonly volume: Signal<number>;
}

export type MemberInput = {
	origin: Getter<Origin.Reader | undefined>;
	viewers: Getter<Pick<Bandwidth.Viewers, "watch"> | undefined>;
};

export type MemberOutput = {
	preview: Getter<Metadata.Preview>;
};

export type MemberProps = Inputs<MemberInput> & {
	kind: Paths.Kind;
	path: Path.Valid;
};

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
		avatar?: Signal<string | undefined> | string;
		color?: Signal<string | undefined> | string;
		id?: Signal<string | undefined> | string;
		name?: Signal<string | undefined> | string;
	};
	export function consume(broadcast: import("@moq/watch").Broadcast): Metadata.Consumed;
	export function serve(broadcast: import("@moq/publish").Broadcast, { ... }: {
		preview: Getter<Metadata.Preview>;
		user: Metadata.UserInput;
	}): Metadata.Served;
	export function userFields(props?: Metadata.UserProps): Metadata.UserFields;
}

export type Participant = Readonlys<Pick<RemoteInput, Paths.Kind>>;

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
	close(): void;
	readonly identity: Path.Valid;
	readonly in: Readonlys<RemoteInput>;
	readonly out: Readonlys<RemoteOutput>;
	readonly user: Readonlys<Metadata.UserInput>;
}

export type RemoteInput = MemberInput & {
	camera: Getter<Path.Valid | undefined>;
	screen: Getter<Path.Valid | undefined>;
};

export type RemoteOutput = {
	camera: Getter<Member | undefined>;
	preview: Getter<Metadata.Preview>;
	screen: Getter<Member | undefined>;
};

export type RemoteProps = Inputs<RemoteInput> & {
	identity: Path.Valid;
};

export class Room {
	constructor(props?: RoomProps);
	close(): void;
	readonly in: Readonlys<RoomInput>;
	readonly out: Readonlys<RoomOutput>;
}

export type RoomInput = {
	enabled: Getter<boolean>;
	identity: Getter<Path.Valid | undefined>;
	origin: Getter<Origin.Reader | undefined>;
	prefix: Getter<Path.Valid | undefined>;
	viewers: Getter<Pick<Bandwidth.Viewers, "watch"> | undefined>;
};

export type RoomOutput = {
	remotes: Getter<ReadonlyMap<Path.Valid, Remote>>;
};

export type RoomProps = Inputs<RoomInput>;

export class Roster {
	constructor(props?: RosterProps);
	close(): void;
	readonly in: Readonlys<RosterInput>;
	readonly out: Readonlys<RosterOutput>;
}

export type RosterInput = Pick<RoomInput, "enabled" | "identity" | "origin" | "prefix">;

export type RosterOutput = {
	participants: Getter<ReadonlyMap<Path.Valid, Participant>>;
};

export type RosterProps = Inputs<RosterInput>;

export function claims(room: string, identity: string): Claims;
```
