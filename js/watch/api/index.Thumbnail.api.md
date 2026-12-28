# `@moq/watch` `Thumbnail`

```ts
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";
import { ThumbnailBox } from "@moq/hang/catalog";
import { ThumbnailConfig } from "@moq/hang/catalog";

export namespace Thumbnail {
	export class Reader {
		constructor(props: Thumbnail.ReaderProps);
		close(): void;
		readonly in: Readonlys<Thumbnail.ReaderInput>;
		readonly out: Readonlys<Thumbnail.ReaderOutput>;
		readonly source: Thumbnail.Source;
	}
	export type ReaderInput = {
		enabled: Getter<boolean>;
	};
	export type ReaderOutput = {
		error: Getter<Error | undefined>;
		image: Getter<Blob | undefined>;
	};
	export type ReaderProps = Inputs<Thumbnail.ReaderInput> & {
		source: Thumbnail.Source;
	};
	export class Source {
		constructor(props?: Thumbnail.SourceProps);
		close(): void;
		readonly in: Readonlys<Thumbnail.SourceInput>;
		readonly out: Readonlys<Thumbnail.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Getter<BroadcastReader | undefined>;
		target: Getter<ThumbnailBox | undefined>;
	};
	export type SourceOutput = {
		available: Getter<Record<string, ThumbnailConfig>>;
		catalog: Getter<import("@moq/hang/catalog").Thumbnail | undefined>;
		config: Getter<ThumbnailConfig | undefined>;
		error: Getter<Error | undefined>;
		track: Getter<string | undefined>;
	};
	export type SourceProps = Inputs<Thumbnail.SourceInput>;
}
```
