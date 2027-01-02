import { describe, expect, it, onTestFinished, spyOn } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import * as Json from "@moq/json";
import * as Msf from "@moq/msf";
import * as Moq from "@moq/net";
import { Origin, Path, Time } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { key } from "../../json/src/key.test-util.ts";
import { accept, connect } from "../../net/src/connection/index.ts";
import { Fetch, FetchOk } from "../../net/src/ietf/fetch.ts";
import * as Ietf from "../../net/src/ietf/index.ts";
import { FetchFrame } from "../../net/src/ietf/object.ts";
import { RequestError } from "../../net/src/ietf/request.ts";
import { NativeSession } from "../../net/src/ietf/session.ts";
import { Subscribe, SubscribeOk } from "../../net/src/ietf/subscribe.ts";
import { Subscriber as IetfSubscriber } from "../../net/src/ietf/subscriber.ts";
import { TrackStatusRequest } from "../../net/src/ietf/track.ts";
import { hooks } from "../../net/src/internal.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { createMockTransportPair, manual } from "../../net/src/mock.ts";
import { Reader, Stream, Writer } from "../../net/src/stream.ts";
import { wireOf } from "../../net/src/wire.ts";
import { Broadcast } from "./broadcast.ts";
import { defined } from "./defined.test-util.ts";
import { Sync } from "./sync.ts";
import { Source as VideoSource } from "./video/source.ts";
import { waitFor } from "./wait-for.test-util.ts";
import { stubSupport } from "./webcodecs.test-util.ts";

function publish(origin: Origin.Producer, path: Path.Valid) {
	return origin.route(path).broadcast;
}

// A real origin with local broadcasts at the given paths. Resolution is proven by
// discrimination: `relativeBroadcast` resolves blind against the table (follow: false), so
// a defined result means the reference resolved to a published path and nothing else.
function origin(paths: string[]): Origin.Producer {
	const producer = new Origin.Producer();
	for (const path of paths) publish(producer, Path.from(path));
	return producer;
}

function broadcast(name: string, paths: string[] = [name]): { source: Broadcast; owner: Origin.Producer } {
	const owner = origin(paths);
	const source = new Broadcast({
		origin: owner.consume(),
		name: Path.from(name),
		enabled: true,
		follow: false,
		catalogFormat: "manual",
	});
	return { source, owner };
}

// Answer every request `claim` receives with a new exact broadcast, returning the answers.
function serve(claim: Origin.Claim): Moq.Broadcast.Producer[] {
	const answers: Moq.Broadcast.Producer[] = [];
	void (async () => {
		for await (const request of claim.requested()) answers.push(request.route().broadcast);
	})();
	return answers;
}

function withoutWarnings<T>(fn: () => T): T {
	const warn = console.warn;
	console.warn = () => {};
	try {
		return fn();
	} finally {
		console.warn = warn;
	}
}

const videoRenditions = (source: Broadcast): string[] =>
	Object.keys(source.out.catalog.peek()?.video?.renditions ?? {}).sort();

const video = (codec: string, broadcast?: string): Catalog.VideoConfig =>
	({ codec, container: { kind: "legacy" }, broadcast }) as Catalog.VideoConfig;

describe("unsupported catalog", () => {
	for (const catalogFormat of ["manual", "hang"] as const) {
		it(`tracks when every ${catalogFormat} catalog entry needs a newer draft`, async () => {
			onTestFinished(new Manual().install().close);
			const owner = new Origin.Producer();
			const name = Path.from("room/live.hang");
			const track = defined(publish(owner, name).createTrack(Catalog.TRACK));
			const producer = new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false });
			const source = new Broadcast({ origin: owner, name, catalogFormat });
			const warning = spyOn(console, "warn").mockImplementation(() => {});
			const update = async (catalog: Catalog.Root) => {
				const applied = source.out.catalog.changed();
				if (catalogFormat === "manual") source.catalog.set(catalog);
				else producer.update(catalog, key());
				await applied;
				expect(source.out.error.peek()).toBeUndefined();
				return source.out.status.peek();
			};
			const future = { ...video("vp8"), version: 6 };
			const skipped = { video: { renditions: { future } } };
			try {
				expect(await update(skipped)).toBe("unsupported");
				expect(videoRenditions(source)).toEqual([]);
				expect(warning).toHaveBeenCalledTimes(1);

				// A single readable entry in any section suffices, even before its broadcast is announced.
				const audio = Catalog.AudioConfigSchema.parse({
					codec: "opus",
					sampleRate: 48000,
					numberOfChannels: 2,
				});
				const text = Catalog.TextConfigSchema.parse({ format: "vtt" });
				const image = Catalog.ThumbnailConfigSchema.parse({ mime: "image/jpeg", width: 1, height: 1 });
				const other = { broadcast: Path.normalizeRelative("../other") };
				const partial: Catalog.Root[] = [
					{ video: { renditions: { future, local: video("vp8") } } },
					{ ...skipped, audio: { renditions: { audio } } },
					{ ...skipped, text: { renditions: { text } } },
					{ ...skipped, thumbnail: { renditions: { image } } },
					{ ...skipped, json: { tracks: { j: { mode: "snapshot", ...other } } } },
					{ ...skipped, binary: { tracks: { b: { mode: "snapshot" } } } },
					{ ...skipped, include: { other } },
				];
				for (const catalog of partial) {
					warning.mockClear();
					expect(await update(catalog)).toBe("live");
					expect(warning).toHaveBeenCalledWith(
						"catalog entries need moq-hang draft",
						6,
						"to read",
						name,
						expect.anything(),
					);
				}

				expect(await update(skipped)).toBe("unsupported");
				warning.mockClear();
				expect(await update({})).toBe("live");
				expect(warning).not.toHaveBeenCalled();
			} finally {
				source.close();
				producer.finish();
				owner.close();
				warning.mockRestore();
			}
		});
	}

	it("tracks skipped entries when replacing already parsed manual catalogs", async () => {
		onTestFinished(new Manual().install().close);
		const skipped = Catalog.RootSchema.parse({ include: { next: { version: Catalog.VERSION + 1 } } });
		const catalog = new Signal<Catalog.Root | undefined>(skipped);
		const source = new Broadcast({ origin: undefined, catalogFormat: "manual", catalog });
		try {
			await source.out.catalog.changed();
			expect(source.out.status.peek()).toBe("unsupported");
			catalog.set(Catalog.RootSchema.parse({ include: {} }), true);
			await yieldNow();
			expect(source.out.status.peek()).toBe("live");
			catalog.set(skipped, true);
			await yieldNow();
			expect(source.out.status.peek()).toBe("unsupported");
		} finally {
			source.close();
		}
	});

	it("reports an inline catalog needing a newer player and clears on replacement or disable", async () => {
		const logged = spyOn(console, "error").mockImplementation(() => {});
		const catalog = new Signal<Catalog.Root | undefined>({ version: Catalog.VERSION + 1 });
		const enabled = new Signal(true);
		const source = new Broadcast({ origin: undefined, catalogFormat: "manual", catalog, enabled });
		try {
			await waitFor(source.out.status, (value) => value === "unsupported");
			expect(source.out.status.peek()).toBe("unsupported");
			expect(source.out.catalog.peek()).toBeUndefined();
			expect(source.out.error.peek()).toBeUndefined();

			let changed = source.out.status.changed();
			catalog.set({});
			await changed;
			expect(source.out.status.peek()).toBe("live");

			changed = source.out.status.changed();
			const cleared = source.out.catalog.changed();
			catalog.set({ version: Catalog.VERSION + 1 });
			await changed;
			await cleared;
			expect(source.out.status.peek()).toBe("unsupported");
			expect(source.out.catalog.peek()).toBeUndefined();

			changed = source.out.status.changed();
			enabled.set(false);
			await changed;
			expect(source.out.status.peek()).toBe("offline");
		} finally {
			source.close();
			logged.mockRestore();
		}
	});

	for (const compress of [false, true]) {
		it(`reports a fetched catalog (compress=${compress}) needing a newer player and clears stale media`, async () => {
			onTestFinished(new Manual().install().close);
			const logged = spyOn(console, "error").mockImplementation(() => {});
			const owner = new Origin.Producer();
			const name = Path.from("room/live.hang");
			const published = publish(owner, name);
			const track = defined(published.createTrack(Catalog.TRACK, { compression: compress ? "deflate" : "none" }));
			const producer = new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false });
			const enabled = new Signal(true);
			const source = new Broadcast({ origin: owner, name, catalogFormat: "hang", enabled });
			try {
				const ready = source.out.catalog.changed();
				producer.update({}, key());
				await ready;
				expect(source.out.status.peek()).toBe("live");

				const rejected = source.out.status.changed();
				const cleared = source.out.catalog.changed();
				producer.update({ version: Catalog.VERSION + 1 }, key());
				await rejected;
				await cleared;
				expect(source.out.status.peek()).toBe("unsupported");
				expect(source.out.catalog.peek()).toBeUndefined();
				expect(source.out.error.peek()).toBeUndefined();

				const disabled = source.out.status.changed();
				enabled.set(false);
				await disabled;
				expect(source.out.status.peek()).toBe("offline");
			} finally {
				source.close();
				producer.finish();
				owner.close();
				logged.mockRestore();
			}
		});
	}
});

