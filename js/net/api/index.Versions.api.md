# `@moq/net` `Versions`

```ts
export namespace Versions {
	export interface Requirements {
		auth?: true;
		hidden?: true;
		identity?: true;
		requestPath?: true;
		setupToken?: true;
	}
	export function supporting(required: Versions.Requirements, versions?: readonly string[]): string[];
}
```
