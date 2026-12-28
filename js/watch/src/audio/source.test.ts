import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import type { Broadcast } from "../broadcast.ts";
import { waitFor } from "../wait-for.test-util.ts";
import { stubSupport } from "../webcodecs.test-util.ts";
import { Source, type Target } from "./source.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

// What the stubbed WebCodecs decoder says about each config the source probes: every rendition plays
// unless a test says otherwise.
let answer: (config: AudioDecoderConfig) => boolean | Promise<boolean>;
let decoder: Disposable;
let languages: string[];
let navigatorLanguages: PropertyDescriptor | undefined;
beforeEach(() => {
	answer = () => true;
	decoder = stubSupport({ audio: (config) => answer(config) });
	languages = [];
	navigatorLanguages = Object.getOwnPropertyDescriptor(navigator, "languages");
	Object.defineProperty(navigator, "languages", { configurable: true, get: () => languages });
});
afterEach(() => {
	decoder[Symbol.dispose]();
	if (navigatorLanguages) Object.defineProperty(navigator, "languages", navigatorLanguages);
	else Reflect.deleteProperty(navigator, "languages");
});

function config(codec: string, fields: Record<string, unknown> = {}): Catalog.AudioConfig {
	return Catalog.AudioConfigSchema.parse({
		codec,
		sampleRate: 48000,
		numberOfChannels: 2,
		container: { kind: "legacy" },
		...fields,
	});
}

function broadcast(renditions: Record<string, Catalog.AudioConfig>) {
	const catalog = new Signal<Catalog.Root>({ audio: { renditions } });
	return {
		catalog,
		broadcast: {
			out: { catalog },
			origin: new Signal(undefined),
			snapshot: new Signal(undefined),
		} as unknown as Broadcast,
	};
}

// Wait for the stubbed decoder to be asked. `pending` turns true before that: the probe first
// awaits the libav polyfill, which takes longer once an earlier test file has loaded it. A probe
// that settles without asking, such as one that rejects first, clears `pending` and fails the wait.
async function probed(source: Source, asked: () => boolean): Promise<void> {
	await waitFor(asked, Boolean);
	expect(source.pending.peek()).toBe(true);
}

test("a rejected rendition probe preserves its supported siblings", async () => {
	const state = broadcast({ bad: config(""), good: config("opus"), other: config("mp4a.40.2") });
	answer = (c) => {
		if (!c.codec) throw new TypeError("empty codec");
		return true;
	};
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.track, (value) => value === "good");
		expect(Object.keys(source.out.available.peek())).toEqual(["good", "other"]);
		expect(source.out.track.peek()).toBe("good");
	} finally {
		source.close();
	}
});

test("a rejected replacement catalog clears previously available audio", async () => {
	const state = broadcast({ old: config("opus") });
	answer = (c) => {
		if (!c.codec) throw new TypeError("empty codec");
		return true;
	};
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.track, (value) => value === "old");
		expect(source.out.track.peek()).toBe("old");
		state.catalog.set({ audio: { renditions: { bad: config("") } } });
		await waitFor(source.out.track, (value) => value === undefined);
		expect(source.out.available.peek()).toEqual({});
		expect(source.out.track.peek()).toBeUndefined();
		expect(source.out.config.peek()).toBeUndefined();
		state.catalog.set({ audio: { renditions: { recovered: config("opus") } } });
		await waitFor(source.out.track, (value) => value === "recovered");
		expect(source.out.track.peek()).toBe("recovered");
	} finally {
		source.close();
	}
});

test("prefers a timestamped container, falling back to raw and then cts", async () => {
	const container = (kind: string) => config("opus", { container: { kind } });
	const state = broadcast({ cts: container("cts"), raw: container("raw"), loc: container("loc") });
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.track, (value) => value === "loc");
		expect(source.out.track.peek()).toBe("loc");

		state.catalog.set({ audio: { renditions: { cts: container("cts"), raw: container("raw") } } });
		await waitFor(source.out.track, (value) => value === "raw");
		expect(source.out.track.peek()).toBe("raw");
	} finally {
		source.close();
	}
});

