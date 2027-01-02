import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { Duration, type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Bandwidth, Path } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { Broadcast } from "../broadcast.ts";
import { holdViewer } from "../viewer.ts";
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
let answer: (config: VideoDecoderConfig) => boolean | Promise<boolean>;
let decoder: Disposable;
beforeEach(() => {
	answer = () => true;
	decoder = stubSupport({ video: (config) => answer(config) });
});
afterEach(() => decoder[Symbol.dispose]());

function config(codec: string, fields: Record<string, unknown> = {}): Catalog.VideoConfig {
	return Catalog.VideoConfigSchema.parse({ codec, container: { kind: "legacy" }, ...fields });
}

function mockBroadcast(renditions: Record<string, Catalog.VideoConfig>): Broadcast {
	return {
		path: new Signal(Path.from("live")),
		out: {
			catalog: new Signal({ video: { renditions } }),
			active: new Signal<Moq.Broadcast.Consumer | undefined>(undefined),
		},
		origin: new Signal(undefined),
		snapshot: new Signal(undefined),
	} as unknown as Broadcast;
}

function mutableBroadcast(renditions: Record<string, Catalog.VideoConfig>): {
	broadcast: Broadcast;
	catalog: Signal<Catalog.Root>;
	active: Signal<Moq.Broadcast.Consumer | undefined>;
} {
	const catalog = new Signal<Catalog.Root>({ video: { renditions } });
	const active = new Signal<Moq.Broadcast.Consumer | undefined>(undefined);
	return {
		broadcast: {
			path: new Signal(Path.from("live")),
			out: { catalog, active },
			origin: new Signal(undefined),
			snapshot: new Signal(undefined),
		} as unknown as Broadcast,
		catalog,
		active,
	};
}

async function withoutWarnings(fn: () => Promise<void>): Promise<void> {
	const warn = console.warn;
	console.warn = () => {};
	try {
		await fn();
	} finally {
		console.warn = warn;
	}
}

describe("Source error signal", () => {
	it("is unsupported when the catalog has video renditions but none are supported", async () => {
		await withoutWarnings(async () => {
			answer = () => false;
			const source = new Source({
				broadcast: mockBroadcast({ hd: config("hev1.1.6.L120.90") }),
			});

			await waitFor(source.out.error, (value) => value?.name === "NotSupportedError");
			expect(source.out.error.peek()?.name).toBe("NotSupportedError");
			expect(source.out.available.peek()).toEqual({});

			source.close();
		});
	});

	it("treats a support probe throw as unsupported without aborting the remaining renditions", async () => {
		await withoutWarnings(async () => {
			answer = (probed) => {
				if (probed.codec === "not-a-codec") throw new Error("probe failed");
				return true;
			};
			const source = new Source({
				broadcast: mockBroadcast({
					bad: config("not-a-codec"),
					good: config("avc1.640028"),
				}),
			});

			await waitFor(source.out.track, (value) => value === "good");
			expect(source.out.error.peek()).toBeUndefined();
			expect(Object.keys(source.out.available.peek())).toEqual(["good"]);

			source.close();
		});
	});

	it("does not wedge the effect when a support probe never settles", async () => {
		// A rerun waits for the tasks it spawned, so a probe that never settles would hold the next
		// run shut for good unless it races the teardown.
		await withoutWarnings(async () => {
			answer = () => new Promise<boolean>(() => {}); // never settles
			const state = mutableBroadcast({ hd: config("avc1.640028") });
			const source = new Source({ broadcast: state.broadcast });

			await waitFor(source.pending, (value) => Boolean(value));
			expect(source.out.available.peek()).toEqual({});

			// A catalog update reruns the effect, which has to tear the parked probe down first.
			// If it cannot, this rerun never opens and the new probe never runs.
			answer = () => true;
			state.catalog.set({ video: { renditions: { hd: config("avc1.64001f") } } });
			await waitFor(source.out.track, (value) => value === "hd");

			expect(Object.keys(source.out.available.peek())).toEqual(["hd"]);

			source.close();
		});
	});

	it("is undefined when the catalog has no video renditions", async () => {
		answer = () => false;
		const source = new Source({
			broadcast: mockBroadcast({}),
		});

		// Let the empty catalog be considered before checking that it selects nothing.
		await yieldNow();
		expect(source.out.error.peek()).toBeUndefined();
		expect(source.out.available.peek()).toEqual({});

		source.close();
	});

	// The catalog goes as a whole rather than losing the one rendition, so a valid sibling
	// is no rescue: the reference names content outside the consumer's authorized subtree,
	// and selecting the fallback would leave a publisher bug to surface later as a track
	// that never fills.
	it("selects nothing when an escaping rendition rejects the catalog", async () => {
		const invalidVideo = { ...config("avc1.640028"), broadcast: Path.normalizeRelative("../../source") };
		const validVideo = { ...config("avc1.640028"), broadcast: Path.normalizeRelative("./source") };
		const audioConfig = Catalog.AudioConfigSchema.parse({
			codec: "opus",
			container: { kind: "legacy" },
			sampleRate: 48_000,
			numberOfChannels: 2,
		});
		const broadcast = new Broadcast({
			origin: undefined,
			enabled: true,
			name: Path.from("room/catalog.hang"),
			catalogFormat: "manual",
			catalog: {
				video: { renditions: { invalid: invalidVideo, fallback: validVideo } },
				audio: {
					renditions: {
						invalid: { ...audioConfig, broadcast: Path.normalizeRelative("../../source") },
						fallback: { ...audioConfig, broadcast: Path.normalizeRelative("./source") },
					},
				},
			},
		});
		const source = new Source({ broadcast });

		const error = console.error;
		console.error = () => {};
		try {
			await waitFor(broadcast.out.status, (value) => value === "error");
			expect(broadcast.out.catalog.peek()).toBeUndefined();
			expect(Object.keys(source.out.available.peek())).toEqual([]);
			expect(source.out.track.peek()).toBeUndefined();
		} finally {
			console.error = error;
		}

		source.close();
		broadcast.close();
	});
});

