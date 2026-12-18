import { expect, it } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Json from "@moq/json";
import { Identity, Origin, Path, Time, type Track } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { key } from "../../json/src/key.test-util.ts";
import { wireOf } from "../../net/src/wire.ts";
import { Broadcast } from "./broadcast.ts";
import { defined } from "./defined.test-util.ts";
import { subscribeMedia } from "./media.ts";
import { Sync } from "./sync.ts";
import * as Text from "./text/index.ts";
import { Source } from "./video/source.ts";
import { waitFor } from "./wait-for.test-util.ts";
import { stubSupport } from "./webcodecs.test-util.ts";

function publish(origin: Origin.Producer, path: string, identity?: Identity.Valid) {
	const publication = origin.route(Path.from(path), { identity: identity && { id: identity, epoch: 0n } });
	return publication.broadcast;
}

// Resolves once nobody subscribes to the track.
async function unwanted(track: Track.Producer): Promise<void> {
	const { wanted } = track.demand();
	await waitFor(wanted, (value) => !value);
}

const video = (codec: string) => ({ codec, container: { kind: "legacy" as const } });

it("reads a listed include's catalog but no media, keeping its rendition IDs its own", async () => {
	using _decoder = stubSupport({ video: () => true });
	const origin = new Origin.Producer();
	const parent = publish(origin, "room/main.hang");
	const include = publish(origin, "room/extra.hang");
	const includeCatalog = defined(include.createTrack(Catalog.TRACK));
	const catalog = new Json.Snapshot.Producer<Catalog.Root>({ track: includeCatalog, deltas: false });
	defined(parent.createTrack("video")).writeFrame({
		payload: new TextEncoder().encode("source frames"),
		timestamp: Time.Timestamp.unscaled(0n),
	});
	const includeVideo = defined(include.createTrack("video"));
	includeVideo.writeFrame({
		payload: new TextEncoder().encode("include frames"),
		timestamp: Time.Timestamp.unscaled(0n),
	});

	// The include and a source rendition share the ID "video".
	const root = Catalog.RootSchema.parse({
		video: { renditions: { video: video("avc1.42001f") } },
		include: { video: { broadcast: "./extra.hang" } },
	});
	const source = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: root,
	});
	const selection = new Effect();
	try {
		catalog.update({ video: { renditions: { video: video("vp8") } } }, key());
		await waitFor(source.out.catalog, (value) => Object.hasOwn(value?.video?.renditions ?? {}, "video/video"));
		expect(source.out.catalog.peek()?.include).toEqual(root.include);
		// The root selects every include it lists: it reads the catalog, but subscribes no media.
		expect(includeCatalog.demand().wanted.peek()).toBe(true);
		expect(includeVideo.demand().wanted.peek()).toBe(false);
		// Listed under its include's ID, so it never shadows the root's own "video".
		expect(source.out.catalog.peek()?.video?.renditions).toEqual({
			video: video("avc1.42001f"),
			"video/video": { ...video("vp8"), broadcast: "extra.hang" as Path.Relative, track: "video" },
		});

		const child = source.include(selection, "video");
		await waitFor(child.out.catalog, (value) => value?.video?.renditions.video?.codec === "vp8");
		expect(child.out.catalog.peek()?.video?.renditions.video?.codec).toBe("vp8");

		const media = new Source({ broadcast: child, target: { name: "video" } });
		selection.cleanup(() => media.close());
		await waitFor(media.out.track, (value) => value === "video");
		expect(media.out.track.peek()).toBe("video");
		const frames = child
			.relativeBroadcast(selection, media.out.config.peek()?.broadcast)
			?.track("video")
			.subscribe()
			.ordered();
		const original = source.relativeBroadcast(selection, undefined)?.track("video").subscribe().ordered();
		try {
			expect(await frames?.readFrame().then((frame) => frame && new TextDecoder().decode(frame.payload))).toBe(
				"include frames",
			);
			expect(await original?.readFrame().then((frame) => frame && new TextDecoder().decode(frame.payload))).toBe(
				"source frames",
			);
		} finally {
			frames?.close();
			original?.close();
		}

		// An unlisted ID leaves the child disabled.
		expect(source.include(selection, "unknown").in.enabled.peek()).toBe(false);

		// Dropping the selection releases the media; closing the root releases the catalog.
		selection.close();
		await unwanted(includeVideo);
		expect(includeCatalog.demand().wanted.peek()).toBe(true);
		source.close();
		await unwanted(includeCatalog);
	} finally {
		selection.close();
		source.close();
		origin.close();
	}
});