it("discards a catalog that arrives as the broadcast is disabled", async () => {
	onTestFinished(new Manual().install().close);
	const name = Path.from("room/live.hang");
	const owner = origin([name]);
	const enabled = new Signal(true);
	const snapshot = Promise.withResolvers<Moq.Timed<Catalog.Root>>();
	const latest = spyOn(Json.Snapshot.Consumer.prototype, "latest").mockReturnValueOnce(snapshot.promise);
	const source = new Broadcast({ origin: owner, name, catalogFormat: "hang", enabled });
	try {
		await yieldNow();
		expect(latest).toHaveBeenCalledTimes(1);
		snapshot.resolve({ value: {}, at: key() });
		// Let the generator yield so its next() wins the race just before teardown.
		await snapshot.promise;
		enabled.set(false);
		await yieldNow();

		expect(source.out.catalog.peek()).toBeUndefined();
		expect(source.out.status.peek()).toBe("offline");
	} finally {
		source.close();
		owner.close();
		latest.mockRestore();
	}
});

// Regression: a finished catalog track dropped the catalog at once, so a publisher finishing its
// broadcast cut every viewer off before it drained the tail the broadcast still served. Once nothing
// is left to play it reads offline, though the broadcast still serves the tail to late subscribers.
// Without a `tail` to say so, as for a broadcast no player drives, it stays live until it closes.
for (const driven of [true, false]) {
	it(`keeps playing a finished catalog until the broadcast ends${driven ? ", and reads offline once the tail played" : " without a tail input"}`, async () => {
		onTestFinished(new Manual().install().close);
		const owner = new Origin.Producer();
		// A session that could announce the broadcast, so its absence reads offline.
		wireOf(owner).attach(true);
		const name = Path.from("room/live.hang");
		const published = publish(owner, name);
		const producer = new Json.Snapshot.Producer<Catalog.Root>({
			track: defined(published.createTrack(Catalog.TRACK)),
			deltas: false,
		});
		const tail = new Signal(true);
		const source = new Broadcast({
			origin: owner,
			name,
			catalogFormat: "hang",
			enabled: true,
			playout: driven ? { tail } : undefined,
		});
		try {
			const ready = source.out.catalog.changed();
			producer.update({ video: { renditions: { hd: video("avc1.640028") } } }, key());
			await ready;
			expect(source.out.status.peek()).toBe("live");

			// A live broadcast stays live whatever the tail says.
			tail.set(false);
			// Tail availability should leave a live broadcast live.
			await yieldNow();
			expect(source.out.status.peek()).toBe("live");
			tail.set(true);

			producer.finish();
			// A finished catalog should leave a playing tail and the last renditions intact.
			await yieldNow();
			expect(source.out.status.peek()).toBe("live");
			expect(videoRenditions(source)).toEqual(["hd"]);

			tail.set(false);
			if (driven) await waitFor(source.out.status, (value) => value === "offline");
			else {
				// Without a tail input, the catalog finish leaves playback live.
				await yieldNow();
			}
			expect(source.out.status.peek()).toBe(driven ? "offline" : "live");
			expect(videoRenditions(source)).toEqual(["hd"]);

			published.close();
			await waitFor(source.out.active, (value) => value === undefined);
			expect(source.out.status.peek()).toBe("offline");
			expect(source.out.catalog.peek()).toBeUndefined();
		} finally {
			source.close();
			owner.close();
		}
	});
}

// A catalog track that ends before its first snapshot has nothing to play, so it reads as offline.
it("reports a catalog that ends empty as offline", async () => {
	onTestFinished(new Manual().install().close);
	const owner = new Origin.Producer();
	wireOf(owner).attach(true);
	const name = Path.from("room/live.hang");
	const published = publish(owner, name);
	const producer = new Json.Snapshot.Producer<Catalog.Root>({
		track: defined(published.createTrack(Catalog.TRACK)),
		deltas: false,
	});
	const source = new Broadcast({ origin: owner, name });
	try {
		await waitFor(source.out.status, (value) => value === "loading");
		producer.finish();
		await waitFor(source.out.status, (value) => value === "offline");
		expect(source.out.status.peek()).toBe("offline");
		expect(source.out.catalog.peek()).toBeUndefined();
	} finally {
		published.close();
		source.close();
		owner.close();
	}
});

describe("failed catalog", () => {
	const escaping = {
		video: { renditions: { bad: video("avc1.42001f", "../../../x") } },
	} as Catalog.Root;

	it("reports a rejected inline catalog until it is replaced or disabled", async () => {
		const logged = spyOn(console, "error").mockImplementation(() => {});
		const catalog = new Signal<Catalog.Root | undefined>(escaping);
		const enabled = new Signal(true);
		const source = new Broadcast({ origin: undefined, catalogFormat: "manual", catalog, enabled });
		try {
			await waitFor(source.out.status, (value) => value === "error");
			expect(source.out.error.peek()).toBeInstanceOf(Catalog.EscapingBroadcast);
			catalog.set({});
			await waitFor(source.out.status, (value) => value === "live");
			expect(source.out.error.peek()).toBeUndefined();

			catalog.set(escaping);
			await waitFor(source.out.status, (value) => value === "error");
			enabled.set(false);
			await waitFor(source.out.status, (value) => value === "offline");
			expect(source.out.error.peek()).toBeUndefined();
		} finally {
			source.close();
			logged.mockRestore();
		}
	});

	// A fetched catalog fails when a check refuses it, or when what the publisher wrote is no catalog.
	for (const format of ["hang", "msf"] as const) {
		it(`reports a rejected ${format} catalog until its publisher leaves or it is disabled`, async () => {
			onTestFinished(new Manual().install().close);
			const logged = spyOn(console, "error").mockImplementation(() => {});
			const owner = new Origin.Producer();
			const name = Path.from(`room/live.${format}`);
			const reject = () => {
				const route = owner.route(name);
				if (format === "hang") {
					const track = defined(route.broadcast.createTrack(Catalog.TRACK));
					new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false }).update(escaping, key());
				} else {
					const track = defined(
						route.broadcast.createTrack("catalog", { timescale: Moq.Time.Timescale.MICRO }),
					);
					const payload = new TextEncoder().encode("not a catalog");
					track.appendGroup({ payload, timestamp: Moq.Time.Timestamp.fromMicros(0) }).finish();
				}
				return route;
			};
			const enabled = new Signal(true);
			const source = new Broadcast({ origin: owner, name, enabled });
			const failed = () => waitFor(source.out.status, (value) => value === "error");
			const cleared = async () => {
				await waitFor(source.out.status, (value) => value === "offline" || value === "connecting");
				expect(source.out.error.peek()).toBeUndefined();
				expect(source.catalogError.peek()).toBeUndefined();
			};
			try {
				const route = reject();
				await failed();
				expect(source.out.error.peek()).toBeInstanceOf(Error);
				expect(source.out.catalog.peek()).toBeUndefined();
				route.close();
				await cleared();

				// Another publisher is read afresh.
				reject();
				await failed();
				enabled.set(false);
				await waitFor(source.out.status, (value) => value === "offline");
				await cleared();
			} finally {
				source.close();
				owner.close();
				logged.mockRestore();
			}
		});
	}

	it("reads a catalog its publisher reset as gone rather than failed", async () => {
		onTestFinished(new Manual().install().close);
		const owner = new Origin.Producer();
		const name = Path.from("room/live.hang");
		const track = defined(publish(owner, name).createTrack(Catalog.TRACK));
		const producer = new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false });
		const source = new Broadcast({ origin: owner, name });
		try {
			producer.update({}, key());
			await waitFor(source.out.status, (value) => value === "live");
			hooks.abortTrack(track, new Moq.Errors.Stream(Moq.StreamCode.Internal));
			await waitFor(source.out.status, (value) => value !== "live");
			expect(source.out.status.peek()).not.toBe("error");
			expect(source.out.error.peek()).toBeUndefined();
		} finally {
			source.close();
			owner.close();
		}
	});
});