describe("Source disabled rendition selection", () => {
	it("moves to an enabled rendition when the selected one is disabled, and back", async () => {
		const state = mutableBroadcast({
			low: config("avc1.64001e", { bitrate: 1_000_000 }),
			high: config("avc1.640028", { bitrate: 2_000_000 }),
		});
		const source = new Source({
			broadcast: state.broadcast,
		});

		await waitFor(source.out.track, (value) => value === "high");
		expect(source.out.track.peek()).toBe("high");

		state.catalog.set({
			video: {
				renditions: {
					low: config("avc1.64001e", { bitrate: 1_000_000 }),
					high: config("avc1.640028", { bitrate: 2_000_000, enabled: false }),
				},
			},
		});
		await waitFor(source.out.track, (value) => value === "low");
		expect(source.out.track.peek()).toBe("low");

		state.catalog.set({
			video: {
				renditions: {
					low: config("avc1.64001e", { bitrate: 1_000_000 }),
					high: config("avc1.640028", { bitrate: 2_000_000 }),
				},
			},
		});
		await waitFor(source.out.track, (value) => value === "high");
		expect(source.out.track.peek()).toBe("high");
		source.close();
	});

	it("never selects a disabled manual target", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				low: config("avc1.64001e", { bitrate: 1_000_000 }),
				high: config("avc1.640028", { bitrate: 2_000_000, enabled: false }),
			}),
			target: { name: "high" },
		});

		await waitFor(source.out.track, (value) => value === "low");
		expect(source.out.track.peek()).toBe("low");
		source.close();
	});

	it("selects nothing when every rendition is disabled", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				high: config("avc1.640028", { bitrate: 2_000_000, enabled: false }),
				low: config("avc1.64001e", { bitrate: 1_000_000, enabled: false }),
			}),
		});

		await waitFor(source.out.available, (value) => Object.keys(value).length === 2);
		expect(source.out.track.peek()).toBeUndefined();
		expect(source.out.config.peek()).toBeUndefined();
		source.close();
	});

	it("deselects the selected rendition once every rendition is disabled", async () => {
		const state = mutableBroadcast({ high: config("avc1.640028", { bitrate: 2_000_000 }) });
		const source = new Source({ broadcast: state.broadcast });

		await waitFor(source.out.track, (value) => value === "high");
		expect(source.out.track.peek()).toBe("high");

		state.catalog.set({
			video: { renditions: { high: config("avc1.640028", { bitrate: 2_000_000, enabled: false }) } },
		});
		await waitFor(source.out.track, (value) => value === undefined);
		expect(source.out.track.peek()).toBeUndefined();
		expect(source.out.config.peek()).toBeUndefined();
		source.close();
	});

	it("ignores a legacy stalled flag", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				low: config("avc1.64001e", { bitrate: 1_000_000 }),
				high: config("avc1.640028", { bitrate: 2_000_000, stalled: true }),
			}),
		});

		await waitFor(source.out.track, (value) => value === "high");
		expect(source.out.track.peek()).toBe("high");
		source.close();
	});

	it("does not repeat support probes for metadata-only changes", async () => {
		const state = mutableBroadcast({ high: config("avc1.640028", { bitrate: 2_000_000 }) });
		let probes = 0;
		answer = () => {
			probes++;
			return true;
		};
		const source = new Source({
			broadcast: state.broadcast,
		});

		await waitFor(source.out.track, (value) => value === "high");
		expect(probes).toBe(1);

		state.catalog.set({
			video: {
				renditions: {
					high: config("avc1.640028", {
						bitrate: 1_500_000,
						label: "Main camera",
						codedWidth: 1280,
						codedHeight: 720,
					}),
				},
			},
		});
		await waitFor(source.out.config, (value) => Number(value?.bitrate) === 1_500_000);

		expect(probes).toBe(1);
		expect(Number(source.out.config.peek()?.bitrate)).toBe(1_500_000);
		expect(source.out.config.peek()?.label).toBe("Main camera");
		source.close();
	});

	it("repeats the support probe when a decoder field changes", async () => {
		return withoutWarnings(async () => {
			const state = mutableBroadcast({ high: config("avc1.640028") });
			let probes = 0;
			answer = (probed) => {
				probes++;
				return probed.codec.startsWith("avc1");
			};
			const source = new Source({ broadcast: state.broadcast });

			await waitFor(source.out.track, (value) => value === "high");
			expect(probes).toBe(1);
			expect(Object.keys(source.out.available.peek())).toEqual(["high"]);

			state.catalog.set({ video: { renditions: { high: config("hvc1.1.6.L93.B0") } } });
			await waitFor(source.out.track, (value) => value === undefined);

			expect(probes).toBe(2);
			expect(source.out.available.peek()).toEqual({});
			source.close();
		});
	});
});

describe("Source rendition rank", () => {
	it("breaks an exact tie by name, not catalog order", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				e: config("avc1.640028", { codedWidth: 1280, codedHeight: 720, bitrate: 3_000_000 }),
				d: config("avc1.64001e", { codedWidth: 1280, codedHeight: 720, bitrate: 3_000_000 }),
			}),
		});

		await waitFor(source.out.track, (value) => value === "d");
		expect(source.out.track.peek()).toBe("d");
		source.close();
	});

	it("ranks a known zero bitrate above an unknown one", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				unknown: config("avc1.640028", { codedWidth: 1280, codedHeight: 720 }),
				zero: config("avc1.64001e", { codedWidth: 1280, codedHeight: 720, bitrate: 0 }),
			}),
		});

		await waitFor(source.out.track, (value) => value === "zero");
		expect(source.out.track.peek()).toBe("zero");
		source.close();
	});

	it("prefers a known picture over a higher bitrate with no size", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				a: config("avc1.640028", { bitrate: 9_000_000 }),
				b: config("avc1.64001e", { codedWidth: 640, codedHeight: 360, bitrate: 1_000_000 }),
			}),
		});

		await waitFor(source.out.track, (value) => value === "b");
		expect(source.out.track.peek()).toBe("b");
		source.close();
	});
});

describe("Source rendition preference", () => {
	// An H.265 source beside its own H.264 compatibility transcode.
	const renditions = () => ({
		source: config("hvc1.1.6.L93.B0", { codedWidth: 1280, codedHeight: 720, bitrate: 2_000_000 }),
		fallback: config("avc1.64001f", { codedWidth: 1280, codedHeight: 720, bitrate: 4_000_000, preference: -1 }),
	});
	const decodes = (prefix: string) => (config: VideoDecoderConfig) => !config.codec.startsWith(prefix);

	it("selects a supported source over a lower preference with a higher bitrate", async () => {
		const source = new Source({ broadcast: mockBroadcast(renditions()) });

		await waitFor(source.out.track, (value) => value === "source");
		expect(source.out.track.peek()).toBe("source");
		source.close();
	});

	it("selects a supported source over a lower preference that fits the bitrate budget", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				source: config("hvc1.1.6.L93.B0", { bitrate: 2_000_000 }),
				fallback: config("avc1.64001f", { bitrate: 1_000_000, preference: -1 }),
			}),
			target: { bitrate: 1_500_000 },
		});

		await waitFor(source.out.track, (value) => value === "source");
		expect(source.out.track.peek()).toBe("source");
		source.close();
	});

	it("selects a lower preference when the source is unsupported", async () => {
		answer = decodes("hvc1");
		const source = new Source({ broadcast: mockBroadcast(renditions()) });

		await waitFor(source.out.track, (value) => value === "fallback");
		expect(source.out.track.peek()).toBe("fallback");
		source.close();
	});

	it("resolves three tiers to the highest supported one", async () => {
		const broadcast = mockBroadcast({
			av1: config("av01.0.08M.08", { codedWidth: 1280, codedHeight: 720, preference: 1 }),
			...renditions(),
		});
		const all = new Source({ broadcast });
		await waitFor(all.out.track, (value) => value === "av1");
		expect(all.out.track.peek()).toBe("av1");
		all.close();

		answer = decodes("av01");
		const noAv1 = new Source({ broadcast });
		await waitFor(noAv1.out.track, (value) => value === "source");
		expect(noAv1.out.track.peek()).toBe("source");
		noAv1.close();
	});

	it("lets a manual target select a lower preference", async () => {
		const source = new Source({
			broadcast: mockBroadcast(renditions()),
			target: { name: "fallback" },
		});

		await waitFor(source.out.track, (value) => value === "fallback");
		expect(source.out.track.peek()).toBe("fallback");
		source.close();
	});

	it("steps down a transcoded ladder that shares its source's preference", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				video: config("hvc1.1.6.L93.B0", {
					codedWidth: 1920,
					codedHeight: 1080,
					bitrate: 5_000_000,
					preference: 1,
				}),
				"video/360p": config("avc1.64001e", {
					codedWidth: 640,
					codedHeight: 360,
					bitrate: 600_000,
					preference: 1,
				}),
				other: config("avc1.640028", { codedWidth: 1280, codedHeight: 720, bitrate: 900_000 }),
			}),
			target: { bitrate: 1_000_000 },
		});

		await waitFor(source.out.track, (value) => value === "video/360p");
		expect(source.out.track.peek()).toBe("video/360p");
		source.close();
	});
});