it("reads an unavailable include as offline without touching the parent", async () => {
	const origin = new Origin.Producer();
	// A session that could announce the include, so its absence reads offline.
	wireOf(origin).attach(true);
	publish(origin, "room/main.hang");
	const claim = origin.claim(Path.from("room/absent.hang"));
	const requests = claim.requested();
	const source = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: Catalog.RootSchema.parse({
			video: { renditions: { hd: video("avc1.42001f") } },
			include: { missing: { broadcast: "./absent.hang" } },
		}),
		follow: false,
	});
	const selection = new Effect();
	try {
		const missing = source.include(selection, "missing");
		const { value: request } = await requests.next();
		expect(request?.path).toBe(Path.from("room/absent.hang"));
		request?.reject(new Error("include unavailable"));
		await waitFor(missing.out.status, (value) => value === "offline");
		await waitFor(source.out.status, (value) => value === "live");
		// Like a rendition's reference, an unavailable include is offline, not an error.
		expect(missing.out.active.peek()).toBeUndefined();
		expect(missing.out.error.peek()).toBeUndefined();
		expect(missing.out.status.peek()).toBe("offline");
		expect(source.out.status.peek()).toBe("live");
		expect(Object.keys(source.out.catalog.peek()?.video?.renditions ?? {})).toEqual(["hd"]);
	} finally {
		selection.close();
		source.close();
		claim.close();
		origin.close();
	}
});

it("reports an include outside the origin's scope as an error, leaving the parent live", async () => {
	const origin = new Origin.Producer();
	const scoped = origin.scope(Path.empty(), Path.Prefixes.parse(["room"]));
	publish(scoped, "room/main.hang");
	const parent = new Broadcast({
		origin: scoped,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: Catalog.RootSchema.parse({ include: { outside: { broadcast: "../other/extra.hang" } } }),
		follow: false,
	});
	const owner = new Effect();
	try {
		const child = parent.include(owner, "outside");
		await waitFor(child.out.status, (value) => value === "error");
		await waitFor(parent.out.status, (value) => value === "live");
		expect(child.out.active.peek()).toBeUndefined();
		expect(child.out.error.peek()?.message).toContain("outside the origin scope");
		expect(parent.out.status.peek()).toBe("live");
	} finally {
		owner.close();
		parent.close();
		origin.close();
	}
});

it("tracks the include entry without reopening it on unrelated catalog updates", async () => {
	const origin = new Origin.Producer();
	publish(origin, "room/main.hang");
	const firstCatalog = defined(publish(origin, "room/first.hang").createTrack(Catalog.TRACK));
	new Json.Snapshot.Producer<Catalog.Root>({ track: firstCatalog, deltas: false }).update({}, key());
	publish(origin, "room/second.hang");
	const catalog = new Signal(Catalog.RootSchema.parse({ include: { extra: { broadcast: "./first.hang" } } }));
	const parent = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog,
		follow: false,
	});
	const owner = new Effect();
	try {
		const child = parent.include(owner, "extra");
		await waitFor(child.out.status, (value) => value === "live");
		await waitFor(parent.out.status, (value) => value === "live");
		const active = child.out.active.peek();
		expect(active?.path).toBe(Path.from("room/first.hang"));

		// An update that leaves the entry alone keeps the same request.
		expect(firstCatalog.demand().wanted.peek()).toBe(true);
		let withdrawals = 0;
		owner.cleanup(
			firstCatalog.demand().wanted.subscribe((wanted) => {
				if (!wanted) withdrawals += 1;
			}),
		);
		catalog.set(
			Catalog.RootSchema.parse({
				include: { extra: { broadcast: "./first.hang" }, other: { broadcast: "./other.hang" } },
				metadata: "changed",
			}),
		);
		// An unrelated catalog update should leave the child handle and demand unchanged.
		await yieldNow();
		expect(child.out.active.peek()).toBe(active);
		expect(withdrawals).toBe(0);

		// A changed path is a different reference, so the child follows it.
		catalog.set(Catalog.RootSchema.parse({ include: { extra: { broadcast: "./second.hang" } } }));
		await waitFor(child.out.active, (value) => value?.path === Path.from("room/second.hang"));
		expect(child.out.active.peek()?.path).toBe(Path.from("room/second.hang"));

		// Removing the entry disables the child.
		catalog.set(Catalog.RootSchema.parse({}));
		await waitFor(child.out.active, (value) => value === undefined);
		expect(child.in.enabled.peek()).toBe(false);
		expect(child.out.active.peek()).toBeUndefined();
	} finally {
		owner.close();
		parent.close();
		origin.close();
	}
});