describe("relativeBroadcast", () => {
	it("resolves a legal reference against the origin", () => {
		const { source, owner } = broadcast("a/b", ["a/b", "a/source", "a/sub"]);
		const effect = new Effect();
		try {
			expect(source.relativeBroadcast(effect, Path.normalizeRelative("./source"))).toBeDefined();
			expect(source.relativeBroadcast(effect, Path.normalizeRelative("sub"))).toBeDefined();
			// Nothing routes an unpublished sibling, so the reference stays pending.
			expect(source.relativeBroadcast(effect, Path.normalizeRelative("./missing"))).toBeUndefined();
		} finally {
			effect.close();
			source.close();
			owner.close();
		}
	});

	it("ignores a reference that escapes above the root", () => {
		const { source, owner } = broadcast("a/b", ["a/b", "x", ""]);
		const effect = new Effect();
		try {
			// Clamping would subscribe to an unrelated `x` instead of dropping the rendition;
			// `x` is published, so a defined result here would prove the clamp bug.
			withoutWarnings(() => {
				expect(source.relativeBroadcast(effect, Path.normalizeRelative("../../x"))).toBeUndefined();
				expect(source.relativeBroadcast(effect, Path.normalizeRelative("../.."))).toBeUndefined();
			});
			// Popping to exactly the root stops at it, and the root still names a broadcast.
			expect(source.relativeBroadcast(effect, Path.normalizeRelative(".."))).toBeDefined();
		} finally {
			effect.close();
			source.close();
			owner.close();
		}
	});

	const rendition = (broadcast?: string): Catalog.VideoConfig =>
		({ codec: "avc1.42001f", container: { kind: "legacy" }, broadcast }) as Catalog.VideoConfig;

	const manualCatalog = (catalog: Catalog.Root) => {
		const owner = origin(["a/b"]);
		const source = new Broadcast({
			origin: owner,
			name: Path.from("a/b"),
			enabled: true,
			follow: false,
			catalogFormat: "manual",
			catalog,
		});
		return { source, owner };
	};

	const manual = (renditions: Record<string, Catalog.VideoConfig>) =>
		manualCatalog({ video: { renditions } } as Catalog.Root);

	// The error a manual catalog was rejected with, after checking nothing was published.
	const rejection = async (catalog: Catalog.Root): Promise<unknown> => {
		const { source, owner } = manualCatalog(catalog);
		const error = console.error;
		let logged: unknown;
		console.error = (...args: unknown[]) => {
			logged = args.at(-1);
		};
		try {
			await waitFor(
				() => logged,
				(value) => value !== undefined,
			);
			expect(source.out.catalog.peek()).toBeUndefined();
			const unsupported = logged instanceof Catalog.UnsupportedVersion;
			await waitFor(source.out.status, (value) => value === (unsupported ? "unsupported" : "error"));
			expect(source.out.error.peek()).toBe(unsupported ? undefined : (logged as Error));
			return logged;
		} finally {
			console.error = error;
			source.close();
			owner.close();
		}
	};

	it("rejects a catalog carrying an escaping rendition", async () => {
		// The whole catalog goes, not just the offending rendition: the root is this
		// consumer's authorized subtree, so the reference names content it cannot reach,
		// and serving the rest would hide a publisher bug behind a track that never fills.
		const catalog = {
			video: { renditions: { good: rendition(), sibling: rendition("./source"), bad: rendition("../../x") } },
		} as Catalog.Root;
		expect(await rejection(catalog)).toBeInstanceOf(Catalog.EscapingBroadcast);
	});

	it("rejects a catalog needing a newer reader or with a malformed version", async () => {
		// A manual catalog goes through the same schema as a fetched one.
		const catalog = (version: unknown) =>
			({ version, video: { renditions: { good: rendition() } } }) as unknown as Catalog.Root;
		expect(await rejection(catalog(Catalog.VERSION + 1))).toBeInstanceOf(Catalog.UnsupportedVersion);
		for (const malformed of [-1, Number.NaN, 4.5, "4"]) {
			const err = await rejection(catalog(malformed));
			expect(err).toBeInstanceOf(Error);
			expect(err).not.toBeInstanceOf(Catalog.UnsupportedVersion);
		}
	});

	it("rejects a catalog whose text or data track escapes the root", async () => {
		// The shared hang check runs here too, so every section it covers rejects the catalog.
		const broadcast = Path.normalizeRelative("../../x");
		for (const section of ["text", "json", "binary"] as const) {
			const key = section === "text" ? "renditions" : "tracks";
			// Otherwise valid, so the schema passes it and the reference check is what refuses it.
			const entry =
				section === "text"
					? { broadcast, format: "vtt", container: { kind: "legacy" } }
					: { broadcast, mode: "stream" };
			const catalog = {
				video: { renditions: { good: rendition() } },
				[section]: { [key]: { entry } },
			} as Catalog.Root;
			expect(await rejection(catalog)).toBeInstanceOf(Catalog.EscapingBroadcast);
		}
	});

	it("accepts a catalog whose references stay within the root", async () => {
		const { source, owner } = manual({
			good: rendition(),
			sibling: rendition("./source"),
			root: rendition(".."),
		});

		try {
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "good,root,sibling",
			);
			const renditions = source.out.catalog.peek()?.video?.renditions ?? {};
			expect(Object.keys(renditions).sort()).toEqual(["good", "root", "sibling"]);
		} finally {
			source.close();
			owner.close();
		}
	});

	it("follows a replaced sibling", async () => {
		const owner = new Origin.Producer();
		const main = publish(owner, Path.from("a/b"));
		const [oldIdentity, newIdentity] = [Moq.Identity.random(), Moq.Identity.random()];
		const oldRoute = owner.route(Path.from("a/source"), { identity: { id: oldIdentity, epoch: 0n } });
		const old = oldRoute.broadcast;
		const source = new Broadcast({
			origin: owner,
			name: Path.from("a/b"),
			enabled: true,
			catalogFormat: "manual",
		});
		const effect = new Effect();
		const rel = Path.normalizeRelative("./source");
		let following: Moq.Broadcast.Consumer | undefined;
		effect.run((nested) => {
			following = source.relativeBroadcast(nested, rel);
		});
		try {
			await waitFor(
				() => following,
				(value) => value?.identity === oldIdentity,
			);
			expect(following?.identity).toBe(oldIdentity);

			// The announcement is the online signal: the reference follows the restart.
			const replacementRoute = owner.route(Path.from("a/source"), { identity: { id: newIdentity, epoch: 0n } });
			const replacement = replacementRoute.broadcast;
			await waitFor(
				() => following,
				(value) => value?.identity === newIdentity,
			);
			expect(following?.identity).toBe(newIdentity);
			replacement.close();
		} finally {
			effect.close();
			source.close();
			old.close();
			main.close();
			owner.close();
		}
	});

	it("uses the catalog's own broadcast when the reference is absent, empty, or self", async () => {
		const { source, owner } = broadcast("a/b");
		const effect = new Effect();
		try {
			await waitFor(source.out.active, (value) => value !== undefined);
			const own = source.out.active.peek();
			expect(own).toBeDefined();
			expect(source.relativeBroadcast(effect, undefined)).toBe(own);
			expect(source.relativeBroadcast(effect, Path.normalizeRelative(""))).toBe(own);
			expect(source.relativeBroadcast(effect, Path.normalizeRelative("./b"))).toBe(own);
		} finally {
			effect.close();
			source.close();
			owner.close();
		}
	});
});

describe("blind resolution", () => {
	it("holds a resolved request steady instead of flapping", async () => {
		// follow: false with nothing routed stands a request; when a session answers, the
		// effect that read `request.active` reruns. That rerun must re-acquire the same
		// answer, not close the request and re-dial forever.
		const owner = new Origin.Producer();
		const source = new Broadcast({
			origin: owner,
			name: Path.from("blind.hang"),
			enabled: true,
			follow: false,
			catalogFormat: "manual",
		});

		// Stand in for a claim answering the request.
		const route = owner.claim(Path.from("blind.hang"));
		const requests = route.requested();
		const next = await requests.next();
		if (!next.value) throw new Error("expected a request");
		const upstream = next.value.route().broadcast;

		await waitFor(source.out.active, (value) => value !== undefined);
		const active = source.out.active.peek();
		expect(active).toBeDefined();

		// A later host task would see a request withdrawn by a flap.
		await yieldNow();
		expect(source.out.active.peek()).toBe(active);
		expect(upstream.closed.peek()).toBeUndefined();

		source.close();
		upstream.close();
		route.close();
		owner.close();
	});
});

it("a blind broadcast does not follow another publisher identity", async () => {
	const owner = new Origin.Producer();
	const name = Path.from("blind.hang");
	const first = publish(owner, name);
	const source = new Broadcast({ origin: owner, name, follow: false, catalogFormat: "manual" });
	await waitFor(source.out.active, (value) => value !== undefined);
	const second = publish(owner, name);
	await waitFor(source.out.active, (value) => value === undefined);
	expect(source.out.active.peek()).toBeUndefined();
	expect(source.out.error.peek()).toBeUndefined();
	source.close();
	first.close();
	second.close();
	owner.close();
});

