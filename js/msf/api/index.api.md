# `@moq/msf`

```ts
import { ZodMiniType } from "zod/mini";

export type Catalog = {
	ext?: Record<string, unknown> | undefined;
	generatedAt?: number | undefined;
	isComplete?: boolean | undefined;
	tracks: Track[];
};

export const CatalogSchema: ZodMiniType<Catalog, Catalog>;

export const DEFAULT_NAME: "catalog";

export type Packaging = string;

export const PackagingSchema: ZodMiniType<Packaging, Packaging>;

export type Role = string;

export const RoleSchema: ZodMiniType<Role, Role>;

export type Track = {
	altGroup?: number | undefined;
	bitrate?: number | undefined;
	channelConfig?: string | undefined;
	codec?: string | undefined;
	delay?: number | undefined;
	framerate?: number | undefined;
	height?: number | undefined;
	initData?: string | undefined;
	isLive?: boolean | undefined;
	jitter?: number | undefined;
	label?: string | undefined;
	lang?: string | undefined;
	maxGroupDuration?: number | undefined;
	maxGrpSapStartingType?: number | undefined;
	maxObjSapStartingType?: number | undefined;
	mpeg2tsMode?: string | undefined;
	mpeg2tsMuxRate?: number | undefined;
	mpeg2tsPacketSize?: number | undefined;
	mpeg2tsPcrPid?: number | undefined;
	mpeg2tsProgramNumber?: number | undefined;
	mpeg2tsRandomAccess?: boolean | undefined;
	name: string;
	namespace?: string | undefined;
	packaging: Packaging;
	renderGroup?: number | undefined;
	role?: Role | undefined;
	samplerate?: number | undefined;
	width?: number | undefined;
};

export const TrackSchema: ZodMiniType<Track, Track>;

export const VERSION: "draft-01";

export function decode(raw: Uint8Array): Catalog;

export function encode(catalog: Catalog): Uint8Array;

export function fetch(track: import("@moq/net").Track.Ordered): Promise<Catalog | undefined>;
```