describe("Source rendition orientation", () => {
	// A landscape program ranked first, beside a lower-ranked portrait one, each with a ladder.
	const renditions = () => ({
		wide: config("avc1.640028", { codedWidth: 1920, codedHeight: 1080, bitrate: 5_000_000 }),
		"wide/360p": config("avc1.64001e", { codedWidth: 640, codedHeight: 360, bitrate: 600_000 }),
		tall: config("vp09.00.10.08", { codedWidth: 1080, codedHeight: 1920, bitrate: 5_000_000, preference: -1 }),
		"tall/360p": config("vp09.00.10.08", { codedWidth: 360, codedHeight: 640, bitrate: 600_000, preference: -1 }),
	});

	it("follows the viewport across rotations, and takes the ranking without one", async () => {
		const target = new Signal<Target | undefined>(undefined);
		const source = new Source({ broadcast: mockBroadcast(renditions()), target });

		await waitFor(source.out.track, (value) => value === "wide");
		expect(source.out.track.peek()).toBe("wide");

		target.set({ width: 1080, height: 1920 });
		await waitFor(source.out.track, (value) => value === "tall");
		expect(source.out.track.peek()).toBe("tall");

		target.set({ width: 1920, height: 1080 });
		await waitFor(source.out.track, (value) => value === "wide");
		expect(source.out.track.peek()).toBe("wide");

		// A square box has no orientation, so the ranking decides.
		target.set({ width: 1920, height: 1920 });
		// The square target should leave the selected track unchanged.
		await yieldNow();
		expect(source.out.track.peek()).toBe("wide");
		source.close();
	});

	it.each(["failed", "abandoned", "completed"] as const)(
		"funds the playing video during a turn (%s)",
		async (end) => {
			// Both boxes fit the wide rendition, so only orientation and bandwidth can change the pick.
			const landscape = { width: 2560, height: 1920 };
			const target = new Signal<Target>(landscape);
			const estimate = new Signal<number | undefined>(10_000_000);
			const viewers = new Bandwidth.Viewers(estimate);
			const rate = new Signal<number | undefined>(undefined);
			const { wide, "wide/360p": low, "tall/360p": tall } = renditions();
			const source = new Source({ broadcast: mockBroadcast({ wide, low, tall }), target, rate });
			const effect = new Effect();
			const grant = holdViewer(effect, new Signal(viewers), source.out.ceiling);
			effect.run((reader) => rate.set(reader.get(grant)));
			try {
				await waitFor(rate, (value) => value === 6_250_000);
				expect(source.out.track.peek()).toBe("wide");
				source.promoted("wide");
				target.set({ width: 1920, height: 2560 });
				await waitFor(source.out.track, (value) => value === "tall");
				source.opening("tall");
				await yieldNow();

				const selected: (string | undefined)[] = [];
				effect.cleanup(source.out.track.subscribe((id) => selected.push(id)));
				if (end === "failed") {
					const playback = source.playback.peek();
					if (!playback) throw new Error("portrait was not opening");
					source.fail({ path: Path.from("live"), id: "tall" }, playback, undefined);
					await yieldNow();
					expect(selected).toEqual(["wide"]);
				} else if (end === "abandoned") {
					estimate.set(1_000_000);
					await yieldNow();
					expect(rate.peek()).toBe(1_000_000);
					target.set(landscape);
					await yieldNow();
					expect(selected).toEqual(["low"]);
				} else {
					expect(rate.peek()).toBe(5_000_000);
					source.promoted("tall");
					await yieldNow();
					expect(rate.peek()).toBe(750_000);
				}
			} finally {
				effect.close();
				source.close();
				viewers.close();
			}
		},
	);

	it("steps down within the orientation for the rate", async () => {
		const source = new Source({
			broadcast: mockBroadcast(renditions()),
			target: { width: 1080, height: 1920 },
			rate: 1_000_000,
		});

		await waitFor(source.out.track, (value) => value === "tall/360p");
		expect(source.out.track.peek()).toBe("tall/360p");
		source.close();
	});

	it("treats a square rendition as either orientation", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				...renditions(),
				square: config("avc1.640028", {
					codedWidth: 1440,
					codedHeight: 1440,
					bitrate: 5_000_000,
					preference: 1,
				}),
			}),
			target: { width: 1080, height: 1920 },
		});

		await waitFor(source.out.track, (value) => value === "square");
		expect(source.out.track.peek()).toBe("square");
		source.close();
	});

	it("falls back to the other orientation when its own can't be decoded", async () => {
		answer = (config) => !config.codec.startsWith("vp09");
		const source = new Source({ broadcast: mockBroadcast(renditions()), target: { width: 1080, height: 1920 } });

		await waitFor(source.out.track, (value) => value === "wide/360p");
		// Only the 360p landscape rendition fits a 1080-wide box.
		expect(source.out.track.peek()).toBe("wide/360p");
		source.close();
	});
});

describe("rotated renditions", () => {
	it("fits the box by the size as shown, the coded size turned by the rotation", async () => {
		const renditions = {
			"1080p": config("avc1.640028", { codedWidth: 1920, codedHeight: 1080 }),
			"720p": config("avc1.64001f", { codedWidth: 1280, codedHeight: 720 }),
			"360p": config("avc1.64001e", { codedWidth: 640, codedHeight: 360 }),
		};
		for (const [rotation, track] of [
			[90, "720p"],
			[270, "720p"],
			// Unturned, a landscape 720p is too wide for the portrait box.
			[0, "360p"],
			[180, "360p"],
		] as const) {
			const broadcast = {
				path: new Signal(Path.from("live")),
				out: { catalog: new Signal({ video: { renditions, rotation } }) },
				origin: new Signal(undefined),
				snapshot: new Signal(undefined),
			} as unknown as Broadcast;
			const source = new Source({ broadcast, target: { width: 720, height: 1280 } });
			await waitFor(source.out.track, (value) => value === track);
			expect([rotation, source.out.track.peek()]).toEqual([rotation, track]);
			source.close();
		}
	});
});

