# `@moq/room`

```ts
import { Audio } from "@moq/publish";
import { Bandwidth } from "@moq/net";
import { Connection } from "@moq/net";
import { Getter } from "@moq/signals";
import { GetterInit } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { OnDemand } from "@moq/publish";
import { Origin } from "@moq/net";
import { Path } from "@moq/net";
import { Player } from "@moq/watch";
import { Readonlys } from "@moq/signals";
import { Signal } from "@moq/signals";

export type Claims = {
	publish: string[];
	root: string;
	subscribe: string[];
};

export * as Clock from "@moq/clock";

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
	onDemand?: Getter<OnDemand>;
	origin: Getter<Origin.Table | undefined>;
	probe?: Getter<Connection.Probe | undefined>;
	sample?: Getter<Connection.Sample | undefined>;
	stats?: Getter<boolean>;
	transport?: Getter<Connection.Transport | undefined>;
};

export type LocalOutput = {
	preview: Getter<Metadata.Preview>;
};

export type LocalProps = Inputs<LocalInput> & {
	camera?: {
		enabled?: Signal<boolean> | boolean;
		onDemand?: GetterInit<OnDemand>;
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
		onDemand?: GetterInit<OnDemand>;
		video?: {
			constraints?: import("@moq/publish").Video.Constraints | Signal<import("@moq/publish").Video.Constraints | boolean | undefined>;
			renditions?: Readonly<Record<string, import("@moq/publish").Video.Config | Signal<import("@moq/publish").Video.Config | undefined>>>;
		};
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
	readonly pan: Signal<number | undefined>;
	readonly path: Path.Valid;
	readonly player: Player;
	readonly target: Signal<import("@moq/watch").Video.Target | undefined>;
	readonly user: Readonlys<Metadata.UserInput>;
	readonly visible: Signal<import("@moq/watch").Video.Visible>;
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

export type Participant = Readonlys<Pick<RemoteInput, Paths.Kind>>;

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
