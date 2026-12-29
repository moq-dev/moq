# `@moq/room` `Metadata`

```ts
import { Broadcast } from "@moq/publish";
import { BroadcastReader } from "@moq/watch";
import { Getter } from "@moq/signals";
import { Readonlys } from "@moq/signals";
import { Root } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";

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
	export function consume(broadcast: BroadcastReader): Metadata.Consumed;
	export function serve(broadcast: Broadcast, { ... }: {
		preview: Getter<Metadata.Preview>;
		user: Metadata.UserInput;
	}): Metadata.Served;
	export function userFields(props?: Metadata.UserProps): Metadata.UserFields;
}
```
