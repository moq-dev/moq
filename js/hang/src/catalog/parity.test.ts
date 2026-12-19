import { expect, test } from "bun:test";
import { checkRenditions, RootSchema, skipped } from "./root.ts";

interface Case {
	name: string;
	catalog: unknown;
	refused?: boolean;
	video?: string[];
	audio?: string[];
	text?: string[];
	thumbnail?: string[];
	json?: string[];
	binary?: string[];
	include?: string[];
	skipped?: Record<string, Record<string, number>>;
}

// The corpus rs/hang also loads: both languages accept the same catalogs and keep the same
// rendition, data track, and include IDs, and skip the same newer entries, so a divergence fails CI
// on whichever side drifts.
const cases = (await Bun.file(
	new URL("../../../../rs/hang/fixtures/catalog-parity.json", import.meta.url),
).json()) as Case[];

// Rust's BTreeMap order, so the lists compare as recorded.
const ids = (renditions: Record<string, unknown> | undefined) => Object.keys(renditions ?? {}).sort();

for (const c of cases) {
	test(`shared parity fixture: ${c.name}`, () => {
		const parse = () => checkRenditions(RootSchema.parse(c.catalog));
		if (c.refused) {
			expect(parse).toThrow();
			return;
		}
		const root = parse();
		expect(ids(root.video?.renditions)).toEqual(c.video ?? []);
		expect(ids(root.audio?.renditions)).toEqual(c.audio ?? []);
		expect(ids(root.text?.renditions)).toEqual(c.text ?? []);
		expect(ids(root.thumbnail?.renditions)).toEqual(c.thumbnail ?? []);
		expect(ids(root.json?.tracks)).toEqual(c.json ?? []);
		expect(ids(root.binary?.tracks)).toEqual(c.binary ?? []);
		expect(ids(root.include)).toEqual(c.include ?? []);
		const { version: _, ...sections } = skipped(root) ?? { version: 0 };
		const nonempty = Object.entries(sections).filter(([, entries]) => Object.keys(entries).length > 0);
		expect(Object.fromEntries(nonempty)).toEqual(c.skipped ?? {});
	});
}
