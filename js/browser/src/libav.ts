import * as Catalog from "@moq/hang/catalog";

interface State {
	loading?: Promise<boolean>;
	// The browser's own AudioDecoder, read when the first load starts: a load that fails partway can
	// leave the polyfill's globals installed, which a retry must not mistake for native support.
	attempted?: { decoder?: typeof AudioDecoder };
}

// @moq/watch and @moq/publish each bundle their own copy of this module, while the page has one
// set of WebCodecs globals, so the load state is kept on the global object for every copy to share.
const STATE = Symbol.for("@moq/browser/libav");
const shared = globalThis as { [STATE]?: State };
shared[STATE] ??= {};
const state: State = shared[STATE];

/**
 * Load the libav WebCodecs polyfill (Opus, plus AAC decoding) if AudioEncoder/AudioDecoder are missing. Resolves true once available.
 *
 * Its worker and wasm load from `base`, the calling package's hosted directory, or from beside libav's own module when undefined.
 * The first successful load's `base` wins, since the page shares one polyfill.
 */
export async function polyfill(base?: URL): Promise<boolean> {
	// The library installs its own globals before its load resolves, so once loading, every caller
	// waits for it rather than seeing those globals and using an AudioDecoder that refuses AAC.
	if (state.loading !== undefined) return await state.loading;
	if (!state.attempted && globalThis.AudioEncoder && globalThis.AudioDecoder) {
		return true;
	}

	// A failed load (say, a dropped network fetch) leaves the next call free to try again.
	state.attempted ??= { decoder: globalThis.AudioDecoder };
	const attempt = load(base, state.attempted.decoder).catch((err: unknown) => {
		if (state.loading === attempt) state.loading = undefined;
		throw err;
	});
	state.loading = attempt;
	return await attempt;
}

// What to do when libav's worker or wasm didn't load, which its own error doesn't say.
function unhosted(base: URL | undefined): string {
	const files = "node_modules/@moq/{watch,publish}/assets/*";
	return base
		? `failed to load the libav audio fallback from ${base.href}: host ${files} there, copied again on every upgrade`
		: `failed to load the libav audio fallback, whose worker and wasm files bundlers leave behind: host ${files} and pass their URL to Watch.assets(...) or Publish.assets(...) before starting media, or for Vite's dev server add "@moq/libav" to optimizeDeps.exclude`;
}

async function load(base: URL | undefined, native: typeof AudioDecoder | undefined): Promise<boolean> {
	console.warn("using libav WebCodecs polyfill; performance may be degraded");

	// @moq/libav is libav.js's opus-af variant plus the AAC decoder, which no published variant has.
	// I forked libavjs-webcodecs-polyfill to fix its TypeScript packaging and planar audio.
	const [{ default: LibAV }, libav] = await Promise.all([
		import("@moq/libav"),
		import("@kixelated/libavjs-webcodecs-polyfill"),
	]);
	// libav.js otherwise loads its worker and wasm beside its own module, a path consumer bundlers move.
	// It joins `base` and the file name with "/", so drop any trailing one.
	const libavOptions = base ? { base: base.href.replace(/\/+$/, "") } : {};
	try {
		await libav.load({ LibAV, polyfill: true, libavOptions });
	} catch (cause) {
		throw new Error(unhosted(base), { cause });
	}
	if (native) return true;

	type Config = Parameters<InstanceType<typeof libav.AudioDecoder>["configure"]>[0];
	// The polyfill refuses every "mp4a" string, and "opus" with any description, which it takes for an
	// Ogg stream. So the WebCodecs registry's AAC strings, and Opus with its OpusHead, reach libav's
	// own decoders through the polyfill's libav.js codec escape hatch instead, which hands the
	// description to libav as extradata.
	const aac = (config: Config) =>
		typeof config.codec === "string" && Catalog.Aac.objectType(config.codec) !== undefined;
	const opusHead = (config: Config) => config.codec === "opus" && config.description !== undefined;
	const route = (config: Config): Config =>
		aac(config)
			? { ...config, codec: { libavjs: { codec: "aac" } } }
			: opusHead(config)
				? { ...config, codec: { libavjs: { codec: "libopus" } } }
				: config;

	class AudioDecoder extends libav.AudioDecoder {
		override configure(config: Config): void {
			super.configure(route(config));
		}

		static override async isConfigSupported(config: Config) {
			const { supported } = await libav.AudioDecoder.isConfigSupported(route(config));
			return { supported, config };
		}
	}
	const codecs: { AudioDecoder: typeof globalThis.AudioDecoder | typeof libav.AudioDecoder } = globalThis;
	codecs.AudioDecoder = AudioDecoder;
	return true;
}