describe("conflicting rendition metadata", () => {
	it("keeps the first ranking's best picture when bitrate metadata has no common name", async () => {
		const source = new Source({
			broadcast: mockBroadcast({
				picture: config("avc1.640028", { codedWidth: 640, codedHeight: 360 }),
				bitrate: config("avc1.640028", { bitrate: 500000 }),
			}),
			target: { width: 640, height: 360, bitrate: 1000000 },
		});
		try {
			if (!source.pending.peek()) await source.pending.changed();
			while (source.pending.peek()) await source.pending.changed();
			expect(source.out.track.peek()).toBe("picture");
		} finally {
			source.close();
		}
	});
});

describe("Source viewer ceiling", () => {
	const ladder = () => ({
		"360p": config("avc1.640028", { codedWidth: 640, codedHeight: 360, bitrate: 800_000 }),
		"720p": config("avc1.640028", { codedWidth: 1280, codedHeight: 720, bitrate: 2_400_000 }),
		"1080p": config("avc1.640028", { codedWidth: 1920, codedHeight: 1080, bitrate: 4_000_000 }),
	});

	it("follows the highest enabled rendition through enable and disable flips", async () => {
		const renditions = ladder();
		const { broadcast, catalog } = mutableBroadcast(renditions);
		const source = new Source({ broadcast });
		try {
			await waitFor(source.out.ceiling, (value) => value === 5_000_000);
			// Over the selection margin, so a rate that reaches it selects 1080p.
			expect(source.out.ceiling.peek()).toBe(5_000_000);

			catalog.set({
				video: { renditions: { ...renditions, "1080p": { ...renditions["1080p"], enabled: false } } },
			});
			await waitFor(source.out.ceiling, (value) => value === 3_000_000);
			expect(source.out.ceiling.peek()).toBe(3_000_000);

			catalog.set({ video: { renditions } });
			await waitFor(source.out.ceiling, (value) => value === 5_000_000);
			expect(source.out.ceiling.peek()).toBe(5_000_000);
		} finally {
			source.close();
		}
	});

	it("is a rate that selects that rendition, and holds it down to its bitrate", async () => {
		const renditions = ladder();
		const bitrate = renditions["1080p"].bitrate ?? 0;
		const rate = new Signal<number | undefined>(bitrate);
		const source = new Source({ broadcast: mockBroadcast(renditions), rate });
		try {
			await waitFor(source.out.ceiling, (value) => value !== undefined);
			const ceiling = source.out.ceiling.peek() ?? 0;

			// Before 1080p is playing, even ceiling - 1 does not switch up to it.
			await waitFor(source.out.track, (value) => value === "720p");
			rate.set(ceiling - 1);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");

			// Reaching the ceiling selects 1080p.
			rate.set(ceiling);
			await waitFor(source.out.track, (value) => value === "1080p");
			expect(source.out.track.peek()).toBe("1080p");

			// Once playing, 1080p holds across the deadband [bitrate, ceiling] down to its bitrate.
			rate.set(ceiling - 1);
			await yieldNow();
			expect(source.out.track.peek()).toBe("1080p");

			rate.set(bitrate);
			await yieldNow();
			expect(source.out.track.peek()).toBe("1080p");

			// Dropping below its bitrate switches down, and staying below the ceiling does not flap back.
			rate.set(bitrate - 1);
			await waitFor(source.out.track, (value) => value === "720p");
			expect(source.out.track.peek()).toBe("720p");

			rate.set(ceiling - 1);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");

			rate.set(ceiling);
			await waitFor(source.out.track, (value) => value === "1080p");
			expect(source.out.track.peek()).toBe("1080p");
		} finally {
			source.close();
		}
	});

	it("backs off aborted automatic upgrades and wakes at the inclusive ceiling", async () => {
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");

			// Estimate noise inside the margin must not abort a rendition already opening.
			rate.set(4_990_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("1080p");

			// The lower estimate aborts the pending upgrade, and the next exact-ceiling spike is held.
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			rate.set(5_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1_999));
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1));
			await waitFor(source.out.track, (value) => value === "1080p");

			// A second abort doubles the cooldown rather than returning to the initial delay.
			source.opening("1080p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			rate.set(5_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(3_999));
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1));
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("requires continuous headroom when recovery starts after the cooldown", async () => {
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			await clock.advance(Duration.secs(3));
			rate.set(5_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1_999));
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1));
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("backs off a rapid post-promotion down-switch", async () => {
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			source.promoted("1080p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.secs(2));
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("keeps the rendition on screen when a down-switch is cancelled", async () => {
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			source.promoted("1080p");

			// Dips shorter than a handoff, within the stability window and long after it.
			for (const pause of [Duration.secs(3), Duration.secs(60)]) {
				await clock.advance(pause);
				for (let dip = 0; dip < 3; dip++) {
					rate.set(3_900_000);
					await waitFor(source.out.track, (value) => value === "720p");
					source.opening("720p");
					rate.set(5_000_000);
					await waitFor(source.out.track, (value) => value === "1080p");
					source.opening("1080p");
				}
			}

			// Nothing was charged, so a completed down-switch recovers at once.
			rate.set(3_900_000);
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("does not charge the rendition a target replaced for a later bandwidth drop", async () => {
		const rate = new Signal<number | undefined>(3_000_000);
		const target = new Signal<Target | undefined>(undefined);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate, target });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			source.promoted("1080p");

			// The viewer pins 720p, whose opening a cleared pin and a bandwidth drop then replace.
			target.set({ name: "720p" });
			await waitFor(source.out.track, (value) => value === "720p");
			target.set(undefined);
			await yieldNow();
			rate.set(1_000_000);
			await waitFor(source.out.track, (value) => value === "360p");
			source.promoted("360p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("backs off a promoted rung after a stepped bandwidth drop", async () => {
		const rate = new Signal<number | undefined>(1_000_000);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate });
		try {
			await waitFor(source.out.track, (value) => value === "360p");
			source.promoted("360p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			source.opening("720p");
			source.promoted("720p");

			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			rate.set(1_000_000);
			await waitFor(source.out.track, (value) => value === "360p");
			source.promoted("360p");

			rate.set(3_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("360p");
			await clock.advance(Duration.secs(2));
			await waitFor(source.out.track, (value) => value === "720p");
		} finally {
			source.close();
		}
	});

	it("keeps an explicit target bitrate cap strict without rate hysteresis", async () => {
		const renditions = ladder();
		const target = new Signal<Target | undefined>(undefined);
		const rate = new Signal<number | undefined>(5_000_000);
		const source = new Source({ broadcast: mockBroadcast(renditions), target, rate });
		try {
			await waitFor(source.out.track, (value) => value === "1080p");
			expect(source.out.track.peek()).toBe("1080p");

			// Even with a full receive rate and 1080p playing, an explicit cap below 1080p's bitrate switches down immediately.
			target.set({ bitrate: (renditions["1080p"].bitrate ?? 0) - 1 });
			await waitFor(source.out.track, (value) => value === "720p");
			expect(source.out.track.peek()).toBe("720p");

			// Explicit cap matches rendition bitrate strictly with no MARGIN discount.
			target.set({ bitrate: renditions["720p"].bitrate });
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");

			target.set({ bitrate: (renditions["720p"].bitrate ?? 0) - 1 });
			await waitFor(source.out.track, (value) => value === "360p");
			expect(source.out.track.peek()).toBe("360p");
		} finally {
			source.close();
		}
	});

	it("keeps cooldowns across an unchanged catalog update and bypasses them for a target", async () => {
		const renditions = ladder();
		const mutable = mutableBroadcast(renditions);
		const rate = new Signal<number | undefined>(3_000_000);
		const target = new Signal<Target | undefined>(undefined);
		const source = new Source({ broadcast: mutable.broadcast, rate, target });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			mutable.catalog.set({ video: { renditions: { ...renditions } } });
			rate.set(5_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			target.set({ name: "1080p" });
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("bypasses cooldowns when a target object is edited in place", async () => {
		const renditions = ladder();
		const target = new Signal<Target | undefined>({});
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mockBroadcast(renditions), rate, target });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");

			target.mutate((value) => {
				if (value) value.name = "1080p";
			});
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("clears cooldowns when the active publisher changes under one reader", async () => {
		const renditions = ladder();
		const mutable = mutableBroadcast(renditions);
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mutable.broadcast, rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");

			mutable.active.set({ closed: new Signal(undefined) } as unknown as Moq.Broadcast.Consumer);
			await yieldNow();
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("does not charge a catalog bitrate change as an aborted upgrade", async () => {
		const renditions = ladder();
		const mutable = mutableBroadcast(renditions);
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mutable.broadcast, rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");

			// A higher declared bitrate makes the current rendition unaffordable without changing the
			// receive rate. This catalog-driven descent must not enter ABR backoff.
			mutable.catalog.set({
				video: {
					renditions: {
						...renditions,
						"1080p": Catalog.VideoConfigSchema.parse({ ...renditions["1080p"], bitrate: 6_000_000 }),
					},
				},
			});
			await waitFor(source.out.track, (value) => value === "720p");

			mutable.catalog.set({ video: { renditions } });
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("keeps backoff failures while a stalled retry stays opening past BACKOFF_RESET", async () => {
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");

			// First abort -> failures = 1 (2s cooldown).
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			rate.set(5_000_000);
			await clock.advance(Duration.secs(2));
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");

			// Stay opening past cooldown + BACKOFF_RESET (2s + 12s = 14s).
			await clock.advance(Duration.secs(13));
			expect(source.out.track.peek()).toBe("1080p");

			// Aborting the stalled retry must escalate failures to 2 (4s cooldown), not reset to 1 (2s).
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			rate.set(5_000_000);
			await clock.advance(Duration.millis(3_999));
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1));
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("preserves rapid-downswitch tracking when promoted before BACKOFF_STABLE past BACKOFF_RESET", async () => {
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");

			// First abort -> failures = 1 (2s cooldown).
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			rate.set(5_000_000);
			await clock.advance(Duration.secs(2));
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");

			// Promoted at t=13s (just before 2s + 12s = 14s).
			await clock.advance(Duration.secs(11));
			source.promoted("1080p");

			// Advance past t=14s (still < 6s after promotion) and trigger a rate observation before dropping.
			await clock.advance(Duration.secs(2));
			rate.set(5_100_000);
			await yieldNow();
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");

			// Rapid down-switch must still be charged (failures = 2 -> 4s cooldown).
			rate.set(5_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(3_999));
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1));
			await waitFor(source.out.track, (value) => value === "1080p");
		} finally {
			source.close();
		}
	});

	it("keeps ABR backoff and promotion marks across a 1 px viewport resize", async () => {
		const rate = new Signal<number | undefined>(3_000_000);
		const target = new Signal<Target | undefined>({ width: 2000, height: 1200 });
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate, target });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			source.opening("1080p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			rate.set(5_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");

			// A 1 px ResizeObserver update must not bypass 1080p's cooldown.
			target.set({ width: 1999, height: 1200 });
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1_999));
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1));
			await waitFor(source.out.track, (value) => value === "1080p");

			// A 1 px resize while a promoted rendition is < BACKOFF_STABLE must not clear its promotion mark.
			source.opening("1080p");
			source.promoted("1080p");
			target.set({ width: 1998, height: 1200 });
			await yieldNow();
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");
			rate.set(5_000_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
		} finally {
			source.close();
		}
	});

	it("keeps ABR backoff when an intermediate pending candidate fails to decode", async () => {
		const renditions = {
			...ladder(),
			"1440p": config("avc1.640028", { codedWidth: 2560, codedHeight: 1440, bitrate: 6_000_000 }),
		};
		const rate = new Signal<number | undefined>(3_000_000);
		const source = new Source({ broadcast: mockBroadcast(renditions), rate });
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			source.promoted("720p");

			// Abort 1440p so it enters a 2s cooldown.
			rate.set(8_000_000);
			await waitFor(source.out.track, (value) => value === "1440p");
			source.opening("1440p");
			rate.set(3_000_000);
			await waitFor(source.out.track, (value) => value === "720p");

			// With 1440p backed off, 8M selects 1080p as the next permitted upgrade.
			rate.set(8_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			const playback = source.playback.peek();
			if (!playback) throw new Error("missing playback identity");

			// 1080p fails to decode: 1440p must still stay gated until its 2s cooldown elapses.
			source.fail({ path: Path.from("live"), id: "1080p" }, playback, undefined);
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1_999));
			expect(source.out.track.peek()).toBe("720p");
			await clock.advance(Duration.millis(1));
			await waitFor(source.out.track, (value) => value === "1440p");
		} finally {
			source.close();
		}
	});

	it("keeps opening hysteresis on a forced viewport turn through estimate noise", async () => {
		const renditions = {
			wide: config("avc1.640028", { codedWidth: 1920, codedHeight: 1080, bitrate: 4_000_000 }),
			tall: config("avc1.640028", { codedWidth: 1080, codedHeight: 1920, bitrate: 4_000_000 }),
			"tall/360p": config("avc1.640028", { codedWidth: 360, codedHeight: 640, bitrate: 600_000 }),
		};
		const rate = new Signal<number | undefined>(5_000_000);
		const target = new Signal<Target | undefined>({ width: 1920, height: 1080 });
		const source = new Source({ broadcast: mockBroadcast(renditions), rate, target });
		try {
			await waitFor(source.out.track, (value) => value === "wide");
			source.promoted("wide");

			// Rotate to portrait: `tall` starts opening while `wide` still plays.
			target.set({ width: 1080, height: 1920 });
			await waitFor(source.out.track, (value) => value === "tall");
			source.opening("tall");

			// Estimate dips inside the margin (0.8 * 4.9M = 3.92M < 4.0M <= 4.9M): `tall` must keep
			// its full-rate opening allowance instead of flapping down to `tall/360p`.
			rate.set(4_900_000);
			await yieldNow();
			expect(source.out.track.peek()).toBe("tall");
		} finally {
			source.close();
		}
	});

	it("holds the last rate while it is unknown, and ranks alone before the first", async () => {
		const rate = new Signal<number | undefined>(undefined);
		const source = new Source({ broadcast: mockBroadcast(ladder()), rate });
		try {
			await waitFor(source.out.track, (value) => value === "1080p");
			expect(source.out.track.peek()).toBe("1080p");

			rate.set(1_000_000);
			await waitFor(source.out.track, (value) => value === "360p");
			expect(source.out.track.peek()).toBe("360p");

			rate.set(undefined);
			// Let the estimate clear before checking that selection keeps the current track.
			await yieldNow();
			expect(source.out.track.peek()).toBe("360p");
		} finally {
			source.close();
		}
	});

	it("prices a rendition without a catalog bitrate by its size, and is unset when none is priced", async () => {
		const fourK = config("avc1.640028", { codedWidth: 3840, codedHeight: 2160 });
		const priced = Catalog.Video.expectedBitrate(fourK) ?? 0;
		const { broadcast, catalog } = mutableBroadcast({
			"360p": config("avc1.640028", { codedWidth: 640, codedHeight: 360, bitrate: 800_000 }),
			"4k": fourK,
		});
		const source = new Source({ broadcast });
		try {
			const ceiling = Math.ceil(priced / 0.8);
			await waitFor(source.out.ceiling, (value) => value === ceiling);
			expect(source.out.ceiling.peek()).toBe(ceiling);

			catalog.set({ video: { renditions: { unsized: config("avc1.640028") } } });
			await waitFor(source.out.ceiling, (value) => value === undefined);
			expect(source.out.ceiling.peek()).toBeUndefined();
		} finally {
			source.close();
		}
	});

	it("selects a transcoder's unlabelled source over its rungs once the rate reaches its size's cost", async () => {
		const source1080 = config("avc1.640028", { codedWidth: 1920, codedHeight: 1080 });
		// 1080p30 H.264 typically costs about 6 Mb/s.
		const priced = Catalog.Video.expectedBitrate(source1080) ?? 0;
		expect(priced).toBeGreaterThan(5_900_000);
		const rate = new Signal<number | undefined>(undefined);
		const source = new Source({
			broadcast: mockBroadcast({
				source: source1080,
				"720p": config("avc1.64001f", { codedWidth: 1280, codedHeight: 720, bitrate: 2_500_000 }),
				"360p": config("avc1.64001e", { codedWidth: 640, codedHeight: 360, bitrate: 800_000 }),
			}),
			rate,
		});
		try {
			// The viewer's ceiling funds the source, not just the largest rung.
			await waitFor(source.out.ceiling, (value) => value !== undefined);
			const ceiling = source.out.ceiling.peek() ?? 0;
			expect(ceiling).toBe(Math.ceil(priced / 0.8));

			rate.set(ceiling);
			await waitFor(source.out.track, (value) => value === "source");
			expect(source.out.track.peek()).toBe("source");

			// Short of the source's cost, though past the 720p rung's: the rung, not the source.
			rate.set(4_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			expect(source.out.track.peek()).toBe("720p");

			rate.set(1_000_000);
			await waitFor(source.out.track, (value) => value === "360p");
			expect(source.out.track.peek()).toBe("360p");

			rate.set(ceiling);
			await waitFor(source.out.track, (value) => value === "source");
			expect(source.out.track.peek()).toBe("source");
		} finally {
			source.close();
		}
	});

	it("never prices an unlabelled source below the rate it was measured to need", async () => {
		const rate = new Signal<number | undefined>(10_000_000);
		const source = new Source({
			broadcast: mockBroadcast({
				source: config("avc1.640028", { codedWidth: 1920, codedHeight: 1080 }),
				"720p": config("avc1.64001f", { codedWidth: 1280, codedHeight: 720, bitrate: 2_500_000 }),
			}),
			rate,
		});
		try {
			// Priced at its size's typical cost, about 6 Mb/s, the source fits a 10 Mb/s link.
			await waitFor(source.out.track, (value) => value === "source");
			expect(source.out.track.peek()).toBe("source");

			// It sends 15 Mb/s, which the link can't carry: the rung, and a ceiling that affords the source.
			source.observe({ path: Path.from("live"), id: "source" }, {}, 15_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			expect(source.out.track.peek()).toBe("720p");
			expect(source.out.ceiling.peek()).toBe(Math.ceil(15_000_000 / 0.8));

			// A link that carries what it measured selects it again.
			rate.set(20_000_000);
			await waitFor(source.out.track, (value) => value === "source");
			expect(source.out.track.peek()).toBe("source");
		} finally {
			source.close();
		}
	});

	it("keeps a declared bitrate, and ignores rates measured on another broadcast", async () => {
		const source1080 = config("avc1.640028", { codedWidth: 1920, codedHeight: 1080 });
		const sized = Math.ceil((Catalog.Video.expectedBitrate(source1080) ?? 0) / 0.8);
		const source = new Source({
			broadcast: mockBroadcast({
				"720p": config("avc1.64001f", { codedWidth: 1280, codedHeight: 720, bitrate: 2_500_000 }),
				"360p": config("avc1.64001e", { codedWidth: 640, codedHeight: 360, bitrate: 800_000 }),
				source: source1080,
			}),
			rate: 3_500_000,
		});
		try {
			await waitFor(source.out.track, (value) => value === "720p");
			await waitFor(source.out.ceiling, (value) => value === sized);
			// A declared bitrate is the encoder's ceiling, which a measurement never raises.
			source.observe({ path: Path.from("live"), id: "720p" }, {}, 5_000_000);
			source.observe({ path: Path.from("live"), id: "source" }, {}, 7_000_000);
			await waitFor(source.out.ceiling, (value) => value === Math.ceil(7_000_000 / 0.8));
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");

			// The same name on another broadcast is other media.
			source.observe({ path: Path.from("other"), id: "source" }, {}, 50_000_000);
			await yieldNow();
			expect(source.out.ceiling.peek()).toBe(Math.ceil(7_000_000 / 0.8));
		} finally {
			source.close();
		}
	});

	it("forgets a measurement once its rendition reads other media", async () => {
		const source1080 = config("avc1.640028", { codedWidth: 1920, codedHeight: 1080 });
		const rung = config("avc1.64001f", { codedWidth: 1280, codedHeight: 720, bitrate: 2_500_000 });
		const { broadcast, catalog } = mutableBroadcast({ source: source1080, "720p": rung });
		const source = new Source({ broadcast, rate: 10_000_000 });
		try {
			await waitFor(source.out.track, (value) => value === "source");
			source.observe({ path: Path.from("live"), id: "source" }, {}, 15_000_000);
			await waitFor(source.out.track, (value) => value === "720p");

			// A new label names the same media, still too costly for the link.
			catalog.set({ video: { renditions: { source: { ...source1080, label: "Source" }, "720p": rung } } });
			await waitFor(source.out.available, (value) => value.source?.label === "Source");
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");
			expect(source.out.ceiling.peek()).toBe(Math.ceil(15_000_000 / 0.8));

			// Another track under the same ID is priced at its size again, which fits.
			catalog.set({ video: { renditions: { source: { ...source1080, track: "new" }, "720p": rung } } });
			await waitFor(source.out.track, (value) => value === "source");
			expect(source.out.track.peek()).toBe("source");
		} finally {
			source.close();
		}
	});

	it("forgets a measurement once its broadcast closes", async () => {
		const source1080 = config("avc1.640028", { codedWidth: 1920, codedHeight: 1080 });
		const rung = config("avc1.64001f", { codedWidth: 1280, codedHeight: 720, bitrate: 2_500_000 });
		const { broadcast, catalog, active } = mutableBroadcast({ source: source1080, "720p": rung });
		const closed = new Signal<null | undefined>(undefined);
		const first = { closed } as unknown as Moq.Broadcast.Consumer;
		active.set(first);
		const source = new Source({ broadcast, rate: 10_000_000 });
		try {
			await waitFor(source.out.track, (value) => value === "source");
			source.observe({ path: Path.from("live"), id: "source" }, {}, 15_000_000, first);
			await waitFor(source.out.track, (value) => value === "720p");

			// A label edit while the broadcast stays open keeps the measurement.
			catalog.set({ video: { renditions: { source: { ...source1080, label: "Source" }, "720p": rung } } });
			await waitFor(source.out.available, (value) => value.source?.label === "Source");
			await yieldNow();
			expect(source.out.track.peek()).toBe("720p");

			// Closing the broadcast (publisher restart) drops the stale rate and rejects late reports from it.
			closed.set(null);
			await waitFor(source.out.track, (value) => value === "source");
			expect(source.out.track.peek()).toBe("source");

			const replacement = {
				closed: new Signal<null | undefined>(undefined),
			} as unknown as Moq.Broadcast.Consumer;
			active.set(replacement);
			source.observe({ path: Path.from("live"), id: "source" }, {}, 15_000_000, first);
			await yieldNow();
			expect(source.out.track.peek()).toBe("source");
		} finally {
			source.close();
		}
	});

	it("never trades a larger picture for a smaller one that costs more as the rate rises", async () => {
		// An unlabelled 1080p AV1 source prices below the 720p H.264 rung beside it.
		const av1 = config("av01.0.08M.08", { codedWidth: 1920, codedHeight: 1080 });
		const h264 = config("avc1.64001f", { codedWidth: 1280, codedHeight: 720 });
		const sourcePrice = Catalog.Video.expectedBitrate(av1) ?? 0;
		const rungPrice = Catalog.Video.expectedBitrate(h264) ?? 0;
		expect(sourcePrice).toBeLessThan(rungPrice);
		const rate = new Signal<number | undefined>(undefined);
		const source = new Source({ broadcast: mockBroadcast({ source: av1, "720p": h264 }), rate });
		try {
			await waitFor(source.out.ceiling, (value) => value !== undefined);
			expect(source.out.ceiling.peek()).toBe(Math.ceil(sourcePrice / 0.8));
			for (const price of [sourcePrice, rungPrice, 10 * rungPrice]) {
				rate.set(Math.ceil(price / 0.8));
				await waitFor(source.out.track, (value) => value === "source");
				expect(source.out.track.peek()).toBe("source");
			}
		} finally {
			source.close();
		}
	});

	it("never picks a smaller picture as the rate rises under a height cap", async () => {
		// The AV1 source is the cheapest, but the 720p cap excludes it, so it can't push the pick to 540p.
		const renditions = {
			source: config("av01.0.08M.08", { codedWidth: 1920, codedHeight: 1080 }),
			"720p": config("avc1.64001f", { codedWidth: 1280, codedHeight: 720, bitrate: 3_980_000 }),
			"540p": config("avc1.64001f", { codedWidth: 960, codedHeight: 540, bitrate: 3_700_000 }),
		};
		const target = new Signal<Target | undefined>({ height: 720 });
		const rate = new Signal<number | undefined>(undefined);
		const source = new Source({ broadcast: mockBroadcast(renditions), target, rate });
		try {
			await waitFor(source.out.ceiling, (value) => value !== undefined);
			expect(source.out.ceiling.peek()).toBe(Math.ceil(3_980_000 / 0.8));
			let area = 0;
			for (const grant of [3_000_000, 4_500_000, 4_700_000, 5_000_000, 20_000_000]) {
				rate.set(grant);
				await yieldNow();
				const picked = source.out.track.peek() ?? "";
				expect(picked).not.toBe("source");
				const config = renditions[picked as keyof typeof renditions];
				const picture = (config.codedWidth ?? 0) * (config.codedHeight ?? 0);
				expect(picture).toBeGreaterThanOrEqual(area);
				area = picture;
			}
			expect(source.out.track.peek()).toBe("720p");
		} finally {
			source.close();
		}
	});

	it("steps down a ladder that declares no bitrate at all by its sizes", async () => {
		const rate = new Signal<number | undefined>(undefined);
		const source = new Source({
			broadcast: mockBroadcast({
				"1080p": config("avc1.640028", { codedWidth: 1920, codedHeight: 1080 }),
				"720p": config("avc1.64001f", { codedWidth: 1280, codedHeight: 720 }),
				"360p": config("avc1.64001e", { codedWidth: 640, codedHeight: 360 }),
			}),
			rate,
		});
		try {
			rate.set(10_000_000);
			await waitFor(source.out.track, (value) => value === "1080p");
			expect(source.out.track.peek()).toBe("1080p");

			// 1.6 Mb/s after the margin: only 360p (about 1.4 Mb/s) fits.
			rate.set(2_000_000);
			await waitFor(source.out.track, (value) => value === "360p");
			expect(source.out.track.peek()).toBe("360p");

			rate.set(6_000_000);
			await waitFor(source.out.track, (value) => value === "720p");
			expect(source.out.track.peek()).toBe("720p");
		} finally {
			source.close();
		}
	});

	it("stays within the target's caps, without margin when the rate cannot steer", async () => {
		const target = new Signal<Target | undefined>({ height: 720 });
		const source = new Source({ broadcast: mockBroadcast(ladder()), target });
		try {
			await waitFor(source.out.ceiling, (value) => value === 3_000_000);
			expect(source.out.ceiling.peek()).toBe(3_000_000);

			target.set({ name: "360p" });
			await waitFor(source.out.ceiling, (value) => value === 800_000);
			expect(source.out.ceiling.peek()).toBe(800_000);

			target.set({ bitrate: 3_000_000 });
			await waitFor(source.out.ceiling, (value) => value === 2_400_000);
			expect(source.out.ceiling.peek()).toBe(2_400_000);

			// A zero bitrate is explicit too: the lowest rendition, not the rate's pick.
			target.set({ bitrate: 0 });
			await waitFor(source.out.ceiling, (value) => value === 800_000);
			expect(source.out.ceiling.peek()).toBe(800_000);
		} finally {
			source.close();
		}
	});
});