it("follows a restarted contributor", async () => {
	const origin = new Origin.Producer();
	// A session that could announce the include, so its absence reads offline.
	wireOf(origin).attach(true);
	publish(origin, "room/main.hang");
	const [oldIdentity, newIdentity] = [Identity.random(), Identity.random()];
	const old = publish(origin, "room/extra.hang", oldIdentity);
	const parent = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: Catalog.RootSchema.parse({
			include: { following: { broadcast: "./extra.hang" } },
		}),
	});
	const owner = new Effect();
	try {
		const following = parent.include(owner, "following");
		await waitFor(following.out.active, (value) => value?.identity === oldIdentity);
		expect(following.out.active.peek()?.identity).toBe(oldIdentity);

		// The announcement is the online signal: the entry follows the restart.
		const replacement = publish(origin, "room/extra.hang", newIdentity);
		await waitFor(following.out.active, (value) => value?.identity === newIdentity);
		expect(following.out.active.peek()?.identity).toBe(newIdentity);
		replacement.close();
	} finally {
		owner.close();
		parent.close();
		old.close();
		origin.close();
	}
});

it("pins the first identity of an include when not following announcements", async () => {
	const origin = new Origin.Producer();
	publish(origin, "room/main.hang");
	const first = publish(origin, "room/extra.hang", Identity.random());
	const parent = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: Catalog.RootSchema.parse({ include: { extra: { broadcast: "./extra.hang" } } }),
		follow: false,
	});
	const owner = new Effect();
	try {
		const child = parent.include(owner, "extra");
		await waitFor(child.out.active, (value) => value?.path === Path.from("room/extra.hang"));
		const pinned = child.out.active.peek();
		expect(pinned?.path).toBe(Path.from("room/extra.hang"));

		// A restart ends the pinned identity without moving the child to the new one.
		const second = publish(origin, "room/extra.hang", Identity.random());
		await waitFor(child.out.active, (value) => value === undefined);
		expect(child.out.active.peek()).toBeUndefined();
		expect(child.out.error.peek()).toBeUndefined();
		second.close();
	} finally {
		owner.close();
		parent.close();
		first.close();
		origin.close();
	}
});