test("selects a browser language before applying container preference", async () => {
	languages = ["zh-Hant-TW", "en"];
	const state = broadcast({
		english: config("opus", { lang: "en", bitrate: 128_000 }),
		mandarin: config("opus", { lang: "zh" }),
		disabled: config("opus", { lang: "zh-Hant-TW", enabled: false }),
		unsupported: config("unsupported", { lang: "zh-Hant-TW" }),
		raw: config("opus", { lang: "zh-Hant", container: { kind: "raw" } }),
		loc: config("opus", { lang: "zh-hant", container: { kind: "loc" } }),
	});
	answer = (c) => c.codec !== "unsupported";
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.available, (value) => Object.hasOwn(value, "loc"));
		await waitFor(source.out.track, (value) => value !== undefined);
		expect(source.out.track.peek()).toBe("loc");
	} finally {
		source.close();
	}
});

test.each(["es", "es-MX"])("matches a regional rendition before the next browser language (%s)", async (language) => {
	languages = [language, "en"];
	const state = broadcast({ english: config("opus", { lang: "en" }), spanish: config("opus", { lang: "es-419" }) });
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.track, (value) => value !== undefined);
		expect(source.out.track.peek()).toBe("spanish");
	} finally {
		source.close();
	}
});

test("an available name overrides the language target, which overrides automatic selection", async () => {
	const state = broadcast({
		original: config("opus"),
		spanish: config("opus", { lang: "es-419" }),
		disabled: config("opus", { lang: "es-419", enabled: false }),
	});
	const target = new Signal<Target | undefined>({ lang: "ES-419" });
	const source = new Source({ broadcast: state.broadcast, target });
	try {
		await waitFor(source.out.track, (value) => value !== undefined);
		expect(source.out.track.peek()).toBe("spanish");

		for (const [preferred, selected] of [
			[{ name: "original", lang: "es-419" }, "original"],
			[{ name: "disabled", lang: "es-419" }, "spanish"],
			[{ lang: "fr" }, "original"],
		] as const) {
			target.set(preferred);
			await waitFor(source.out.track, (value) => value === selected);
		}
	} finally {
		source.close();
	}
});

test("opt-in audio stays available without winning automatic or same-language selection", async () => {
	languages = ["es"];
	const commentary = config("opus", { lang: "en", autoselect: false, preference: 10 });
	const dub = config("opus", { lang: "es", autoselect: false });
	const main = config("opus", { lang: "en", preference: 1, bitrate: 32_000 });
	const state = broadcast({ commentary, dub, main, louder: config("opus", { lang: "en", bitrate: 128_000 }) });
	const target = new Signal<Target | undefined>(undefined);
	const source = new Source({ broadcast: state.broadcast, target });
	try {
		await waitFor(source.out.available, (value) => Object.keys(value).length === 4);
		await waitFor(source.out.track, (value) => value !== undefined);
		expect(source.out.track.peek()).toBe("main");
		target.set({ name: "commentary", lang: "es" });
		await waitFor(source.out.track, (value) => value === "commentary");
		target.set({ lang: "en" });
		await waitFor(source.out.track, (value) => value === "main");
		target.set({ lang: "es" });
		await waitFor(source.out.track, (value) => value === "dub");
		state.catalog.set({ audio: { renditions: { commentary, dub } } });
		await waitFor(source.out.available, (value) => !value.main);
		target.set(undefined);
		await waitFor(source.out.track, (value) => value === undefined);
		expect(source.out.available.peek()).toEqual({ commentary, dub });
	} finally {
		source.close();
	}
});

test("skips a disabled rendition on the initial selection", async () => {
	const state = broadcast({ mic: config("opus", { enabled: false }) });
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.available, (value) => value.mic !== undefined);
		expect(source.out.track.peek()).toBeUndefined();

		state.catalog.set({ audio: { renditions: { mic: config("opus") } } });
		await waitFor(source.out.track, (value) => value === "mic");
		expect(source.out.track.peek()).toBe("mic");
	} finally {
		source.close();
	}
});

test("deselects a rendition once it is disabled, and selects it again once re-enabled", async () => {
	const state = broadcast({ mic: config("opus") });
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.track, (value) => value === "mic");
		expect(source.out.track.peek()).toBe("mic");

		state.catalog.set({ audio: { renditions: { mic: config("opus", { enabled: false }) } } });
		await waitFor(source.out.track, (value) => value === undefined);
		expect(source.out.track.peek()).toBeUndefined();
		expect(source.out.config.peek()).toBeUndefined();

		state.catalog.set({ audio: { renditions: { mic: config("opus") } } });
		await waitFor(source.out.track, (value) => value === "mic");
		expect(source.out.track.peek()).toBe("mic");
	} finally {
		source.close();
	}
});