describe("restart", () => {
	it("follows a republish through its follower", async () => {
		const owner = new Origin.Producer();
		const name = Path.from("live.hang");
		const first = publish(owner, name);
		const source = new Broadcast({ origin: owner, name, enabled: true, follow: true, catalogFormat: "manual" });
		await waitFor(source.out.active, (value) => value !== undefined);
		const old = source.out.active.peek();
		expect(old).toBeDefined();

		// A republish replaces the old identity, which ends the request on it; the restart
		// announcement is what requests the new one.
		const second = publish(owner, name);
		await waitFor(source.out.active, (value) => value !== undefined && value !== old);
		const restarted = source.out.active.peek();
		expect(restarted).toBeDefined();
		expect(restarted).not.toBe(old);
		expect(source.out.error.peek()).toBeUndefined();

		// The publisher goes offline: offline, not an error, until it is announced again.
		second.close();
		first.close();
		await waitFor(source.out.active, (value) => value === undefined);
		expect(source.out.active.peek()).toBeUndefined();
		expect(source.out.error.peek()).toBeUndefined();

		const third = publish(owner, name);
		await waitFor(source.out.active, (value) => value !== undefined && value !== restarted);
		const resumed = source.out.active.peek();
		expect(resumed).toBeDefined();
		expect(resumed).not.toBe(restarted);

		third.close();
		source.close();
		owner.close();
	});

	it("opens no request after teardown races a start", async () => {
		const owner = new Origin.Producer();
		const name = Path.from("live.hang");
		const published = publish(owner, name);

		// Count every request the player opens and closes.
		let open = 0;
		const follow = owner.follow.bind(owner);
		owner.follow = (path, options) => {
			const opened = follow(path, options);
			open += 1;
			const close = opened.close.bind(opened);
			let closed = false;
			opened.close = () => {
				if (!closed) open -= 1;
				closed = true;
				close();
			};
			return opened;
		};

		// The initial start settles just before teardown, so its continuation runs after it.
		const source = new Broadcast({ origin: owner, name, enabled: true, follow: true, catalogFormat: "manual" });
		queueMicrotask(() => queueMicrotask(() => source.close()));
		// Give the queued teardown and any attempted request time to run before checking that none opened.
		await yieldNow();
		expect(open).toBe(0);

		published.close();
		owner.close();
	});

	it("moves to a more specific announcement of another identity", async () => {
		const owner = new Origin.Producer();
		const name = Path.from("pool/job.hang");
		const pool = owner.claim(Path.from("pool"));
		const answers = serve(pool);
		const source = new Broadcast({ origin: owner, name, enabled: true, follow: true, catalogFormat: "manual" });
		await waitFor(source.out.active, (value) => value !== undefined);
		const old = source.out.active.peek();
		expect(old).toBeDefined();

		// A newer publisher announces the path, which now serves the name: a restart.
		const exactRoute = owner.route(name);
		const exact = exactRoute.broadcast;
		await waitFor(source.out.active, (value) => value !== undefined && value !== old);
		const moved = source.out.active.peek();
		expect(moved).toBeDefined();
		expect(moved).not.toBe(old);

		// The pool going leaves playback on the newer publisher.
		pool.close();
		// Closing the previous publisher should leave the replacement active.
		await yieldNow();
		expect(source.out.active.peek()).toBe(moved);
		expect(source.out.error.peek()).toBeUndefined();

		exact.close();
		for (const answer of answers) answer.close();
		source.close();
		owner.close();
	});

	it("plays a claim's job on the job's own identity", async () => {
		const owner = new Origin.Producer();
		const name = Path.from("pool/job.hang");
		const pool = owner.claim(Path.from("pool"));
		const answers = serve(pool);
		const source = new Broadcast({ origin: owner, name, enabled: true, follow: true, catalogFormat: "manual" });
		const handed: unknown[] = [];
		const stop = source.out.active.subscribe((active) => {
			if (active) handed.push(active);
		});
		await waitFor(source.out.active, (value) => value !== undefined);
		const active = source.out.active.peek();
		expect(active).toBeDefined();
		expect(active?.identity).not.toBe(pool.identity);

		// Check the claim does not hand the player another identity on a later turn.
		await yieldNow();
		expect(handed).toEqual([active]);
		expect(source.out.error.peek()).toBeUndefined();

		stop();
		for (const answer of answers) answer.close();
		pool.close();
		source.close();
		owner.close();
	});

	it("resumes on a covering prefix after a gap", async () => {
		const owner = new Origin.Producer();
		const name = Path.from("pool/job.hang");
		const exactRoute = owner.route(name);
		const exact = exactRoute.broadcast;
		const source = new Broadcast({ origin: owner, name, enabled: true, follow: true, catalogFormat: "manual" });
		await waitFor(source.out.active, (value) => value !== undefined);
		const old = source.out.active.peek();
		expect(old).toBeDefined();

		// The exact route goes, which ends the request on it, and a prefix answers before the table
		// is read again. The player still has to ask again.
		exact.close();
		const pool = owner.claim(Path.from("pool"));
		const answers = serve(pool);
		await waitFor(source.out.active, (value) => value !== undefined && value !== old);
		const resumed = source.out.active.peek();
		expect(resumed).toBeDefined();
		expect(resumed).not.toBe(old);
		expect(source.out.error.peek()).toBeUndefined();

		for (const answer of answers) answer.close();
		pool.close();
		source.close();
		owner.close();
	});

	it("falls back to a covering prefix when the exact route ends", async () => {
		const owner = new Origin.Producer();
		const name = Path.from("pool/job.hang");
		const pool = owner.claim(Path.from("pool"));
		const answers = serve(pool);
		const exact = publish(owner, name);
		const source = new Broadcast({ origin: owner, name, enabled: true, follow: true, catalogFormat: "manual" });
		await waitFor(source.out.active, (value) => value !== undefined);
		const old = source.out.active.peek();
		expect(old).toBeDefined();

		// The exact route goes while the prefix still covers the name: a restart onto the prefix.
		exact.close();
		await waitFor(source.out.active, (value) => value !== undefined && value !== old);
		const fallback = source.out.active.peek();
		expect(fallback).toBeDefined();
		expect(fallback).not.toBe(old);
		expect(source.out.error.peek()).toBeUndefined();

		// Nothing covers the name any more: offline, not an error.
		pool.close();
		for (const answer of answers) answer.close();
		await waitFor(source.out.active, (value) => value === undefined);
		expect(source.out.active.peek()).toBeUndefined();
		expect(source.out.error.peek()).toBeUndefined();

		source.close();
		owner.close();
	});
});

describe("refusal", () => {
	it("reports an unroutable refusal of a restarted publisher", async () => {
		const owner = new Origin.Producer();
		const name = Path.from("room/live.hang");
		const first = owner.claim(Path.from("room"));
		const answers = serve(first);
		const source = new Broadcast({ origin: owner, name, enabled: true, follow: true, catalogFormat: "manual" });
		await waitFor(source.out.active, (value) => value !== undefined);
		expect(source.out.active.peek()).toBeDefined();

		// The publisher restarts, and refuses with the same code an ended identity reports.
		first.close();
		for (const answer of answers) answer.close();
		const second = owner.claim(Path.from("room"));
		const refused = await second.requested().next();
		refused.value?.reject(new Moq.Errors.Stream(Moq.StreamCode.Unroutable, { message: "refused" }));
		await waitFor(source.out.status, (value) => value === "error");
		expect(source.out.error.peek()?.message).toBe("refused");
		expect(source.out.status.peek()).toBe("error");

		second.close();
		source.close();
		owner.close();
	});

	it("refuses a name outside the origin's scope", async () => {
		const owner = new Origin.Producer();
		const scoped = owner.scope(Path.empty(), Path.Prefixes.parse(["room"]));
		const source = new Broadcast({
			origin: scoped,
			name: Path.from("lobby/live.hang"),
			enabled: true,
			follow: true,
			catalogFormat: "manual",
		});
		await waitFor(source.out.status, (value) => value === "error");

		expect(source.out.error.peek()?.message).toBe("path is outside the origin scope");
		expect(source.out.status.peek()).toBe("error");

		source.close();
		owner.close();
	});

	for (const follow of [true, false]) {
		it(`reports a refusal until a fresh request (follow: ${follow})`, async () => {
			const owner = new Origin.Producer();
			wireOf(owner).attach(true);
			const route = owner.claim(Path.from("room"));
			const requests = route.requested();
			const name = new Signal(Path.from("room/refused.hang"));
			const enabled = new Signal(true);
			const source = new Broadcast({ origin: owner, name, enabled, follow, catalogFormat: "hang" });

			const first = await requests.next();
			expect(first.value?.path).toBe(Path.from("room/refused.hang"));
			first.value?.reject(new Error("not allowed"));
			await waitFor(source.out.status, (value) => value === "error");

			expect(source.out.error.peek()?.message).toBe("not allowed");
			expect(source.out.active.peek()).toBeUndefined();
			expect(source.out.status.peek()).toBe("error");

			// Terminal: the handler that said no is never asked again.
			let again = requests.next();
			let asked = false;
			void again.then(() => {
				asked = true;
			});
			// An unrelated announcement should not restart the refused request.
			await yieldNow();
			expect(asked).toBe(false);
			expect(source.out.error.peek()?.message).toBe("not allowed");
			expect(source.out.status.peek()).toBe("error");

			// A new name is a fresh request: it clears the error and asks again.
			name.set(Path.from("room/other.hang"));
			const second = await again;
			expect(second.value?.path).toBe(Path.from("room/other.hang"));
			await waitFor(source.out.status, (value) => value === "offline");
			expect(source.out.error.peek()).toBeUndefined();
			expect(source.out.status.peek()).toBe("offline");

			second.value?.reject(new Error("still not allowed"));
			await waitFor(source.out.status, (value) => value === "error");
			expect(source.out.status.peek()).toBe("error");

			// So is re-enabling.
			again = requests.next();
			enabled.set(false);
			await waitFor(source.out.status, (value) => value === "offline");
			expect(source.out.error.peek()).toBeUndefined();
			expect(source.out.status.peek()).toBe("offline");
			enabled.set(true);
			const third = await again;
			expect(third.value?.path).toBe(Path.from("room/other.hang"));

			source.close();
			route.close();
			owner.close();
		});
	}
});