it("shares the parent's resolution across catalog updates", async () => {
	const origin = new Origin.Producer();
	const served = Identity.random();
	publish(origin, "room/main.hang", served);
	const extraCatalog = defined(publish(origin, "room/extra.hang", served).createTrack(Catalog.TRACK));
	const entries = () =>
		Catalog.RootSchema.parse({
			include: {
				sibling: { broadcast: "./extra.hang" },
				self: { broadcast: "./main.hang" },
				empty: { broadcast: "" },
			},
		});
	const catalog = new Signal(entries());
	const parent = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog,
		follow: false,
	});
	const owner = new Effect();
	try {
		const sibling = parent.include(owner, "sibling");
		const self = parent.include(owner, "self");
		await waitFor(sibling.out.active, (value) => value?.identity === served);
		await waitFor(self.out.active, (value) => value !== undefined && value === parent.out.active.peek());
		const held = sibling.out.active.peek();
		expect(held?.identity).toBe(served);
		// A self-reference is the parent's own handle, not a request of its own. An empty one is
		// too, and is named like the parent, so its own references resolve against the same base.
		expect(self.out.active.peek()).toBe(parent.out.active.peek());
		const empty = parent.include(owner, "empty");
		await waitFor(empty.out.active, (value) => value !== undefined && value === parent.out.active.peek());
		expect(empty.in.name.peek()).toBe(Path.from("room/main.hang"));
		expect(empty.in.enabled.peek()).toBe(true);

		expect(extraCatalog.demand().wanted.peek()).toBe(true);
		let withdrawals = 0;
		owner.cleanup(
			extraCatalog.demand().wanted.subscribe((wanted) => {
				if (!wanted) withdrawals += 1;
			}),
		);

		// An update keeps the same handle rather than resolving the path again. Forced, since an
		// equal catalog would not notify.
		catalog.set(entries(), true);
		// Re-emitting the same entries should leave the handles and demand unchanged.
		await yieldNow();
		expect(sibling.out.active.peek()).toBe(held);
		expect(self.out.active.peek()).toBe(parent.out.active.peek());
		expect(withdrawals).toBe(0);
	} finally {
		owner.close();
		parent.close();
		origin.close();
	}
});

