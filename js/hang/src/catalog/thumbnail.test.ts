import { expect, test } from "bun:test";
import { select, type Thumbnail, ThumbnailSchema } from "./thumbnail.ts";

interface Case {
	name: string;
	thumbnail: unknown;
	width?: number | null;
	height?: number | null;
	supported: string[];
	selected: string | null;
}

// The corpus rs/hang also loads, so both languages show the same still in the same box.
const cases = (await Bun.file(
	new URL("../../../../rs/hang/fixtures/thumbnail-select.json", import.meta.url),
).json()) as Case[];

test("the shared fixture has cases", () => {
	expect(cases.length).toBeGreaterThan(0);
});

for (const c of cases) {
	test(`shared select fixture: ${c.name}`, () => {
		const section: Thumbnail | undefined = c.thumbnail === null ? undefined : ThumbnailSchema.parse(c.thumbnail);
		const selected = select(
			section?.renditions,
			{ width: c.width ?? undefined, height: c.height ?? undefined },
			(mime) => c.supported.includes(mime),
		);
		expect(selected?.[0] ?? null).toBe(c.selected);
	});
}

test("an omitted box is an empty one", () => {
	const renditions = ThumbnailSchema.parse({
		renditions: {
			small: { mime: "image/jpeg", width: 160, height: 90 },
			large: { mime: "image/jpeg", width: 1280, height: 720 },
		},
	}).renditions;
	const jpeg = (mime: string) => mime === "image/jpeg";
	expect(select(renditions, undefined, jpeg)?.[0]).toBe("small");
	expect(select(renditions, {}, jpeg)?.[0]).toBe("small");
});
