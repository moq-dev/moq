// A bun test preload: every `?worklet` import resolves to a stand-in URL. A bundler plugin inlines the
// worklet, which Bun has no equivalent for, and a mock in a test file comes after its static imports.
import { plugin } from "bun";

plugin({
	name: "worklet",
	setup(build) {
		build.onLoad({ filter: /\?worklet$/ }, () => ({
			loader: "js",
			contents: 'export default async () => "blob:worklet";',
		}));
	},
});