it("offers every include's renditions to selection, subscribing only the selected one", async () => {
	using _decoder = stubSupport({ video: () => true });
	const origin = new Origin.Producer();
	const parent = publish(origin, "room/main.hang");
	const parentHd = defined(parent.createTrack("hd"));
	const served = Identity.random();
	const ladder = publish(origin, "room/ladder.hang", served);
	const ladderTrack = defined(ladder.createTrack(Catalog.TRACK));
	const ladderCatalog = new Json.Snapshot.Producer<Catalog.Root>({ track: ladderTrack, deltas: false });
	const rung = (name: string) => {
		const track = defined(ladder.createTrack(name));
		track.writeFrame({ payload: new TextEncoder().encode(name), timestamp: key() });
		return track;
	};
	const [high, low, ladderHd] = [rung("720p"), rung("360p"), rung("hd")];
	const remote = defined(publish(origin, "room/remote.hang").createTrack("remote"));
	const nested = defined(publish(origin, "room/nested.hang").createTrack(Catalog.TRACK));

	const sized = (width: number, height: number, bitrate: number): Catalog.VideoConfig =>
		Catalog.VideoConfigSchema.parse({ ...video("avc1.42001f"), codedWidth: width, codedHeight: height, bitrate });
	ladderCatalog.update(
		Catalog.RootSchema.parse({
			video: {
				renditions: {
					"720p": sized(1280, 720, 2_000_000),
					"360p": sized(640, 360, 600_000),
					// The source the ladder relists, read from the root itself: the same media, so left out.
					source: { ...sized(1920, 1080, 5_000_000), broadcast: "./main.hang", track: "hd" },
					// Its own track named like the root's rendition: other media, under its include's ID.
					hd: sized(1920, 1080, 4_000_000),
					// A reference of its own, rebased onto the root's broadcast.
					remote: { ...sized(320, 180, 200_000), broadcast: "./remote.hang" },
					// A reference back to the include itself, rebased like any other.
					alt: { ...sized(426, 240, 300_000), broadcast: "./ladder.hang" },
				},
			},
			audio: {
				renditions: {
					aac: { codec: "mp4a.40.2", container: { kind: "legacy" }, sampleRate: 48000, numberOfChannels: 2 },
				},
			},
			// An include's own include needs a selection of its own, so it is never expanded.
			include: { nested: { broadcast: "./nested.hang" } },
		}),
		key(),
	);

	const root = (own: Record<string, Catalog.VideoConfig>) =>
		Catalog.RootSchema.parse({
			video: { renditions: own },
			include: { ladder: { broadcast: "./ladder.hang" } },
		});
	const catalog = new Signal(root({ hd: sized(1920, 1080, 5_000_000) }));
	const broadcast = new Broadcast({ origin, name: Path.from("room/main.hang"), catalogFormat: "manual", catalog });
	const rate = new Signal<number | undefined>(1_000_000);
	const source = new Source({ broadcast, rate });
	const selection = new Effect();
	try {
		await waitFor(broadcast.out.catalog, (value) => Object.hasOwn(value?.video?.renditions ?? {}, "ladder/remote"));
		const ref = { broadcast: "ladder.hang" as Path.Relative };
		expect(broadcast.out.catalog.peek()?.video?.renditions).toEqual({
			hd: sized(1920, 1080, 5_000_000),
			"ladder/720p": { ...sized(1280, 720, 2_000_000), ...ref, track: "720p" },
			"ladder/360p": { ...sized(640, 360, 600_000), ...ref, track: "360p" },
			"ladder/hd": { ...sized(1920, 1080, 4_000_000), ...ref, track: "hd" },
			"ladder/remote": {
				...sized(320, 180, 200_000),
				broadcast: "remote.hang" as Path.Relative,
				track: "remote",
			},
			"ladder/alt": { ...sized(426, 240, 300_000), ...ref, track: "alt" },
		});
		expect(Object.keys(broadcast.out.catalog.peek()?.audio?.renditions ?? {})).toEqual(["ladder/aac"]);
		expect(nested.demand().wanted.peek()).toBe(false);
		// Listing a rendition subscribes none of its media.
		for (const track of [parentHd, high, low, ladderHd, remote]) expect(track.demand().wanted.peek()).toBe(false);

		// One selection spans the root and its include, and the config says where the media lives.
		await waitFor(source.out.track, (value) => value === "ladder/360p");
		expect(source.out.track.peek()).toBe("ladder/360p");
		rate.set(10_000_000);
		await waitFor(source.out.track, (value) => value === "hd");
		expect(source.out.track.peek()).toBe("hd");
		rate.set(3_000_000);
		await waitFor(source.out.track, (value) => value === "ladder/720p");
		const selected = source.out.config.peek();
		expect(source.out.track.peek()).toBe("ladder/720p");
		expect(selected?.broadcast).toBe(ref.broadcast);

		// Reading the selected rendition, as the decoder does, subscribes that track alone.
		const frames = broadcast
			.relativeBroadcast(selection, selected?.broadcast)
			?.track(Catalog.track(selected ?? {}, "ladder/720p"))
			.subscribe()
			.ordered();
		try {
			expect(await frames?.readFrame().then((frame) => frame && new TextDecoder().decode(frame.payload))).toBe(
				"720p",
			);
			for (const track of [parentHd, low, ladderHd, remote]) expect(track.demand().wanted.peek()).toBe(false);
		} finally {
			frames?.close();
		}

		// The root's own ID always wins over an include's.
		catalog.set(root({ hd: sized(1920, 1080, 5_000_000), "ladder/360p": sized(640, 360, 500_000) }));
		await waitFor(
			broadcast.out.catalog,
			(value) =>
				value?.video?.renditions["ladder/360p"]?.broadcast === undefined &&
				value?.video?.renditions["ladder/360p"] !== undefined,
		);
		expect(broadcast.out.catalog.peek()?.video?.renditions["ladder/360p"]).toEqual(sized(640, 360, 500_000));

		// Dropping the entry drops its renditions and releases its catalog.
		catalog.set(Catalog.RootSchema.parse({ video: { renditions: { hd: sized(1920, 1080, 5_000_000) } } }));
		await waitFor(broadcast.out.catalog, (value) => Object.keys(value?.video?.renditions ?? {}).join(",") === "hd");
		expect(Object.keys(broadcast.out.catalog.peek()?.video?.renditions ?? {})).toEqual(["hd"]);
		expect(broadcast.out.catalog.peek()?.audio).toBeUndefined();
		await unwanted(ladderTrack);
	} finally {
		selection.close();
		source.close();
		broadcast.close();
		origin.close();
	}
});