it("keeps the rate-selected track as slower probes raise its ceiling", async () => {
	const low = Promise.withResolvers<boolean>();
	const high = Promise.withResolvers<boolean>();
	const probes: string[] = [];
	answer = ({ codec }) => {
		probes.push(codec);
		if (codec === "vp8") return low.promise;
		if (codec === "avc1.640028") return high.promise;
		return true;
	};
	const source = new Source({
		broadcast: mockBroadcast({
			low: config("vp8", { bitrate: 400_000 }),
			high: config("avc1.640028", { bitrate: 2_000_000 }),
			mid: config("avc1.64001f", { bitrate: 800_000 }),
		}),
		rate: 1_000_000,
	});
	const tracks: (string | undefined)[] = [];
	const unsubscribe = source.out.track.subscribe((name) => tracks.push(name));
	try {
		await clock.advance(Duration.ZERO);
		expect(source.out.track.peek()).toBe("mid");
		expect(source.out.ceiling.peek()).toBe(1_000_000);
		expect(probes[0]).toBe("avc1.64001f");
		high.resolve(true);
		await clock.fire();
		expect(source.out.ceiling.peek()).toBe(2_500_000);
		low.resolve(true);
		await clock.advance(Duration.ZERO);
		expect(Object.keys(source.out.available.peek())).toHaveLength(3);
		expect(tracks).toEqual(["mid"]);
		expect(source.out.ceiling.peek()).toBe(2_500_000);
	} finally {
		unsubscribe();
		source.close();
	}
});

