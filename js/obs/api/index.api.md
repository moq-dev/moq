# `@moq/obs`

```ts
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";

export interface Config {
	audio?: {
		bitrate?: number;
	};
	destination: Destination;
	profile?: string;
	video?: {
		bitrate?: number;
		fps?: number;
		size?: {
			height: number;
			width: number;
		};
	};
}

export interface Configured {
	encoder: string;
	ignored: Ignored[];
	profile: string;
}

export class ConnectError extends Error {
	constructor(reason: ConnectReason, message: string);
	readonly reason: ConnectReason;
}

export interface ConnectProps {
	password?: string;
	port?: number;
	signal?: AbortSignal;
}

export type ConnectReason = "blocked" | "denied" | "refused" | "unreachable" | "unsupported";

export type Destination = {
	broadcast: string;
	kind: "moq";
	renditions?: number;
	token?: string;
	url: URL | string;
} | {
	key: string;
	kind: "rtmp";
	server: URL | string;
};

export type Ignored = "bframes" | "keyint" | "lookahead";

export class Obs {
	addSource(source: Source): Promise<void>;
	close(): void;
	readonly closed: GetPromise<Error | null>;
	configure(config: Config): Promise<Configured>;
	readonly plugin: boolean;
	start(): Promise<void>;
	readonly stats: Getter<Stats | undefined>;
	stop(): Promise<void>;
	readonly stream: Getter<StreamState>;
	readonly version: Version;
}

export const PORT: 4455;

export class RequestError extends Error {
	constructor(request: string, code: number, comment: string | undefined);
	readonly code: number;
	readonly request: string;
}

export interface Source {
	broadcast: string;
	name?: string;
	scene?: string;
	token?: string;
	url: URL | string;
}

export interface Stats {
	bitrate?: number;
	bytes: number;
	congestion: number;
	frames: {
		dropped: number;
		skipped: number;
		total: number;
	};
}

export type StreamState = "live" | "reconnecting" | "starting" | "stopped" | "stopping";

export interface Version {
	obs: string;
	websocket: string;
}

export function connect(props?: ConnectProps): Promise<Obs>;
```