it("dedupes an include's rendition against the root's", async () => {
	const origin = new Origin.Producer();
	publish(origin, "room/main.hang");
	const extra = publish(origin, "room/extra.hang");
	new Json.Snapshot.Producer<Catalog.Root>({
		track: defined(extra.createTrack(Catalog.TRACK)),
		deltas: false,
	}).update(Catalog.RootSchema.parse({ video: { renditions: { v: video("vp8") } } }), key());
	const parent = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: Catalog.RootSchema.parse({
			video: { renditions: { v: { ...video("vp8"), broadcast: "./extra.hang" } } },
			include: { extra: { broadcast: "./extra.hang" } },
		}),
	});
	try {
		await waitFor(parent.out.catalog, (value) => Object.hasOwn(value?.video?.renditions ?? {}, "v"));
		// The root already lists the include's media, so it is listed once.
		expect(Object.keys(parent.out.catalog.peek()?.video?.renditions ?? {})).toEqual(["v"]);
	} finally {
		parent.close();
		extra.close();
		origin.close();
	}
});

it("takes a missing section's display settings from the include whose renditions made it in", async () => {
	const origin = new Origin.Producer();
	publish(origin, "room/main.hang");
	const serve = (path: string, value: Catalog.Root) => {
		const broadcast = publish(origin, path);
		new Json.Snapshot.Producer<Catalog.Root>({
			track: defined(broadcast.createTrack(Catalog.TRACK)),
			deltas: false,
		}).update(value, key());
		return broadcast;
	};
	// The first include's only rendition reads a broadcast nobody announced, so none of it is listed.
	const first = serve(
		"room/a.hang",
		Catalog.RootSchema.parse({
			video: { renditions: { v: { ...video("vp8"), broadcast: "./missing.hang" } }, rotation: 90, flip: true },
		}),
	);
	const second = serve(
		"room/b.hang",
		Catalog.RootSchema.parse({ video: { renditions: { v: video("vp8") }, rotation: 180 } }),
	);
	const parent = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: Catalog.RootSchema.parse({
			include: { a: { broadcast: "./a.hang" }, b: { broadcast: "./b.hang" } },
		}),
	});
	try {
		await waitFor(parent.out.catalog, (value) => value?.video?.rotation === 180);
		const section = parent.out.catalog.peek()?.video;
		expect(Object.keys(section?.renditions ?? {})).toEqual(["b/v"]);
		expect(section?.rotation).toBe(180);
		expect(section?.flip).toBeUndefined();
	} finally {
		parent.close();
		first.close();
		second.close();
		origin.close();
	}
});

const caption = Catalog.TextConfigSchema.parse({ format: "vtt", container: { kind: "raw" } });

it("keeps root text IDs and lists each included caption track once", async () => {
	const origin = new Origin.Producer();
	publish(origin, "room/main.hang");
	const extra = publish(origin, "room/extra.hang");
	new Json.Snapshot.Producer<Catalog.Root>({
		track: defined(extra.createTrack(Catalog.TRACK)),
		deltas: false,
	}).update(
		Catalog.RootSchema.parse({
			text: { renditions: { en: caption, fr: caption, es: caption, alias: { ...caption, track: "es" } } },
		}),
		key(),
	);
	const root = Catalog.RootSchema.parse({
		// A video ID doesn't reserve the same name in the captions picker.
		video: { renditions: { "extra/es": video("vp8") } },
		text: {
			renditions: {
				"extra/en": { ...caption, track: "own" },
				french: { ...caption, broadcast: "./extra.hang", track: "fr" },
			},
		},
		include: { extra: { broadcast: "./extra.hang" } },
	});
	const parent = new Broadcast({ origin, name: Path.from("room/main.hang"), catalogFormat: "manual", catalog: root });
	try {
		const catalog = await waitFor(parent.out.catalog, (value) => !!value?.text?.renditions["extra/es"]);
		expect(catalog?.text?.renditions).toEqual({
			...root.text?.renditions,
			"extra/es": { ...caption, broadcast: "extra.hang" as Path.Relative, track: "es" },
		});
	} finally {
		parent.close();
		extra.close();
		origin.close();
	}
});