it("releases shared startup once only disabled probes remain, without declaring them unsupported", async () => {
	const disabled = Promise.withResolvers<boolean>();
	answer = ({ codec }) => (codec === "vp8" ? disabled.promise : false);
	const source = new Source({
		broadcast: mockBroadcast({ off: config("vp8", { enabled: false }), main: config("avc1.640028") }),
	});
	try {
		await waitFor(source.pending, Boolean);
		await waitFor(source.pending, (pending) => !pending);
		expect(source.out.error.peek()).toBeUndefined();
		disabled.resolve(true);
		await waitFor(source.out.available, (available) => Object.hasOwn(available, "off"));
		expect(source.out.track.peek()).toBeUndefined();
	} finally {
		source.close();
	}
});

it("starts a fallback even if the initial preference hangs", async () => {
	const preferred = Promise.withResolvers<boolean>();
	const calls: string[] = [];
	answer = ({ codec }) => {
		calls.push(codec);
		return codec === "vp8" || preferred.promise;
	};
	const main = (jitter: number) => config("avc1.640028", { preference: 1, jitter });
	const renditions = { backup: config("vp8"), main: main(0) };
	const { broadcast, catalog } = mutableBroadcast(renditions);
	const source = new Source({ broadcast });
	try {
		await clock.advance(Duration.millis(150));
		expect(source.out.track.peek()).toBeUndefined();
		catalog.set({ video: { renditions: { ...renditions, main: main(10) } } });
		await clock.advance(Duration.millis(51));
		expect(source.out.track.peek()).toBe("backup");
		expect(source.pending.peek()).toBe(false);
		expect(source.out.error.peek()).toBeUndefined();
		expect(Object.keys(source.out.available.peek())).toEqual(["backup"]);
		const latest = main(20);
		catalog.set({ video: { renditions: { ...renditions, main: latest } } });
		await clock.advance(Duration.ZERO);
		expect(source.pending.peek()).toBe(false);
		preferred.resolve(true);
		await clock.advance(Duration.ZERO);
		expect(source.out.track.peek()).toBe("main");
		expect(source.out.config.peek()).toEqual(latest);
		expect(calls).toEqual(["avc1.640028", "vp8"]);
	} finally {
		source.close();
	}
});

