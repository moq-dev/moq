# `@moq/watch` `Text`

```ts
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";
import { TextConfig } from "@moq/hang/catalog";

export namespace Text {
	export class Renderer {
		constructor(props: Text.RendererProps);
		close(): void;
		readonly in: Readonlys<Text.RendererInput>;
		readonly source: Text.Source;
		readonly sync: Sync;
	}
	export type RendererInput = {
		container: Getter<HTMLElement | undefined>;
		enabled: Getter<boolean>;
	};
	export type RendererProps = Inputs<Text.RendererInput> & {
		source: Text.Source;
		sync: Sync;
	};
	export class Source {
		constructor(props?: Text.SourceProps);
		close(): void;
		readonly in: Readonlys<Text.SourceInput>;
		readonly out: Readonlys<Text.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Getter<BroadcastReader | undefined>;
		target: Getter<string | undefined>;
	};
	export type SourceOutput = {
		available: Getter<Record<string, TextConfig>>;
		catalog: Getter<import("@moq/hang/catalog").Text | undefined>;
		config: Getter<TextConfig | undefined>;
		track: Getter<string | undefined>;
	};
	export type SourceProps = Inputs<Text.SourceInput>;
	export function renderable(config: TextConfig): boolean;
}
```
