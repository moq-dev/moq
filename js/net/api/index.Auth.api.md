# `@moq/net` `Auth`

```ts
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Prefixes } from "@moq/net/prefix";
import { Wall } from "@moq/clock";

export namespace Auth {
	export interface Credential {
		readonly answered: PromiseLike<void>;
		close(): void;
		readonly closed: GetPromise<Error | null>;
		readonly grant: Getter<Auth.Grant | undefined>;
	}
	export class Duplicate extends Error {
		constructor(message?: string);
	}
	export interface Grant {
		expires?: Wall;
		publish: Prefixes;
		subscribe: Prefixes;
	}
	export class Handle {
		constructor();
		abort(err?: Error): void;
		add(token: Uint8Array | string): Auth.Credential;
		get grant(): Getter<Auth.Grant | undefined>;
	}
	export class Unsupported extends Error {
		constructor(message?: string);
		readonly code: SessionCode;
	}
}
```
