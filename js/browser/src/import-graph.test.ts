import { expect, test } from "bun:test";

test.each(["ui", "ui/dom", "video", "video/webgpu"])("%s stays independent of libav and hang", async (subpath) => {
	const entry = Bun.resolveSync(`@moq/browser/${subpath}`, import.meta.dir);
	const { metafile } = await Bun.build({
		entrypoints: [entry],
		target: "browser",
		metafile: true,
		external: ["*.svg?raw"], // Vite inlines the UI icons as strings.
	});
	if (!metafile) throw new Error(`Missing import graph for ${entry}`);

	// Check all inputs, including dynamic imports and modules removed by tree shaking.
	const inputs = Object.keys(metafile.inputs).map((path) => path.replaceAll("\\", "/"));
	expect(inputs.filter((path) => /(^|\/)(libav\.ts$|(?:libav|hang)\/)/.test(path))).toEqual([]);
});