describe("cross-broadcast renditions", () => {
	it("isolates a refused rendition from playable media", async () => {
		onTestFinished(new Manual().install().close);
		using _support = stubSupport({ video: () => true });
		const owner = new Origin.Producer();
		const scoped = owner.scope(Path.empty(), Path.Prefixes.parse(["room"]));
		const origin = new Signal<Moq.Origin.Reader>(scoped);
		const name = Path.from("room/main.hang");
		const local = defined(publish(scoped, name).createTrack("local", { timescale: Moq.Time.Timescale.MILLI }));
		local.writeFrame({
			payload: new TextEncoder().encode("frame"),
			timestamp: Moq.Time.Timestamp.fromInstant(Moq.Clock.now()),
		});
		const source = new Broadcast({
			origin,
			name,
			follow: false,
			catalogFormat: "manual",
			catalog: { video: { renditions: { local: video("vp8"), outside: video("vp8", "../outside") } } },
		});
		const effect = new Effect();
		const selection = new VideoSource({ broadcast: source, target: { name: "outside" } });
		const warning = spyOn(console, "warn").mockImplementation(() => {});
		try {
			const media = new Signal<Moq.Broadcast.Consumer | undefined>(undefined);
			effect.run((run) => {
				const config = run.get(selection.out.config);
				if (config) run.set(media, source.relativeBroadcast(run, config.broadcast), undefined);
			});
			const active = defined(await waitFor(source.out.active, (value) => value !== undefined));
			await waitFor(selection.out.track, (value) => value === "local");
			expect(videoRenditions(source)).toEqual(["local"]);
			expect(warning).toHaveBeenCalledWith(
				"broadcast reference refused",
				Path.from("outside"),
				expect.any(Error),
			);

			const playable = defined(await waitFor(media, (value) => value !== undefined));
			const track = playable.track("local").subscribe().ordered();
			try {
				expect(await track.readFrame().then((frame) => frame && new TextDecoder().decode(frame.payload))).toBe(
					"frame",
				);
				expect(source.out.active.peek()).toBe(active);
				expect(source.out.error.peek()).toBeUndefined();
				expect(source.out.status.peek()).toBe("live");
			} finally {
				track.close();
			}

			expect(warning).toHaveBeenCalledTimes(1);
			publish(owner, Path.from("outside"));
			origin.set(owner);
			await waitFor(selection.out.track, (value) => value === "outside");
			expect(videoRenditions(source)).toEqual(["local", "outside"]);
		} finally {
			warning.mockRestore();
			effect.close();
			selection.close();
			source.close();
			owner.close();
		}
	});

	it("hides a rendition until its broadcast is announced", async () => {
		// A transcoder under `public/` referencing a source under `private/`: a viewer scoped to
		// `public/` is never told the source exists, and selecting it would render nothing.
		const owner = new Origin.Producer();
		const source = new Broadcast({
			origin: owner,
			name: Path.from("public/transcode.hang"),
			enabled: true,
			catalogFormat: "manual",
			catalog: {
				video: {
					renditions: {
						local: video("avc1.64001e"),
						remote: video("avc1.640028", "../private/source"),
					},
				},
				thumbnail: {
					renditions: {
						preview: {
							mime: "image/jpeg",
							width: Catalog.u53(320),
							height: Catalog.u53(180),
							broadcast: Path.normalizeRelative("../private/source"),
						},
					},
				},
			} as Catalog.Root,
		});

		try {
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "local",
			);
			expect(videoRenditions(source)).toEqual(["local"]);
			expect(source.out.catalog.peek()?.thumbnail?.renditions).toEqual({});

			// The source is announced, so it becomes usable without a new catalog.
			const published = publish(owner, Path.from("private/source"));
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "local,remote",
			);
			expect(videoRenditions(source)).toEqual(["local", "remote"]);
			expect(source.out.catalog.peek()?.thumbnail?.renditions.preview).toBeDefined();

			// ...and withdrawn again when it goes away.
			published.close();
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "local",
			);
			expect(videoRenditions(source)).toEqual(["local"]);
			expect(source.out.catalog.peek()?.thumbnail?.renditions).toEqual({});
		} finally {
			source.close();
			owner.close();
		}
	});

	it("refuses a catalog naming a reference that resolves past the path limits", async () => {
		// A sibling past the wire's byte limit can never be named, so the catalog is refused as
		// Rust's `try_resolve` refuses it.
		const owner = new Origin.Producer();
		const source = new Broadcast({
			origin: owner,
			name: Path.from("public/transcode.hang"),
			enabled: true,
			catalogFormat: "manual",
			catalog: {
				video: {
					renditions: {
						local: video("avc1.64001e"),
						remote: video("avc1.640028", `../${"x".repeat(4097)}`),
					},
				},
			} as Catalog.Root,
		});

		try {
			await waitFor(source.out.status, (value) => value === "error");
			expect(videoRenditions(source)).toEqual([]);
		} finally {
			source.close();
			owner.close();
		}
	});

	it("watches each resolved reference and never the root", async () => {
		const owner = new Origin.Producer();
		const scopes: string[] = [];
		const announced = owner.announced.bind(owner);
		owner.announced = (prefix, options) => {
			scopes.push(prefix ?? "");
			return announced(prefix, options);
		};
		const source = new Broadcast({
			origin: owner,
			name: Path.from("a/b/main.hang"),
			enabled: true,
			catalogFormat: "manual",
			catalog: {
				video: { renditions: { remote: video("avc1.640028", "../x") } },
			} as Catalog.Root,
		});

		try {
			await waitFor(
				() => scopes.length > 0,
				(value) => value,
			);
			// `../x` from `a/b/main.hang` is `a/x`: watched exactly, so the origin's session asks
			// its relay about that broadcast alone rather than everything the token allows.
			expect(scopes).toEqual(["a/x"]);
			expect(videoRenditions(source)).toEqual([]);

			publish(owner, Path.from("a/x"));
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "remote",
			);
			expect(videoRenditions(source)).toEqual(["remote"]);
			expect(scopes).toEqual(["a/x"]);
		} finally {
			source.close();
			owner.close();
		}
	});

	it("follows a republished rendition broadcast through its announcement", async () => {
		const owner = new Origin.Producer();
		const source = new Broadcast({
			origin: owner,
			name: Path.from("public/transcode.hang"),
			enabled: true,
			catalogFormat: "manual",
		});
		const rel = Path.normalizeRelative("../private/source");
		const resolved: (Moq.Broadcast.Consumer | undefined)[] = [];
		const effect = new Effect();
		effect.run((nested) => {
			resolved.push(source.relativeBroadcast(nested, rel));
		});

		try {
			const first = publish(owner, Path.from("private/source"));
			await waitFor(
				() => resolved.at(-1),
				(value) => value !== undefined,
			);
			const old = resolved.at(-1);
			expect(old).toBeDefined();

			// The republish ends the request on the old identity; its restart requests the new one.
			publish(owner, Path.from("private/source"));
			await waitFor(
				() => resolved.at(-1),
				(value) => value !== undefined && value !== old,
			);
			const restarted = resolved.at(-1);
			expect(restarted).toBeDefined();
			expect(restarted).not.toBe(old);
			first.close();
		} finally {
			effect.close();
			source.close();
			owner.close();
		}
	});

	it("follows a rendition broadcast that ends and starts again in one tick", async () => {
		const owner = new Origin.Producer();
		const source = new Broadcast({
			origin: owner,
			name: Path.from("public/transcode.hang"),
			enabled: true,
			catalogFormat: "manual",
		});
		const rel = Path.normalizeRelative("../private/source");
		const resolved: (Moq.Broadcast.Consumer | undefined)[] = [];
		const effect = new Effect();
		effect.run((nested) => {
			resolved.push(source.relativeBroadcast(nested, rel));
		});

		try {
			const first = publish(owner, Path.from("private/source"));
			await waitFor(
				() => resolved.at(-1),
				(value) => value !== undefined,
			);
			const old = resolved.at(-1);
			expect(old).toBeDefined();

			// An end then a start, delivered back to back: a new identity all the same.
			first.close();
			const second = publish(owner, Path.from("private/source"));
			await waitFor(
				() => resolved.at(-1),
				(value) => value !== undefined && value !== old,
			);
			const restarted = resolved.at(-1);
			expect(restarted).toBeDefined();
			expect(restarted).not.toBe(old);
			second.close();
		} finally {
			effect.close();
			source.close();
			owner.close();
		}
	});

	it("hides a data track until its broadcast is announced", async () => {
		const owner = new Origin.Producer();
		const source = new Broadcast({
			origin: owner,
			name: Path.from("public/transcode.hang"),
			enabled: true,
			catalogFormat: "manual",
			catalog: {
				json: {
					tracks: {
						local: { mode: "snapshot" },
						remote: { mode: "snapshot", broadcast: Path.normalizeRelative("../private/source") },
					},
				},
				binary: {
					tracks: {
						blob: { mode: "snapshot", broadcast: Path.normalizeRelative("../private/source") },
					},
				},
			} as Catalog.Root,
		});
		const tracks = (section: "json" | "binary"): string[] =>
			Object.keys(source.out.catalog.peek()?.[section]?.tracks ?? {}).sort();

		try {
			await waitFor(source.out.catalog, (value) => Object.hasOwn(value?.json?.tracks ?? {}, "local"));
			expect(tracks("json")).toEqual(["local"]);
			expect(tracks("binary")).toEqual([]);

			const published = publish(owner, Path.from("private/source"));
			await waitFor(source.out.catalog, (value) => Object.hasOwn(value?.binary?.tracks ?? {}, "blob"));
			expect(tracks("json")).toEqual(["local", "remote"]);
			expect(tracks("binary")).toEqual(["blob"]);

			published.close();
			await waitFor(source.out.catalog, (value) => !Object.hasOwn(value?.json?.tracks ?? {}, "remote"));
			expect(tracks("json")).toEqual(["local"]);
			expect(tracks("binary")).toEqual([]);
		} finally {
			source.close();
			owner.close();
		}
	});
});