test("an enabled alternative takes over from a disabled rendition", async () => {
	const state = broadcast({ mic: config("opus") });
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.track, (value) => value === "mic");
		expect(source.out.track.peek()).toBe("mic");

		state.catalog.set({
			audio: { renditions: { mic: config("opus", { enabled: false }), backup: config("opus") } },
		});
		await waitFor(source.out.track, (value) => value === "backup");
		expect(source.out.track.peek()).toBe("backup");
	} finally {
		source.close();
	}
});

async function quietly(fn: () => Promise<void>): Promise<void> {
	const warn = console.warn;
	console.warn = () => {};
	try {
		await fn();
	} finally {
		console.warn = warn;
	}
}

test("reports NotSupportedError when no rendition is supported", () => {
	return quietly(async () => {
		const state = broadcast({ mic: config("opus") });
		answer = () => false;
		const source = new Source({ broadcast: state.broadcast });
		try {
			await waitFor(source.out.error, (value) => value?.name === "NotSupportedError");
			expect(source.out.error.peek()?.name).toBe("NotSupportedError");
			expect(source.out.available.peek()).toEqual({});

			state.catalog.set({ audio: { renditions: {} } });
			await waitFor(source.out.error, (value) => value === undefined);
			expect(source.out.error.peek()).toBeUndefined();
		} finally {
			source.close();
		}
	});
});

test("a rejecting probe alone is unsupported", () => {
	return quietly(async () => {
		answer = () => {
			throw new TypeError("probe failed");
		};
		const source = new Source({ broadcast: broadcast({ mic: config("opus") }).broadcast });
		try {
			await waitFor(source.out.error, (value) => value?.name === "NotSupportedError");
			expect(source.out.error.peek()?.name).toBe("NotSupportedError");
			expect(source.out.track.peek()).toBeUndefined();
		} finally {
			source.close();
		}
	});
});

test("does not wedge the effect when a support probe never settles", async () => {
	let asked = false;
	answer = () => {
		asked = true;
		return new Promise(() => {});
	};
	const state = broadcast({ mic: config("opus") });
	const source = new Source({ broadcast: state.broadcast });
	try {
		await probed(source, () => asked);
		expect(source.out.available.peek()).toEqual({});
		expect(source.out.error.peek()).toBeUndefined();

		// A catalog update reruns the effect, which has to tear the parked probe down first.
		answer = () => true;
		state.catalog.set({ audio: { renditions: { mic: config("opus", { numberOfChannels: 1 }) } } });
		await waitFor(source.out.config, (value) => value?.numberOfChannels === 1);
		expect(source.out.track.peek()).toBe("mic");
	} finally {
		source.close();
	}
});

test("a catalog replaced while its probe is pending publishes only the replacement", async () => {
	const probes = new Map<string, (supported: boolean) => void>();
	const state = broadcast({ old: config("opus") });
	answer = (c) => new Promise((resolve) => probes.set(c.codec, resolve));
	const source = new Source({ broadcast: state.broadcast });
	try {
		await probed(source, () => probes.has("opus"));
		const old = probes.get("opus");

		state.catalog.set({ audio: { renditions: { next: config("mp4a.40.2") } } });
		await probed(source, () => probes.has("mp4a.40.2"));

		// The torn-down probe settles late; its result must not land.
		old?.(true);
		probes.get("mp4a.40.2")?.(true);
		await waitFor(source.out.track, (value) => value === "next");
		expect(Object.keys(source.out.available.peek())).toEqual(["next"]);
		expect(source.out.track.peek()).toBe("next");
	} finally {
		source.close();
	}
});

test("serves unchanged configs from the cache when the catalog changes", async () => {
	const state = broadcast({ mic: config("opus") });
	const probed: string[] = [];
	answer = (c) => {
		probed.push(c.codec);
		return true;
	};
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.track, (value) => value === "mic");
		expect(probed).toEqual(["opus"]);

		state.catalog.set({ audio: { renditions: { mic: config("opus"), backup: config("mp4a.40.2") } } });
		await waitFor(source.out.available, (value) => Object.keys(value).join(",") === "mic,backup");
		expect(probed).toEqual(["opus", "mp4a.40.2"]);
		expect(Object.keys(source.out.available.peek())).toEqual(["mic", "backup"]);
	} finally {
		source.close();
	}
});

