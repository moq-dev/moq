// Checks each catalog wire object's field names against rs/hang/fixtures/catalog-fields.json, which
// rs/hang checks its serde structs against too, so a field added or renamed on one side fails both
// languages' tests until the other side and the list match.
import { expect, test } from "bun:test";
import * as z from "zod/mini";
import { AudioConfigSchema, AudioSchema } from "./audio.ts";
import { BinaryConfigSchema, BinarySchema } from "./binary.ts";
import { ClockSchema } from "./clock.ts";
import { EchoSchema } from "./echo.ts";
import { IncludeSchema } from "./include.ts";
import { JsonConfigSchema, JsonSchema } from "./json.ts";
import { RootSchema } from "./root.ts";
import { StatsSchema } from "./stats.ts";
import { TextConfigSchema, TextSchema } from "./text.ts";
import { ThumbnailConfigSchema, ThumbnailSchema } from "./thumbnail.ts";
import { TimelineSchema } from "./timeline.ts";
import {
	ChromaticitySchema,
	ColorSchema,
	ContentLightSchema,
	DisplaySchema,
	MasteringSchema,
	VideoConfigSchema,
	VideoSchema,
} from "./video.ts";

const fixture = (await Bun.file(
	new URL("../../../../rs/hang/fixtures/catalog-fields.json", import.meta.url),
).json()) as {
	fields: Record<string, string[]>;
};

// Application extensions this package types, which the specification does not reserve.
const EXTENSIONS = ["mpegts"];

// The public type hides the object, so read its keys from the schema behind it.
function fields(schema: z.ZodMiniType): string[] {
	if (!(schema instanceof z.ZodMiniObject)) throw new Error("not an object schema");
	return Object.keys(schema.shape).sort();
}

const schemas: Record<string, z.ZodMiniType> = {
	video: VideoSchema,
	videoConfig: VideoConfigSchema,
	display: DisplaySchema,
	color: ColorSchema,
	mastering: MasteringSchema,
	chromaticity: ChromaticitySchema,
	contentLight: ContentLightSchema,
	audio: AudioSchema,
	audioConfig: AudioConfigSchema,
	text: TextSchema,
	textConfig: TextConfigSchema,
	thumbnail: ThumbnailSchema,
	thumbnailConfig: ThumbnailConfigSchema,
	json: JsonSchema,
	jsonConfig: JsonConfigSchema,
	binary: BinarySchema,
	binaryConfig: BinaryConfigSchema,
	timeline: TimelineSchema,
	clock: ClockSchema,
	stats: StatsSchema,
	echo: EchoSchema,
	include: IncludeSchema,
};

test("root fields", () => {
	const root = fields(RootSchema).filter((key) => !EXTENSIONS.includes(key));
	expect(root).toEqual(fixture.fields.root);
});

test("every listed object is checked", () => {
	expect(Object.keys(schemas).concat("root").sort()).toEqual(Object.keys(fixture.fields).sort());
});

for (const [name, schema] of Object.entries(schemas)) {
	test(`${name} fields`, () => {
		expect(fields(schema)).toEqual(fixture.fields[name]);
	});
}