// A derived rendition produced only on demand by a service that claims a covering prefix (a
// wildcard) instead of announcing each path. Nothing announces the rendition until something
// subscribes to it, so the player must list it from the claim alone. The rendition is a sibling:
// one beneath its source is already covered by the source's own announcement. The service prefix
// is hidden, as a deployment keeps it out of listings, so the claim is only seen by opting in.
describe("wildcard renditions", () => {
	const name = Path.from("live/foo.hang");
	const derived = Path.from(".pro/transcode/foo.hang");
	const rel = Path.normalizeRelative("../.pro/transcode/foo.hang");

	const watch = (owner: Origin.Producer) =>
		new Broadcast({
			origin: owner,
			name,
			enabled: true,
			catalogFormat: "manual",
			catalog: {
				video: {
					renditions: {
						source: video("avc1.64001e"),
						transcode: video("avc1.640028", rel),
					},
				},
			} as Catalog.Root,
		});

	it("lists and demands a rendition only a wildcard covers", async () => {
		onTestFinished(new Manual().install().close);
		const owner = new Origin.Producer();
		const main = publish(owner, name);
		const source = watch(owner);
		const effect = new Effect();

		try {
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "source",
			);
			expect(videoRenditions(source)).toEqual(["source"]);

			const worker = owner.claim(Path.from(".pro/transcode"));
			const requests = worker.requested();
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "source,transcode",
			);
			expect(videoRenditions(source)).toEqual(["source", "transcode"]);

			// Selecting the rendition is what asks the worker to start, before anything announces it.
			let active: Moq.Broadcast.Consumer | undefined;
			effect.run((nested) => {
				active = source.relativeBroadcast(nested, rel);
			});
			const { value: request } = await requests.next();
			expect(request?.path).toBe(derived);
			expect(active).toBeUndefined();

			if (!request) throw new Error("expected a request");
			const job = request.route({ hidden: true });
			job.broadcast.createTrack("video", { timescale: Moq.Time.Timescale.MILLI }).writeFrame({
				payload: new TextEncoder().encode("frame"),
				timestamp: Moq.Time.Timestamp.fromInstant(Moq.Clock.now()),
			});
			job.announce();
			const produced = job.broadcast;
			await waitFor(
				() => active,
				(value) => value !== undefined,
			);
			expect(active).toBeDefined();
			const track = active?.track("video").subscribe().ordered();
			expect(await track?.readFrame().then((frame) => frame && new TextDecoder().decode(frame.payload))).toBe(
				"frame",
			);
			track?.close();

			// The answer announcing the path it now serves leaves the rendition where it was.
			expect(videoRenditions(source)).toEqual(["source", "transcode"]);

			produced.close();
			worker.close();
		} finally {
			effect.close();
			source.close();
			main.close();
			owner.close();
		}
	});

	it("hides the rendition once the last covering wildcard is withdrawn", async () => {
		const owner = new Origin.Producer();
		const main = publish(owner, name);
		const source = watch(owner);

		try {
			// A catch-all (an archive) and a narrower pool both cover the derived path.
			const archive = owner.claim(Path.empty());
			const worker = owner.claim(Path.from(".pro/transcode"));
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "source,transcode",
			);
			expect(videoRenditions(source)).toEqual(["source", "transcode"]);

			worker.close();
			// Closing one covering claim should leave the rendition listed.
			await yieldNow();
			expect(videoRenditions(source)).toEqual(["source", "transcode"]);

			archive.close();
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "source",
			);
			expect(videoRenditions(source)).toEqual(["source"]);
		} finally {
			source.close();
			main.close();
			owner.close();
		}
	});
});

describe("manual catalog", () => {
	it("republishes a manual catalog mutated in place", async () => {
		const owner = new Origin.Producer();
		const catalog = new Signal<Catalog.Root | undefined>({
			video: { renditions: { one: video("avc1.64001e") } },
		} as Catalog.Root);
		const source = new Broadcast({ origin: owner, enabled: true, catalogFormat: "manual", catalog });

		try {
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "one",
			);
			expect(videoRenditions(source)).toEqual(["one"]);

			// The input is a signal the caller owns, so it can be updated in place.
			catalog.mutate((c) => {
				if (c?.video) c.video.renditions.two = video("avc1.640028");
			});
			await waitFor(
				source.out.catalog,
				(value) =>
					Object.keys(value?.video?.renditions ?? {})
						.sort()
						.join(",") === "one,two",
			);
			expect(videoRenditions(source)).toEqual(["one", "two"]);
		} finally {
			source.close();
			owner.close();
		}
	});
});

// The track hands over every catalog that landed, so the reader applies only the newest: the ones below
// it name renditions already replaced.
it("applies only the newest of the MSF catalogs that landed together", async () => {
	onTestFinished(new Manual().install().close);
	const owner = new Origin.Producer();
	const track = defined(
		publish(owner, Path.from("room/catalog.msf")).createTrack("catalog", {
			timescale: Moq.Time.Timescale.MILLI,
			maxAge: null,
		}),
	);
	let at = 0;
	const put = (name: string) =>
		track.writeFrame({
			payload: Msf.encode({ tracks: [{ name, packaging: "loc", role: "video", codec: "vp8" }] }),
			timestamp: Moq.Time.Timestamp.fromMillis(at++),
		});
	put("a");
	const source = new Broadcast({
		origin: owner,
		name: Path.from("room/catalog.msf"),
		enabled: true,
		follow: false,
	});
	const names = (catalog?: Catalog.Root) => Object.keys(catalog?.video?.renditions ?? {});
	const applied: string[][] = [];
	try {
		await waitFor(source.out.catalog, (catalog) => names(catalog)[0] === "a");
		onTestFinished(source.out.catalog.subscribe((catalog) => applied.push(names(catalog))));
		for (const name of ["b", "c", "d"]) put(name);
		await waitFor(source.out.catalog, (catalog) => names(catalog)[0] === "d");
		put("e");
		await waitFor(source.out.catalog, (catalog) => names(catalog)[0] === "e");
		expect(applied).toEqual([["d"], ["e"]]);
	} finally {
		source.close();
		owner.close();
	}
});

