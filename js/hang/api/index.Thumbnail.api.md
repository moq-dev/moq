# `@moq/hang` `Thumbnail`

```ts
import { Group } from "@moq/net";
import { Track } from "@moq/net";

export namespace Thumbnail {
	export class Consumer {
		constructor(track: Track.Consumer, range?: Track.Range);
		close(): void;
		next(): Promise<Group.Frame | undefined>;
	}
}
```
