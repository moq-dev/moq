import { describe, expect, it } from "bun:test";
import { yieldNow } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Moq from "@moq/net";
import { Origin, Path } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { Broadcast } from "./broadcast.ts";
import { defined } from "./defined.test-util.ts";
import { Source as Thumbnail } from "./thumbnail.ts";
import { waitFor } from "./wait-for.test-util.ts";

const bytes = (text: string) => new TextEncoder().encode(text);

const still = (mime: string, width: number, height: number): Catalog.ThumbnailConfig => ({
	mime,
	width: Catalog.u53(width),
	height: Catalog.u53(height),
});

const video = { codec: "avc1.64001e", container: { kind: "legacy" } } as Catalog.VideoConfig;

// A broadcast publishing `catalog` with a track per listed name, read through a manual catalog.
function setup(catalog: Catalog.Root, tracks: string[]) {
	const owner = new Origin.Producer();
	const path = Path.from("room/alice.hang");
	const published = owner.route(path).broadcast;
	const producers = new Map(tracks.map((name) => [name, defined(published.createTrack(name, {}))]));
	const source = new Broadcast({
		origin: owner.consume(),
		name: path,
		enabled: true,
		follow: false,
		catalogFormat: "manual",
		catalog,
	});
	const wanted = () => [...producers].filter(([, track]) => track.demand().wanted.peek()).map(([name]) => name);
	const close = () => {
		source.close();
		owner.close();
	};
	return { source, producers, wanted, close };
}

const text = async (blob: Blob | undefined) => (blob ? new TextDecoder().decode(await blob.arrayBuffer()) : undefined);

