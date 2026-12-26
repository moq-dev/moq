# `@moq/net` `Path`

```ts
export namespace Path {
	export { InvalidPrefix } from "@moq/net/prefix";
	export { Prefix } from "@moq/net/prefix";
	export { Prefixes } from "@moq/net/prefix";
	export type Relative = string & {
		__brand: "Relative";
	};
	export type Valid = string & {
		__brand: "Name";
	};
	export function empty(): Path.Valid;
	export { escape } from "@moq/net/prefix";
	export function from(...paths: string[]): Path.Valid;
	export function hasPrefix(prefix: Path.Valid, path: Path.Valid): boolean;
	export function head(path: Path.Valid, n: number): Path.Valid | undefined;
	export function join(path: Path.Valid, other: Path.Valid): Path.Valid;
	export function normalizeRelative(rel: string): Path.Relative;
	export function parts(path: Path.Valid): string[];
	export function relative(target: Path.Valid, base: Path.Valid): Path.Relative | undefined;
	export function resolve(base: Path.Valid, rel: Path.Relative): Path.Valid;
	export function stripPrefix(prefix: Path.Valid, path: Path.Valid): Path.Valid | null;
	export function tryJoin(path: Path.Valid, other: Path.Valid): Path.Valid | undefined;
	export function tryResolve(base: Path.Valid, rel: Path.Relative): Path.Valid | undefined;
	export { unescape } from "@moq/net/prefix";
}
```
