# `@moq/json`

```ts
import { Time } from "@moq/net";
import { Track } from "@moq/net";

export class DuplicateKey extends Error {
	constructor();
}

export class MissingSnapshot extends Error {
	constructor();
}

export interface Schema<T> {
	parse(value: unknown): T;
}

export { Timed } from "@moq/net";

export function deepEqual(a: unknown, b: unknown): boolean;

export function next(track: Track.Producer, at: Time.Timestamp): Time.Timestamp;
```