describe("Thumbnail", () => {
	it("reads one still each time it is enabled and holds no subscription in between", async () => {
		const { source, producers, wanted, close } = setup(
			{ video: { renditions: { video } }, thumbnail: { renditions: { preview: still("image/jpeg", 320, 180) } } },
			["video", "preview"],
		);
		const preview = defined(producers.get("preview"));
		preview.writeFrame({ payload: bytes("first"), timestamp: Moq.Time.Timestamp.unscaled(0n) });
		const enabled = new Signal(false);
		const thumbnail = new Thumbnail({ broadcast: source, enabled });
		try {
			await waitFor(source.out.status, (status) => status === "live");
			expect(thumbnail.out.selected.peek()?.[0]).toBe("preview");
			// Selected but not enabled, as an offscreen tile: nothing is subscribed.
			await Promise.resolve();
			expect(wanted()).toEqual([]);
			expect(thumbnail.out.image.peek()).toBeUndefined();

			enabled.set(true);
			const first = await waitFor(thumbnail.out.image, (image) => image !== undefined);
			expect(first?.type).toBe("image/jpeg");
			expect(await text(first)).toBe("first");
			// The read released its subscription, and video was never asked for.
			await waitFor(wanted, (names) => names.length === 0);

			// Disabled, as while a tile plays video: the still stays for when it is shown again.
			enabled.set(false);
			preview.writeFrame({ payload: bytes("second"), timestamp: Moq.Time.Timestamp.unscaled(1n) });
			expect(await text(thumbnail.out.image.peek())).toBe("first");
			expect(wanted()).toEqual([]);

			enabled.set(true);
			const second = await waitFor(thumbnail.out.image, (image) => image !== first);
			expect(await text(second)).toBe("second");
			await waitFor(wanted, (names) => names.length === 0);
		} finally {
			thumbnail.close();
			close();
		}
	});

	it("clears the still when the broadcast changes, even while disabled", async () => {
		const catalog = { thumbnail: { renditions: { preview: still("image/jpeg", 320, 180) } } };
		const first = setup(catalog, ["preview"]);
		const second = setup(catalog, ["preview"]);
		defined(first.producers.get("preview")).writeFrame({
			payload: bytes("first"),
			timestamp: Moq.Time.Timestamp.unscaled(0n),
		});
		const broadcast = new Signal<Broadcast | undefined>(first.source);
		const enabled = new Signal(true);
		const thumbnail = new Thumbnail({ broadcast, enabled });
		try {
			expect(await text(await waitFor(thumbnail.out.image, (image) => image !== undefined))).toBe("first");
			enabled.set(false);
			// Same rendition ID, mime and size: only the source differs.
			broadcast.set(second.source);
			await waitFor(thumbnail.out.image, (image) => image === undefined);
			expect(thumbnail.out.selected.peek()?.[0]).toBe("preview");
		} finally {
			thumbnail.close();
			first.close();
			second.close();
		}
	});

	it("keeps a referenced sibling's still across re-enables, and clears it once the sibling is replaced", async () => {
		const owner = new Origin.Producer();
		const main = owner.route(Path.from("room/alice.hang")).broadcast;
		const stills = Path.from("room/stills");
		const old = owner.route(stills, { identity: { id: Moq.Identity.random(), epoch: 0n } }).broadcast;
		defined(old.createTrack("preview", {})).writeFrame({
			payload: bytes("old"),
			timestamp: Moq.Time.Timestamp.unscaled(0n),
		});
		const source = new Broadcast({
			origin: owner,
			name: Path.from("room/alice.hang"),
			enabled: true,
			catalogFormat: "manual",
			catalog: {
				thumbnail: {
					renditions: {
						preview: { ...still("image/png", 320, 180), broadcast: Path.normalizeRelative("./stills") },
					},
				},
			},
		});
		const enabled = new Signal(true);
		const thumbnail = new Thumbnail({ broadcast: source, enabled });
		const images: (Blob | undefined)[] = [];
		const watcher = new Effect();
		watcher.run((effect) => {
			images.push(effect.get(thumbnail.out.image));
		});
		let replacement: Moq.Broadcast.Producer | undefined;
		try {
			const first = await waitFor(thumbnail.out.image, (image) => image !== undefined);
			expect(await text(first)).toBe("old");
			// Disabling releases the reference; enabling again requests a fresh handle to the same
			// publisher, whose still stays shown until the new read lands.
			enabled.set(false);
			await yieldNow();
			enabled.set(true);
			await waitFor(thumbnail.out.image, (image) => image !== undefined && image !== first);
			expect(images.slice(images.indexOf(first))).not.toContain(undefined);

			// The catalog's own publisher is unchanged; only the still's sibling restarts, with no still yet.
			replacement = owner.route(stills, { identity: { id: Moq.Identity.random(), epoch: 0n } }).broadcast;
			replacement.createTrack("preview", {});
			await waitFor(thumbnail.out.image, (image) => image === undefined);
		} finally {
			watcher.close();
			thumbnail.close();
			source.close();
			replacement?.close();
			old.close();
			main.close();
			owner.close();
		}
	});

	it("picks the smallest decodable still covering the box", async () => {
		const { source, close } = setup(
			{
				thumbnail: {
					renditions: {
						small: still("image/png", 160, 90),
						large: still("image/png", 1280, 720),
						avif: still("image/avif", 320, 180),
					},
				},
			},
			[],
		);
		const box = new Signal<Catalog.ThumbnailBox | undefined>({ width: 320, height: 180 });
		const thumbnail = new Thumbnail({ broadcast: source, enabled: false, box });
		try {
			await waitFor(thumbnail.out.selected, (selected) => selected?.[0] === "large");
			box.set({ width: 100 });
			await waitFor(thumbnail.out.selected, (selected) => selected?.[0] === "small");
		} finally {
			thumbnail.close();
			close();
		}
	});

	it("takes a still the caller decodes, though the default skips it", async () => {
		const catalog = { thumbnail: { renditions: { preview: still("image/avif", 320, 180) } } };
		const { source, close } = setup(catalog, ["preview"]);
		const fallback = new Thumbnail({ broadcast: source, enabled: false });
		const avif = new Thumbnail({ broadcast: source, enabled: false, supported: (mime) => mime === "image/avif" });
		try {
			await waitFor(avif.out.selected, (selected) => selected?.[0] === "preview");
			expect(fallback.out.selected.peek()).toBeUndefined();
		} finally {
			fallback.close();
			avif.close();
			close();
		}
	});

	for (const [name, catalog] of [
		["video only", { video: { renditions: { video } } }],
		["data only", { json: { tracks: { chat: { mode: "stream" } } } }],
		["an undecodable still", { thumbnail: { renditions: { preview: still("image/avif", 320, 180) } } }],
	] as [string, Catalog.Root][]) {
		it(`selects nothing and subscribes to nothing for ${name}`, async () => {
			const { source, wanted, close } = setup(catalog, ["video", "chat", "preview"]);
			const thumbnail = new Thumbnail({ broadcast: source });
			try {
				await waitFor(source.out.status, (status) => status === "live");
				await Promise.resolve();
				expect(thumbnail.out.selected.peek()).toBeUndefined();
				expect(thumbnail.out.image.peek()).toBeUndefined();
				expect(wanted()).toEqual([]);
			} finally {
				thumbnail.close();
				close();
			}
		});
	}
});
