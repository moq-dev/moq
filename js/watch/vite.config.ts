import { libav } from "@moq/common/vite-plugin-libav";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { resolve } from "path";
import { defineConfig } from "vite";
import { lazyMedia } from "./bundle.ts";

// The private workspace packages bundled into this one.
const BUNDLED = ["@moq/browser", "@moq/ui", "@moq/video"];
const bundled = (id: string) => BUNDLED.some((name) => id === name || id.startsWith(`${name}/`));

// Keep the original namespaces as the primary declarations for API reports. The subpaths
// re-export the same symbols through separate entry modules.
export default defineConfig({
	plugins: [worklet(), libav(), lazyMedia()],
	build: {
		lib: {
			entry: {
				index: resolve(import.meta.dirname, "src/index.ts"),
				"entry/audio": resolve(import.meta.dirname, "src/entry/audio.ts"),
				"entry/video": resolve(import.meta.dirname, "src/entry/video.ts"),
				"entry/text": resolve(import.meta.dirname, "src/entry/text.ts"),
				"entry/thumbnail": resolve(import.meta.dirname, "src/entry/thumbnail.ts"),
				"entry/player": resolve(import.meta.dirname, "src/entry/player.ts"),
				element: resolve(import.meta.dirname, "src/element.ts"),
				"ui/element": resolve(import.meta.dirname, "src/ui/element.ts"),
				"support/index": resolve(import.meta.dirname, "src/support/index.ts"),
				"support/element": resolve(import.meta.dirname, "src/support/element.ts"),
			},
			formats: ["es"],
		},
		rollupOptions: {
			// Keep every published @moq dep (and its subpaths) external
			// so consumers dedupe against their own copy instead of bundling ours. The private
			// workspace packages are never published, so they are bundled.
			// media-captions too: its browser build reads `window.VTTCue` on load, and only
			// an external import lets a server runtime pick its `node` export instead. Its
			// stylesheets stay bundled, since they are inlined as strings.
			// The libav polyfill stays external so a page running both @moq/watch and
			// @moq/publish loads one copy.
			external: (id) =>
				(id.startsWith("@moq/") && !bundled(id)) ||
				id === "media-captions" ||
				id === "@kixelated/libavjs-webcodecs-polyfill",
		},
		sourcemap: true,
		target: "esnext",
	},
});
