# `@moq/room`

```ts
import { Destination } from "@moq/publish";
import { FromConnection } from "@moq/watch";
import { FromOrigin } from "@moq/watch";
import { Getter } from "@moq/signals";
import { GetterInit } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Path } from "@moq/net";
import { Player } from "@moq/watch";
import { PlayerAudio } from "@moq/watch";
import { PlayerVideo } from "@moq/watch";
import { Readonlys } from "@moq/signals";
import { Signal } from "@moq/signals";
import { SignalInit } from "@moq/signals";
import { SignalInputs } from "@moq/signals";
import { Viewers } from "@moq/watch";

export type Claims = {
	publish: string[];
	root: string;
	subscribe: string[];
};

export * as Clock from "@moq/clock";

export class Local implements Readonly<LocalControls> {
	constructor(props: LocalProps);
	readonly camera: Local.Camera;
	readonly chatting: Signal<boolean>;
	close(): void;
	readonly echoPath: Signal<Path.Relative | undefined>;
	readonly enabled: Signal<boolean>;
	readonly identity: Signal<Path.Valid>;
	readonly microphone: Local.Microphone;
	readonly out: Readonlys<LocalOutput>;
	readonly screen: Local.Screen;
	readonly stats: Signal<boolean>;
	readonly typing: Signal<boolean>;
	readonly user: Metadata.UserFields;
}

export type LocalControls = {
	echoPath: Signal<Path.Relative | undefined>;
	enabled: Signal<boolean>;
	identity: Signal<Path.Valid>;
	stats: Signal<boolean>;
};

export type LocalOutput = {
	preview: Getter<Metadata.Preview>;
};

export type LocalProps = Destination & SignalInputs<LocalControls> & {
	camera?: Local.CameraProps;
	identity: SignalInit<Path.Valid>;
	microphone?: Local.MicrophoneProps;
	screen?: Local.ScreenProps;
	user?: Metadata.UserProps;
};

export class Member {
	constructor(props: MemberProps);
	readonly audio: Readonly<PlayerAudio>;
	close(): void;
	readonly kind: Paths.Kind;
	readonly out: Readonlys<MemberOutput>;
	readonly path: Path.Valid;
	readonly player: Player;
	readonly user: Readonlys<Metadata.UserInput>;
	readonly video: Readonly<PlayerVideo>;
}

export type MemberOutput = {
	preview: Getter<Metadata.Preview>;
};

export type MemberProps = Source & {
	audio?: SignalInputs<PlayerAudio>;
	kind: Paths.Kind;
	path: Path.Valid;
	video?: SignalInputs<PlayerVideo>;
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

export type RemoteInput = {
	camera: Getter<Path.Valid | undefined>;
	screen: Getter<Path.Valid | undefined>;
};

export type RemoteOutput = {
	camera: Getter<Member | undefined>;
	preview: Getter<Metadata.Preview>;
	screen: Getter<Member | undefined>;
};

export type RemoteProps = Source & Inputs<RemoteInput> & {
	identity: Path.Valid;
};

export class Room implements Readonly<RosterControls> {
	constructor(props: RoomProps);
	close(): void;
	readonly enabled: Signal<boolean>;
	readonly in: Readonlys<RosterInput>;
	readonly out: Readonlys<RoomOutput>;
	readonly prefix: Signal<Path.Valid>;
}

export type RoomOutput = {
	remotes: Getter<ReadonlyMap<Path.Valid, Remote>>;
};

export type RoomProps = RosterProps;

export class Roster implements Readonly<RosterControls> {
	constructor(props: RosterProps);
	close(): void;
	readonly enabled: Signal<boolean>;
	readonly in: Readonlys<RosterInput>;
	readonly out: Readonlys<RosterOutput>;
	readonly prefix: Signal<Path.Valid>;
}

export type RosterControls = {
	enabled: Signal<boolean>;
	prefix: Signal<Path.Valid>;
};

export type RosterInput = {
	identity: Getter<Path.Valid | undefined>;
};

export type RosterOutput = {
	participants: Getter<ReadonlyMap<Path.Valid, Participant>>;
};

export type RosterProps = Source & Inputs<RosterInput> & SignalInputs<RosterControls>;

export type Source = FromConnection & {
	viewers?: never;
} | FromOrigin & {
	viewers?: GetterInit<Viewers | undefined>;
};

export function claims(room: string, identity: string): Claims;
```
