# `@moq/net` `Errors`

```ts
import { Duration } from "@moq/clock";

export namespace Errors {
	export class ConnectTimeout extends Error {
		constructor(timeout: Duration);
		readonly timeout: Duration;
	}
	export class Dropped extends Error {
		constructor(message?: string);
	}
	export class FrameTooLarge extends Errors.Stream {
		constructor(options?: {
			cause?: unknown;
		});
	}
	export class GroupTooLarge extends Errors.Stream {
		constructor(options?: {
			cause?: unknown;
		});
	}
	export class NotFound extends Errors.Stream {
		constructor(what: string, options?: {
			cause?: unknown;
		});
	}
	export class ProtocolViolation extends Error {
		constructor(message: string, options?: {
			cause?: unknown;
			code?: SessionCode;
		});
		readonly code: SessionCode;
	}
	export class RefusedRedirect extends Error {
		constructor(reason: string);
	}
	export const Retry: Readonly<{
		readonly Never: "never";
		readonly Reroute: "reroute";
		readonly Same: "same";
	}>;
	export type Retry = typeof Errors.Retry[keyof typeof Errors.Retry];
	export class Session extends Error {
		constructor(code: SessionCode, options?: {
			cause?: unknown;
			reason?: string;
		});
		readonly code: SessionCode;
	}
	export class Skipped extends Error {
		constructor(start: bigint);
		readonly start: bigint;
	}
	export class Stream extends Error {
		constructor(code: StreamCode, options?: Errors.StreamOptions);
		readonly code: StreamCode;
	}
	export class StreamCredit extends Error {
		constructor();
	}
	export interface StreamOptions {
		cause?: unknown;
		message?: string;
		reason?: string;
	}
	export class TimestampMismatch extends Errors.Stream {
		constructor(options?: {
			cause?: unknown;
		});
	}
	export class TooFarBehind extends Errors.Stream {
		constructor(options?: {
			cause?: unknown;
		});
	}
	export function retry(err: unknown): Errors.Retry;
}
```