function stubTranscriptDom() {
	const nodes: { data: string }[] = [];
	const element = () => ({ style: {}, append: () => {}, appendChild: () => {}, remove: () => {} });
	let paint: FrameRequestCallback | undefined;
	const globals = ["document", "requestAnimationFrame", "cancelAnimationFrame"].map(
		(name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)] as const,
	);
	Object.assign(globalThis, {
		document: {
			createElement: element,
			createTextNode: (data: string) => {
				const node = { data };
				nodes.push(node);
				return node;
			},
		},
		requestAnimationFrame: (callback: FrameRequestCallback) => {
			paint = callback;
			return 1;
		},
		cancelAnimationFrame: () => {
			paint = undefined;
		},
	});
	return {
		container: element() as unknown as HTMLElement,
		nodes,
		paint: () => defined(paint)(0),
		restore: () => {
			for (const [name, descriptor] of globals) {
				if (descriptor) Object.defineProperty(globalThis, name, descriptor);
				else Reflect.deleteProperty(globalThis, name);
			}
		},
	};
}

it("renders late transcript revisions from an include without raising automatic A/V delay", async () => {
	const origin = new Origin.Producer();
	publish(origin, "room/main.hang");
	const extra = publish(origin, "room/extra.hang");
	const speech = defined(extra.createTrack("speech", { timescale: Time.Timescale.MILLI }));
	const catalog = new Json.Snapshot.Producer<Catalog.Root>({
		track: defined(extra.createTrack(Catalog.TRACK)),
		deltas: false,
	});
	const en = { ...caption, format: "transcript", track: "speech" };
	catalog.update(Catalog.RootSchema.parse({ text: { renditions: { en } } }), key());
	const broadcast = new Broadcast({
		origin,
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: Catalog.RootSchema.parse({ include: { extra: { broadcast: "./extra.hang" } } }),
	});
	const target = new Signal<string | undefined>(undefined);
	const source = new Text.Source({ broadcast, target });
	const sync = new Sync();
	const targetDelay = Duration.millis(42);
	const audio = sync.track({ target: new Signal(targetDelay) });
	await waitFor(sync.out.maxDelay, (value) => value.eq(targetDelay));
	sync.now = () => Duration.millis(500);

	// Supply only the DOM operations the transcript overlay uses and drive one animation frame.
	const dom = stubTranscriptDom();
	const renderer = new Text.Renderer({ source, sync, container: dom.container });
	try {
		await waitFor(source.out.available, (value) => !!value["extra/en"]);
		expect(speech.demand().wanted.peek()).toBe(false);
		target.set("extra/en");
		await waitFor(speech.demand().wanted, Boolean);
		// A recognition result arrives 400 ms after the words ended.
		speech.writeFrame({
			timestamp: Time.Timestamp.fromMillis(0),
			payload: new TextEncoder().encode(
				JSON.stringify({ id: 0, start: 0, end: 0.1, text: "Hello", final: true }),
			),
		});
		await yieldNow();
		dom.paint();
		expect(dom.nodes.map((node) => node.data).join("")).toBe("Hello");
		expect(sync.out.delay.peek()).toEqual(targetDelay);
		expect(speech.subscription.peek()?.ranges?.[0].start).toEqual({
			live: { min: targetDelay, max: Duration.secs(3) },
		});

		// Retune the open subscription, clamping a shorter allowance to the live join.
		catalog.update(Catalog.RootSchema.parse({ text: { renditions: { en: { ...en, delay: 10 } } } }), key());
		await waitFor(source.out.config, (config) => config?.delay === 10);
		await yieldNow();
		expect(speech.subscription.peek()?.ranges?.[0].start).toEqual({
			live: { min: targetDelay, max: targetDelay },
		});
	} finally {
		renderer.close();
		audio.close();
		dom.restore();
		source.close();
		sync.close();
		broadcast.close();
		extra.close();
		origin.close();
	}
});