it("subscribes a cross-broadcast MSF rendition on its namespace", async () => {
	onTestFinished(new Manual().install().close);
	const owner = new Origin.Producer();
	const catalogBroadcast = publish(owner, Path.from("room/catalog.msf"));
	const referenced = publish(owner, Path.from("room/left"));
	defined(catalogBroadcast.createTrack("video")).writeFrame({
		payload: new Uint8Array([1]),
		timestamp: Moq.Time.Timestamp.unscaled(0n),
	});
	defined(referenced.createTrack("video")).writeFrame({
		payload: new Uint8Array([2]),
		timestamp: Moq.Time.Timestamp.unscaled(0n),
	});
	defined(catalogBroadcast.createTrack("catalog")).writeFrame({
		payload: Msf.encode({
			tracks: [
				{
					name: "video",
					namespace: "room/left",
					packaging: "loc",
					role: "video",
					codec: "vp8",
				},
			],
		}),
		timestamp: Moq.Time.Timestamp.unscaled(0n),
	});
	const source = new Broadcast({
		origin: owner,
		name: Path.from("room/catalog.msf"),
		enabled: true,
		follow: false,
	});
	const effect = new Effect();
	try {
		await waitFor(source.out.catalog, (value) => value?.video?.renditions.video !== undefined);
		const config = source.out.catalog.peek()?.video?.renditions.video;
		if (!config) throw new Error("MSF rendition missing");
		let active: Moq.Broadcast.Consumer | undefined;
		effect.run((inner) => {
			active = source.relativeBroadcast(inner, config.broadcast);
		});
		await waitFor(
			() => active,
			(value) => value !== undefined,
		);
		if (!active) throw new Error("referenced broadcast did not resolve");
		const track = active.track("video").subscribe();
		try {
			const frame = await track.ordered().readFrame();
			expect(frame?.payload).toEqual(new Uint8Array([2]));
		} finally {
			track.close();
		}
	} finally {
		effect.close();
		source.close();
		owner.close();
	}
});