it.each([true, false])("starts directly on the best supported 1080p track (AV1 supported: %s)", async (av1) => {
	const preferred = Promise.withResolvers<boolean>();
	const second = Promise.withResolvers<boolean>();
	answer = ({ codec }) => {
		if (codec === "av01.0.08M.08") return preferred.promise;
		if (codec === "avc1.640028") return second.promise;
		return true;
	};
	const hd = { codedWidth: 1920, codedHeight: 1080 };
	const source = new Source({
		broadcast: mockBroadcast({
			low: config("vp8", { codedWidth: 640, codedHeight: 360 }),
			"av1-1080": config("av01.0.08M.08", { ...hd, preference: 1 }),
			"avc-1080": config("avc1.640028", hd),
		}),
		target: { height: 1080 },
	});
	const tracks: (string | undefined)[] = [];
	const unsubscribe = source.out.track.subscribe((track) => tracks.push(track));
	try {
		await clock.advance(Duration.millis(100));
		preferred.resolve(av1);
		await clock.advance(Duration.millis(50));
		expect(tracks).toEqual(av1 ? ["av1-1080"] : []);
		second.resolve(true);
		await clock.advance(Duration.ZERO);
		expect(tracks).toEqual([av1 ? "av1-1080" : "avc-1080"]);
	} finally {
		unsubscribe();
		source.close();
	}
});

