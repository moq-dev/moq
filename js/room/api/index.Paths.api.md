# `@moq/room` `Paths`

```ts
import { Path } from "@moq/net";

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
```