describe("DVR history catalog", () => {
	it("loads immediately when a cached moq-lite-07 bounded read answers largest: unknown", async () => {
		const clock = manual();
		onTestFinished(() => clock[Symbol.dispose]());
		const relay = new Origin.Producer();
		const name = Path.from("room/archive.hang");
		const track = defined(
			publish(relay, name).createTrack(Catalog.TRACK, { timescale: Time.Timescale.MILLI, maxAge: null }),
		);
		const producer = new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false });
		producer.update({ video: { renditions: { hd: video("vp8") } } }, Time.Timestamp.fromMillis(0));
		// Mark the server's track as a detached cached copy whose bounded SUBSCRIBE_START answers
		// `largest: "unknown"`, without finishing the track.
		hooks.receiveTrack(track);
		hooks.cacheTrack(track);

		const clientOrigin = new Origin.Producer();
		const url = new URL("https://relay.example/room");
		const pair = createMockTransportPair(Lite.ALPN_07);
		const sessions = await Promise.all([
			connect({ url, transport: pair.client, consume: clientOrigin }),
			accept({ transport: pair.server, url, publish: relay.consume() }),
		]);
		const sync = new Sync({ mode: "dvr" });
		const source = new Broadcast({
			origin: clientOrigin,
			name,
			enabled: true,
			playout: { sync: new Signal(sync) },
		});
		try {
			await waitFor(source.out.status, (value) => value === "live");
			expect(videoRenditions(source)).toEqual(["hd"]);
			expect(source.atEdge.peek()).toBe(false);
		} finally {
			source.close();
			sync.close();
			for (const session of sessions) session.abort();
			pair.server.close();
			clientOrigin.close();
			producer.close();
			relay.close();
			await clock.advance(Duration.ZERO);
		}
	});

	it("loads immediately on open moq-transport DVR reads behind the live edge and tracks atEdge for unsupported snapshots", async () => {
		const clock = manual();
		onTestFinished(() => clock[Symbol.dispose]());
		const relay = new Origin.Producer();
		const name = Path.from("room/archive.hang");
		const track = defined(
			publish(relay, name).createTrack(Catalog.TRACK, { timescale: Time.Timescale.MILLI, maxAge: null }),
		);
		const producer = new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false });
		const future = { ...video("vp8"), version: 6 };
		const skipped = { video: { renditions: { future } } };
		// Two snapshots farther apart than the initial 1 s history window so a bounded read at 0
		// stays in moq-transport's FETCH-only `#runHistory` path without calling `hooks.answerEdge`.
		producer.update(skipped, Time.Timestamp.fromMillis(0));
		producer.update({ video: { renditions: { hd: video("vp8") } } }, Time.Timestamp.fromMillis(5000));

		const clientOrigin = new Origin.Producer();
		const url = new URL("https://relay.example/room");
		const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
		const sessions = await Promise.all([
			connect({ url, transport: pair.client, consume: clientOrigin }),
			accept({ transport: pair.server, url, publish: relay.consume() }),
		]);
		const warning = spyOn(console, "warn").mockImplementation(() => {});
		const sync = new Sync({ mode: "dvr" });
		const starved = new Signal(false);
		const source = new Broadcast({
			origin: clientOrigin,
			name,
			enabled: true,
			playout: { sync: new Signal(sync), starved },
		});
		try {
			// Bounded FETCH at 0 never resolves answered(), yet yields the unsupported snapshot at once
			// with atEdge === false because a later readable snapshot exists at 5 s.
			await waitFor(source.out.status, (value) => value === "unsupported");
			expect(source.atEdge.peek()).toBe(false);
			starved.set(true);
			await waitFor(source.out.status, (value) => value === "live");
			expect(videoRenditions(source)).toEqual(["hd"]);

			// When a later unsupported snapshot IS the live edge, seeking past it sets atEdge === true.
			producer.update(skipped, Time.Timestamp.fromMillis(8000));
			starved.set(false);
			sync.seek(Duration.secs(8));
			await waitFor(source.out.status, (value) => value === "unsupported");
			await waitFor(source.atEdge, (value) => value === true);
		} finally {
			source.close();
			sync.close();
			for (const session of sessions) session.abort();
			pair.server.close();
			clientOrigin.close();
			producer.close();
			relay.close();
			warning.mockRestore();
			await clock.advance(Duration.ZERO);
		}
	});

	it("does not return a stale cached group 0 on moq-transport without TRACK_STATUS", async () => {
		const clock = manual();
		onTestFinished(() => clock[Symbol.dispose]());
		const version = Ietf.Version.DRAFT_18;
		const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
		const session = new NativeSession(pair.server, version, true);
		const subscriber = new IetfSubscriber({ session });
		const consumed = subscriber.consume(Path.from("room/archive.hang"));
		const incoming = pair.client.incomingBidirectionalStreams.getReader();
		const nextStream = async () => {
			const res = await incoming.read();
			if (res.done) throw new Error("missing request stream");
			return new Stream({ ...res.value, version });
		};
		const warning = spyOn(console, "warn").mockImplementation(() => {});
		const future = { ...video("vp8"), version: 6 };
		const skippedPayload = new TextEncoder().encode(JSON.stringify({ video: { renditions: { future } } }));

		// Learn the track via FETCH_OK (largest: undefined) after TRACK_STATUS is refused, leaving
		// cached group 0 on a received history copy with no vouched live edge.
		const warm = consumed.track(Catalog.TRACK).fetchGroup(0n);
		const statusStream = await nextStream();
		expect(await statusStream.reader.u53()).toBe(TrackStatusRequest.id);
		await TrackStatusRequest.decode(statusStream.reader, version);
		const fetchStream = await nextStream();
		expect(await fetchStream.reader.u53()).toBe(Fetch.id);
		const fetchReq = await Fetch.decode(fetchStream.reader, version);
		await statusStream.writer.u53(RequestError.id);
		await new RequestError({ errorCode: 0x3, reasonPhrase: "no status" }).encode(statusStream.writer, version);
		await fetchStream.writer.u53(FetchOk.idFor(version));
		await new FetchOk({
			endOfTrack: false,
			endLocation: { group: 0n, object: 0n },
			largest: undefined,
			properties: { timescale: Time.Timescale.MILLI },
		}).encode(fetchStream.writer, version);
		const fetchBytes = await Writer.collect(version, async (writer) => {
			await writer.u62(fetchReq.requestId);
			await new FetchFrame({ payload: skippedPayload, priority: 0 }).encode(
				writer,
				{ group: 0n, object: 0, first: true, previousObject: undefined },
				version,
			);
		});
		const receiving = subscriber.handleFetch(new Reader(undefined, fetchBytes, version));
		const warmedGroup = await warm;
		// Keep a reader alive while Broadcast attaches so the fetched copy stays warm.
		const sync = new Sync({ mode: "dvr" });
		const source = new Broadcast({
			broadcast: consumed,
			enabled: true,
			playout: { sync: new Signal(sync) },
		});
		try {
			await waitFor(source.out.status, (value) => value === "unsupported");
			// Before SUBSCRIBE_OK answers with the true largest (5000), the probe must not read
			// cached group 0 and falsely mark atEdge = true.
			await clock.advance(Duration.millis(50));
			expect(source.atEdge.peek()).toBe(false);

			// Now answer the client's SUBSCRIBE with largest = 5000: atEdge must remain false.
			let subscribeStream: Stream | undefined;
			while (!subscribeStream) {
				const candidate = await nextStream();
				const msgType = await candidate.reader.u53();
				if (msgType === Subscribe.id) {
					await Subscribe.decode(candidate.reader, version);
					subscribeStream = candidate;
				} else if (msgType === Fetch.id) {
					await Fetch.decode(candidate.reader, version);
					await candidate.writer.u53(RequestError.id);
					await new RequestError({ errorCode: 0x3, reasonPhrase: "ignore extra fetch" }).encode(
						candidate.writer,
						version,
					);
				}
			}
			await subscribeStream.writer.u53(SubscribeOk.id);
			await new SubscribeOk({
				trackAlias: 1n,
				largest: { groupId: 5000n, objectId: 0n },
				properties: { timescale: Time.Timescale.MILLI },
			}).encode(subscribeStream.writer, version);
			await clock.advance(Duration.millis(50));
			expect(source.atEdge.peek()).toBe(false);
		} finally {
			source.close();
			sync.close();
			warmedGroup.close();
			await receiving.catch(() => {});
			incoming.releaseLock();
			consumed.close();
			session.close();
			pair.server.close();
			warning.mockRestore();
			await clock.advance(Duration.ZERO);
		}
	});

	it("closes the edge probe cleanly on abort without leaving groups or subscriptions open", async () => {
		const clock = manual();
		onTestFinished(() => clock[Symbol.dispose]());
		const warning = spyOn(console, "warn").mockImplementation(() => {});
		onTestFinished(() => warning.mockRestore());
		const future = { ...video("vp8"), version: 6 };
		const skipped = { video: { renditions: { future } } };

		// Part 1: an open newer group whose header arrived without frame 0 yet must never leave a
		// pending readFrame() or open Group.Consumer when the probe is aborted (e.g. by a newer
		// readable catalog snapshot arriving on the same track).
		let pendingReads = 0;
		const origReadFrame = Moq.Group.Consumer.prototype.readFrame;
		const readSpy = spyOn(Moq.Group.Consumer.prototype, "readFrame").mockImplementation(function (
			this: Moq.Group.Consumer,
		) {
			pendingReads++;
			return origReadFrame.call(this).finally(() => {
				pendingReads--;
			});
		});
		const broadcast = new Moq.Broadcast.Producer();
		const track = defined(broadcast.createTrack(Catalog.TRACK, { timescale: Time.Timescale.MILLI, maxAge: null }));
		const producer = new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false });
		producer.update(skipped, Time.Timestamp.fromMillis(0));
		producer.update({ video: { renditions: { hd: video("vp8") } } }, Time.Timestamp.fromMillis(2000));
		// Open group 5000 with no frame 0 yet (as a group stream header before frame 0 lands):
		// any group-reading probe would dequeue group 5000 and park in readFrame().
		const openGroup = hooks.receiveGroup(track, { start: 5000n, offset: 0 });
		const sync = new Sync({ mode: "dvr" });
		const source = new Broadcast({
			broadcast: broadcast.consume(),
			enabled: true,
			playout: { sync: new Signal(sync) },
		});
		try {
			await waitFor(source.out.status, (value) => value === "unsupported");
			await clock.advance(Duration.millis(50));
			expect(source.atEdge.peek()).toBe(false);
			// The answered() probe reads no group or frame, so an open newer group without frame 0
			// never parks in readFrame() or keeps demand open on group 5000.
			expect(pendingReads).toBe(0);
			expect(openGroup.demand().wanted.peek()).toBe(false);
			// Seek to the readable snapshot at 2 s (window [2000, 3000], below group 5000) and confirm
			// nothing remains open on group 5000.
			sync.seek(Duration.secs(2));
			await waitFor(source.out.status, (value) => value === "live");
			await clock.advance(Duration.millis(50));
			expect(pendingReads).toBe(0);
			expect(openGroup.demand().wanted.peek()).toBe(false);
		} finally {
			readSpy.mockRestore();
			source.close();
			sync.close();
			openGroup.finish();
			producer.close();
			broadcast.close();
		}

		// Part 2: aborting a pending answered() probe on a cached moq-lite-07 track (`largest: "unknown"`)
		// closes the live probe subscription and drops track demand completely.
		const name = Path.from("room/archive.hang");
		const relay = new Origin.Producer();
		const cachedTrack = defined(
			publish(relay, name).createTrack(Catalog.TRACK, { timescale: Time.Timescale.MILLI, maxAge: null }),
		);
		const cachedProducer = new Json.Snapshot.Producer<Catalog.Root>({ track: cachedTrack, deltas: false });
		cachedProducer.update(skipped, Time.Timestamp.fromMillis(0));
		hooks.receiveTrack(cachedTrack);
		hooks.cacheTrack(cachedTrack);

		const clientOrigin = new Origin.Producer();
		const url = new URL("https://relay.example/room");
		const pair = createMockTransportPair(Lite.ALPN_07);
		const sessions = await Promise.all([
			connect({ url, transport: pair.client, consume: clientOrigin }),
			accept({ transport: pair.server, url, publish: relay.consume() }),
		]);
		const sync2 = new Sync({ mode: "dvr" });
		const source2 = new Broadcast({
			origin: clientOrigin,
			name,
			enabled: true,
			playout: { sync: new Signal(sync2) },
		});
		try {
			await waitFor(source2.out.status, (value) => value === "unsupported");
			await clock.advance(Duration.millis(50));
			expect(source2.atEdge.peek()).toBe(false);
			source2.close();
			await waitFor(cachedTrack.demand().wanted, (wanted) => wanted === false);
			expect(source2.atEdge.peek()).toBe(false);
		} finally {
			source2.close();
			sync2.close();
			for (const s of sessions) s.abort();
			pair.server.close();
			clientOrigin.close();
			cachedProducer.close();
			relay.close();
			await clock.advance(Duration.ZERO);
		}
	});

	it("preserves full tick precision on non-millisecond timescales (90 kHz)", async () => {
		const clock = manual();
		onTestFinished(() => clock[Symbol.dispose]());
		const warning = spyOn(console, "warn").mockImplementation(() => {});
		const owner = new Origin.Producer();
		const name = Path.from("room/archive.hang");
		const timescale = Time.Timescale(90_000);
		const track = defined(publish(owner, name).createTrack(Catalog.TRACK, { timescale, maxAge: null }));
		const producer = new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false });
		const future = { ...video("vp8"), version: 6 };
		// Tick 1 at 90 kHz is 11.1111... µs, which Duration.micros() rounds down to 11.111 µs.
		producer.update({ video: { renditions: { future } } }, new Time.Timestamp(1, timescale));
		const sync = new Sync({ mode: "dvr" });
		const source = new Broadcast({
			origin: owner,
			name,
			enabled: true,
			playout: { sync: new Signal(sync) },
		});
		try {
			await waitFor(source.out.status, (value) => value === "unsupported");
			await waitFor(source.atEdge, (value) => value === true);
		} finally {
			source.close();
			sync.close();
			producer.close();
			owner.close();
			warning.mockRestore();
			await clock.advance(Duration.ZERO);
		}
	});

	it("settles on pre-07 moq-lite (moq-lite-06) when the first group arrives", async () => {
		const clock = manual();
		onTestFinished(() => clock[Symbol.dispose]());
		const warning = spyOn(console, "warn").mockImplementation(() => {});
		const relay = new Origin.Producer();
		const name = Path.from("room/archive.hang");
		const track = defined(
			publish(relay, name).createTrack(Catalog.TRACK, { timescale: Time.Timescale.MILLI, maxAge: null }),
		);
		const producer = new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false });
		const future = { ...video("vp8"), version: 6 };
		producer.update({ video: { renditions: { future } } }, Time.Timestamp.fromMillis(0));

		const clientOrigin = new Origin.Producer();
		const url = new URL("https://relay.example/room");
		const pair = createMockTransportPair(Lite.ALPN_06);
		const sessions = await Promise.all([
			connect({ url, transport: pair.client, consume: clientOrigin }),
			accept({ transport: pair.server, url, publish: relay.consume() }),
		]);
		const sync = new Sync({ mode: "dvr" });
		const source = new Broadcast({
			origin: clientOrigin,
			name,
			enabled: true,
			playout: { sync: new Signal(sync) },
		});
		try {
			await waitFor(source.out.status, (value) => value === "unsupported");
			expect(source.atEdge.peek()).toBe(true);
		} finally {
			source.close();
			sync.close();
			for (const s of sessions) s.abort();
			pair.server.close();
			clientOrigin.close();
			producer.close();
			relay.close();
			warning.mockRestore();
			await clock.advance(Duration.ZERO);
		}
	});
});
