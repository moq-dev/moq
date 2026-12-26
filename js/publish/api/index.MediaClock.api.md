# `@moq/publish` `MediaClock`

```ts
import { Duration } from "@moq/clock";
import { Instant } from "@moq/clock";

export namespace MediaClock {
	export function capture(at: Instant): Duration;
	export function now(): Duration;
}
```
