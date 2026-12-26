# `@moq/net` `Varint`

```ts
export namespace Varint {
	export function decode(buf: Uint8Array): [number, Uint8Array];
	export function decodeBigInt(buf: Uint8Array): [bigint, Uint8Array];
	export function encode(v: bigint | number): Uint8Array;
}
```