it.each([true, false])(
	"ranks slow answers for 200 ms after the first playable result (best within grace: %s)",
	async (early) => {
		const low = Promise.withResolvers<boolean>();
		const mid = Promise.withResolvers<boolean>();
		const high = Promise.withResolvers<boolean>();
		answer = ({ codec }) => (codec === "vp8" ? low.promise : codec === "avc1.640028" ? mid.promise : high.promise);
		const source = new Source({
			broadcast: mockBroadcast({
				low: config("vp8"),
				mid: config("avc1.640028", { preference: 1 }),
				high: config("av01.0.08M.08", { preference: 2 }),
			}),
		});
		const tracks: (string | undefined)[] = [];
		const unsubscribe = source.out.track.subscribe((track) => tracks.push(track));
		try {
			await clock.advance(Duration.millis(301));
			expect(source.pending.peek()).toBe(true);
			low.resolve(true);
			await clock.advance(Duration.millis(1));
			mid.resolve(true);
			await clock.advance(Duration.millis(198));
			expect(source.pending.peek()).toBe(true);
			expect(tracks).toEqual([]);
			if (!early) {
				await clock.advance(Duration.millis(1));
				expect(tracks).toEqual(["mid"]);
			}
			high.resolve(true);
			await clock.advance(Duration.ZERO);
			expect(tracks).toEqual(early ? ["high"] : ["mid", "high"]);
			expect(source.pending.peek()).toBe(false);
		} finally {
			unsubscribe();
			source.close();
		}
	},
);

// The height cap keeps only `large` and `small`, so the 1080p rendition the budget alone would afford
// can't change the pick: selection publishes the cheapest kept rendition without waiting for its probe.
it("never waits on a rendition the picture cap excludes", async () => {
	const over = Promise.withResolvers<boolean>();
	const large = Promise.withResolvers<boolean>();
	answer = ({ codec }) => (codec === "vp8" ? over.promise : codec === "avc1.640028" ? large.promise : true);
	const source = new Source({
		broadcast: mockBroadcast({
			large: config("avc1.640028", { codedWidth: 640, codedHeight: 360, bitrate: 2_000_000 }),
			small: config("avc1.64001f", { codedWidth: 320, codedHeight: 180, bitrate: 1_500_000 }),
			over: config("vp8", { codedWidth: 1920, codedHeight: 1080, bitrate: 500_000 }),
		}),
		target: { height: 720, bitrate: 1_000_000 },
	});
	try {
		await clock.advance(Duration.ZERO);
		large.resolve(true);
		await clock.advance(Duration.millis(50));
		expect(source.out.track.peek()).toBe("small");
		over.resolve(true);
		await clock.advance(Duration.ZERO);
		expect(source.out.track.peek()).toBe("small");
	} finally {
		source.close();
	}
});