test("a disable and re-enable reuse the decoder support verdict and publish the new metadata", async () => {
	const initial = config("opus");
	const state = broadcast({ mic: initial });
	let probes = 0;
	answer = () => {
		probes++;
		return true;
	};
	const source = new Source({ broadcast: state.broadcast });
	try {
		await waitFor(source.out.track, (value) => value === "mic");
		for (const enabled of [false, true, false, true]) {
			state.catalog.set({
				audio: { renditions: { mic: config("opus", { enabled, jitter: 20, bitrate: 96_000 }) } },
			});
			await waitFor(source.out.track, (value) => value === (enabled ? "mic" : undefined));
			expect(source.out.available.peek().mic.enabled).toBe(enabled);
			expect(source.out.track.peek()).toBe(enabled ? "mic" : undefined);
			expect(probes).toBe(1);
		}

		// A field the decoder depends on still invalidates the verdict.
		state.catalog.set({ audio: { renditions: { mic: config("opus", { numberOfChannels: 1 }) } } });
		await waitFor(source.out.config, (value) => value?.numberOfChannels === 1);
		expect(probes).toBe(2);
	} finally {
		source.close();
	}
});

test("probes the requested language first and starts audio without waiting for alternatives", async () => {
	const backup = Promise.withResolvers<boolean>();
	const probes: string[] = [];
	answer = ({ codec }) => {
		probes.push(codec);
		return codec === "opus" || backup.promise;
	};
	const state = broadcast({ english: config("mp4a.40.2", { lang: "en" }), spanish: config("opus", { lang: "es" }) });
	const source = new Source({ broadcast: state.broadcast, target: { lang: "es" } });
	try {
		await waitFor(source.out.track, (track) => track === "spanish");
		expect(source.pending.peek()).toBe(false);
		backup.resolve(true);
		await waitFor(source.out.available, (value) => Object.hasOwn(value, "english"));
		expect(probes).toEqual(["opus", "mp4a.40.2"]);
		expect(source.out.track.peek()).toBe("spanish");
	} finally {
		source.close();
	}
});

test("a channel change stays on the selected language even when its first choice is unsupported", async () => {
	answer = ({ codec }) => codec !== "unsupported";
	const other = config("mp4a.40.2", { lang: "en" });
	const preferred = config("unsupported", { lang: "es" });
	const state = broadcast({ preferred, other, main: config("opus", { lang: "es" }) });
	const source = new Source({ broadcast: state.broadcast, target: { lang: "es" } });
	const tracks: (string | undefined)[] = [];
	const unsubscribe = source.out.track.subscribe((track) => tracks.push(track));
	try {
		await waitFor(source.out.available, (available) => Object.keys(available).length === 2);
		await waitFor(source.out.track, (track) => track === "main");
		await clock.advance(Duration.millis(301));
		state.catalog.set({
			audio: { renditions: { preferred, other, main: config("opus", { lang: "es", numberOfChannels: 1 }) } },
		});
		await waitFor(source.out.config, (value) => value?.numberOfChannels === 1);
		expect(tracks).toEqual(["main"]);
	} finally {
		unsubscribe();
		source.close();
	}
});

test("an unsupported Spanish AAC track gives way directly to Spanish Opus", async () => {
	const opus = Promise.withResolvers<boolean>();
	const calls: string[] = [];
	answer = ({ codec }) => {
		calls.push(codec);
		if (codec === "opus") return opus.promise;
		return codec !== "mp4a.40.2";
	};
	const state = broadcast({
		english: config("flac", { lang: "en" }),
		"es-aac": config("mp4a.40.2", { lang: "es" }),
		"es-opus": config("opus", { lang: "es" }),
	});
	const source = new Source({ broadcast: state.broadcast, target: { lang: "es" } });
	const tracks: (string | undefined)[] = [];
	const unsubscribe = source.out.track.subscribe((track) => tracks.push(track));
	try {
		await waitFor(
			() => calls.length,
			(count) => count === 3,
		);
		await clock.advance(Duration.millis(100));
		expect(tracks).toEqual([]);
		expect(calls).toEqual(["mp4a.40.2", "opus", "flac"]);
		opus.resolve(true);
		await clock.advance(Duration.ZERO);
		expect(tracks).toEqual(["es-opus"]);
	} finally {
		unsubscribe();
		source.close();
	}
});
