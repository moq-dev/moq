# `@moq/net` `Identity`

```ts
export namespace Identity {
	export interface Minted {
		get text(): string;
		toString(): string;
	}
	export type Named = string & {
		readonly _brand: "identity";
	};
	export type Valid = Identity.Minted | Identity.Named;
	export function isMinted(identity: Identity.Valid): identity is Identity.Minted;
	export function parse(text: string): Identity.Named;
	export function random(): Identity.Named;
	export function text(identity: Identity.Valid): string;
}
```
