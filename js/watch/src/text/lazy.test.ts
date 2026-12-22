import { expect, test } from "bun:test";
import { dirname, join, relative, sep } from "node:path";

// Captions are opt-in, so no format's decoder or renderer may reach a player's first load: the
// renderer imports each once a track selects it.
test("the caption renderer loads each format on demand", async () => {
	const transpiler = new Bun.Transpiler({ loader: "ts" });
	const reached = new Set<string>();
	const lazy = new Set<string>();
	const pending = [join(import.meta.dir, "renderer.ts")];
	for (let file = pending.pop(); file !== undefined; file = pending.pop()) {
		if (reached.has(file)) continue;
		reached.add(file);
		for (const { kind, path } of transpiler.scanImports(await Bun.file(file).text())) {
			if (!path.startsWith(".")) continue;
			const target = join(dirname(file), path);
			if (kind === "import-statement") pending.push(target);
			else lazy.add(target);
		}
	}

	const names = (files: Set<string>) =>
		[...files].map((file) => relative(import.meta.dir, file).replaceAll(sep, "/"));
	const formats = ["captions.ts", "cea608/index.ts", "transcript.ts", "ttml.ts"];
	expect(names(lazy)).toEqual(expect.arrayContaining(formats));
	for (const file of [...formats, "cea608/decoder.ts", "cea608/feed.ts", "grid.ts", "ttml/xml.ts"]) {
		expect(names(reached)).not.toContain(file);
	}
});