it("selects and renders a transcript when the include arrives after the first catalog", async () => {
	const origin = new Origin.Producer();
	const main = publish(origin, "room/main.hang");
	const mainCatalog = new Json.Snapshot.Producer<Catalog.Root>({
		track: defined(main.createTrack(Catalog.TRACK)),
		deltas: false,
	});
	mainCatalog.update(Catalog.RootSchema.parse({}), key());

	const broadcast = new Broadcast({ origin, name: Path.from("room/main.hang") });
	const target = new Signal<string | undefined>(undefined);
	const source = new Text.Source({ broadcast, target });
	const sync = new Sync();
	sync.now = () => Duration.millis(500);

	const dom = stubTranscriptDom();
	const renderer = new Text.Renderer({ source, sync, container: dom.container });
	const picker = new Effect();
	picker.run((effect) => {
		if (target.peek()) return;
		const available = effect.get(source.out.available);
		const [id] = Object.entries(available).find(([, config]) => config.format === "transcript") ?? [];
		if (id) target.set(id);
	});
	let extra: ReturnType<typeof publish> | undefined;
	try {
		await waitFor(broadcast.out.catalog, Boolean);
		expect(source.out.available.peek()).toEqual({});
		expect(target.peek()).toBeUndefined();

		extra = publish(origin, "room/extra.hang");
		const speech = defined(extra.createTrack("speech", { timescale: Time.Timescale.MILLI }));
		new Json.Snapshot.Producer<Catalog.Root>({
			track: defined(extra.createTrack(Catalog.TRACK)),
			deltas: false,
		}).update(
			Catalog.RootSchema.parse({
				text: { renditions: { en: { ...caption, format: "transcript", track: "speech" } } },
			}),
			key(),
		);
		mainCatalog.update(Catalog.RootSchema.parse({ include: { extra: { broadcast: "./extra.hang" } } }), key());

		await waitFor(target, (value) => value === "extra/en");
		await waitFor(speech.demand().wanted, Boolean);
		speech.writeFrame({
			timestamp: Time.Timestamp.fromMillis(0),
			payload: new TextEncoder().encode(
				JSON.stringify({ id: 0, start: 0, end: 1, text: "Late captions", final: true }),
			),
		});
		await yieldNow();
		dom.paint();
		expect(dom.nodes.map((node) => node.data).join("")).toBe("Late captions");
	} finally {
		picker.close();
		renderer.close();
		dom.restore();
		source.close();
		sync.close();
		broadcast.close();
		extra?.close();
		main.close();
		origin.close();
	}
});

it("retries a refused direct include when its consumer is replaced", async () => {
	const owner = new Origin.Producer();
	const root = publish(owner, "room/main.hang");
	const first = publish(owner, "room/first.hang");
	const next = publish(owner, "room/next.hang");
	const catalog = new Json.Snapshot.Producer<Catalog.Root>({
		track: defined(next.createTrack(Catalog.TRACK)),
		deltas: false,
	});
	let selected = first;
	const parent = new Broadcast({
		name: Path.from("room/main.hang"),
		catalogFormat: "manual",
		catalog: Catalog.RootSchema.parse({ include: { extra: { broadcast: "./extra.hang" } } }),
		direct: {
			status: new Signal("connected" as const),
			consumeBroadcast: (path) => (path === "room/extra.hang" ? selected : root).consume(),
		},
	});
	const selection = new Effect();
	try {
		const child = parent.include(selection, "extra");
		await waitFor(child.out.status, (value) => value === "error");
		catalog.update({ video: { renditions: { missing: video("vp8") } } }, key());
		selected = next;
		first.close();
		await waitFor(child.out.status, (value) => value === "live");
		expect(child.out.error.peek()).toBeUndefined();
		await waitFor(parent.out.catalog, (value) => !!value?.video?.renditions["extra/missing"]);
		await defined(
			subscribeMedia(selection, {
				broadcast: defined(child.out.active.peek()),
				track: "missing",
				priority: 0,
				delay: new Signal({}),
			}),
		).closed;
		await yieldNow();
		expect(child.out.status.peek()).toBe("error");
		expect(child.out.catalog.peek()?.video?.renditions.missing).toBeUndefined();
		expect(parent.out.catalog.peek()?.video?.renditions["extra/missing"]).toBeUndefined();
	} finally {
		selection.close();
		parent.close();
		catalog.close();
		owner.close();
	}
});
