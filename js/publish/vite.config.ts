import { libav } from "@moq/common/vite-plugin-libav";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { resolve } from "path";
import { defineConfig } from "vite";
import { lazyMedia } from "./bundle.ts";

export default defineConfig({
	plugins: [worklet(), libav(), lazyMedia()],
	build: {
		lib: {
			entry: {
				index: resolve(import.meta.dirname, "src/index.ts"),
				element: resolve(import.meta.dirname, "src/element.ts"),
				"ui/element": resolve(import.meta.dirname, "src/ui/element.ts"),
				"support/index": resolve(import.meta.dirname, "src/support/index.ts"),
				"support/element": resolve(import.meta.dirname, "src/support/element.ts"),
			},
			formats: ["es"],
		},
		rollupOptions: {
			// Keep every published @moq dep (and its subpaths, e.g. @moq/signals/react) external
			// so consumers dedupe against their own copy instead of bundling ours. The private
			// @moq/ui and its subpaths are never published, so they are bundled.
			external: (id) => id.startsWith("@moq/") && id !== "@moq/ui" && !id.startsWith("@moq/ui/"),
		},
		sourcemap: true,
		target: "esnext",
	},
});
