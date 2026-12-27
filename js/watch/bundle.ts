import assert from "node:assert/strict";
import type { Plugin } from "vite";

// Traverse the release chunks, including private workspace packages bundled into watch.
// Published dependencies stay external, so check their specifiers at the boundary.
export function lazyMedia(): Plugin {
	return {
		name: "lazy-media",
		generateBundle(_options, bundle) {
			function reached(name: string, dynamic: boolean) {
				const entry = Object.values(bundle).find(
					(output) => output.type === "chunk" && output.isEntry && output.name === name,
				);
				assert(entry, `Missing ${name} entrypoint`);
				const visited = new Set<string>();
				const modules = new Set<string>();
				function visit(file: string) {
					if (visited.has(file)) return;
					visited.add(file);
					const chunk = bundle[file];
					if (!chunk) {
						modules.add(file);
						return;
					}
					assert(chunk.type === "chunk");
					for (const id of chunk.moduleIds) modules.add(id);
					for (const imported of chunk.imports) visit(imported);
					if (dynamic) for (const imported of chunk.dynamicImports) visit(imported);
				}
				visit(entry.fileName);
				return [...modules].join("\n");
			}

			const audio = reached("entry/audio", true);
			assert.match(audio, /\/audio\/decoder\.ts/);
			assert.doesNotMatch(
				audio,
				/@moq\/browser\/video|@moq\/msf|media-captions|\/video\/|\/text\/|\/(archive|msf|thumbnail|player)\.ts/,
			);
			const optional = /webgpu\.ts|\/archive\.ts|@moq\/msf|\/msf\.ts|\/text\/captions\.ts/;
			for (const entry of ["entry/player", "element", "entry/video"])
				assert.doesNotMatch(reached(entry, false), optional);
			assert.match(reached("entry/video", true), /\/webgpu\.ts/);
			assert.match(reached("entry/player", true), /\/archive\.ts/);
		},
	};
}
