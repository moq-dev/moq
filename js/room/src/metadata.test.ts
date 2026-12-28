import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import * as Json from "@moq/json";
import * as Net from "@moq/net";
import type * as Publish from "@moq/publish";
import { Effect, Signal } from "@moq/signals";
import type * as Watch from "@moq/watch";
import * as Chat from "./chat.ts";
import { defined } from "./defined.test-util.ts";
import { consume, type ExtendedCatalog, type Preview, serve, TRACK, userFields } from "./metadata.ts";

// Drain queued effects and their asynchronous subscription continuations.
async function flush() {
	for (let i = 0; i < 30; i++) await Promise.resolve();
}

// Track names are wire identifiers shared with every other publisher and subscriber.
test("track names match the hang catalog section", () => {
	expect({ ...TRACK }).toEqual({
		user: "hang/user.json",
		preview: "hang/preview.json",
	});
});

test("metadata updates reach existing subscribers until the serving handle closes", async () => {
	const net = new Net.Broadcast.Producer();
	const extra = { location: { track: "hang/location.json" } };
	const catalog = new Signal<ExtendedCatalog>({});
	const broadcast = { out: { active: new Signal(net) }, catalog } as unknown as Publish.Broadcast;
	const user = userFields({ name: "Alice" });
	const served = serve(broadcast, { user, preview: new Signal<Preview>({ video: true }) });
	const clock = new Manual().install();
	await flush();
	const reader = net.consume();
	const profile = new Json.Snapshot.Consumer<{ name: string }>({ track: reader.track(TRACK.user) });
	const presence = new Json.Snapshot.Consumer<{ info: Preview }>({ track: reader.track(TRACK.preview) });
	try {
		expect(catalog.peek().hang).toEqual({ user: { track: TRACK.user }, preview: { track: TRACK.preview } });
		const first = await profile.latest();
		expect(first?.value.name).toBe("Alice");
		expect(first?.at).toEqual(Net.Time.Timestamp.fromMillis(0));
		expect((await presence.latest())?.value.info).toEqual({ video: true });
		user.name.set("Bob");
		await flush();
		expect((await profile.latest())?.value.name).toBe("Bob");

		catalog.mutate((value) => {
			value.hang = { ...value.hang, ...extra };
		});
		served.close();
		expect(Object.entries(defined(catalog.peek().hang))).toEqual(Object.entries(extra));
		expect(await Promise.all([profile.latest(), presence.latest()])).toEqual([undefined, undefined]);
		expect(net.closed.peek()).toBeUndefined();
	} finally {
		served.close();
		profile.close();
		presence.close();
		reader.close();
		net.close();
		clock.close();
	}
});

test("metadata cannot restart on the same live broadcast after close", async () => {
	const clock = new Manual().install();
	const net = new Net.Broadcast.Producer();
	const catalog = new Signal<ExtendedCatalog>({});
	const broadcast = { out: { active: new Signal(net) }, catalog } as unknown as Publish.Broadcast;
	const input = { user: userFields(), preview: new Signal<Preview>({}) };
	const served = serve(broadcast, input);
	try {
		await flush();
		expect(() => serve(broadcast, input)).toThrow("Metadata was already served on this broadcast");
		served.close();

		expect(() => serve(broadcast, input)).toThrow("Metadata was already served on this broadcast");
		expect(catalog.peek().hang).toBeUndefined();
		expect(net.closed.peek()).toBeUndefined();
	} finally {
		served.close();
		net.close();
		clock.close();
	}
});

test("metadata clears when entries disappear or broadcast becomes inactive", async () => {
	onTestFinished(new Manual().install().close);
	const net = new Net.Broadcast.Producer();
	const catalog = new Signal<ExtendedCatalog | undefined>({
		hang: { user: { track: TRACK.user }, preview: { track: TRACK.preview } },
	});
	const active = new Signal<Net.Broadcast.Consumer | undefined>(net.consume());
	const user = new Json.Snapshot.Producer({
		track: defined(net.createTrack(TRACK.user, { timescale: Net.Time.Timescale.MILLI })),
	});
	const preview = new Json.Snapshot.Producer({
		track: defined(net.createTrack(TRACK.preview, { timescale: Net.Time.Timescale.MILLI })),
	});
	user.update({ name: "Alice" }, Net.Time.Timestamp.fromInstant(Net.Clock.now()));
	preview.update({ info: { video: true } }, Net.Time.Timestamp.fromInstant(Net.Clock.now()));
	const consumed = consume({ out: { catalog, active } } as unknown as Watch.Broadcast);
	try {
		await flush();
		expect(consumed.user.name.peek()).toBe("Alice");
		expect(consumed.preview.peek()).toEqual({ video: true });
		catalog.set({ hang: { preview: { track: TRACK.preview } } });
		await flush();
		expect(consumed.user.name.peek()).toBeUndefined();
		expect(consumed.preview.peek()).toEqual({ video: true });
		active.set(undefined);
		await flush();
		expect(consumed.preview.peek()).toEqual({});
	} finally {
		consumed.close();
		user.finish();
		preview.finish();
		net.close();
	}
});

test("a value that does not match its schema ends that track's subscription only", async () => {
	onTestFinished(new Manual().install().close);
	const net = new Net.Broadcast.Producer();
	const catalog = new Signal<ExtendedCatalog | undefined>({
		hang: { user: { track: TRACK.user }, preview: { track: TRACK.preview } },
	});
	const active = new Signal<Net.Broadcast.Consumer | undefined>(net.consume());
	// Unvalidated producers, standing in for a remote publisher that sends anything.
	const user = new Json.Snapshot.Producer<unknown>({
		track: defined(net.createTrack(TRACK.user, { timescale: Net.Time.Timescale.MILLI })),
	});
	const preview = new Json.Snapshot.Producer<unknown>({
		track: defined(net.createTrack(TRACK.preview, { timescale: Net.Time.Timescale.MILLI })),
	});
	const error = spyOn(console, "error").mockImplementation(() => {});
	const consumed = consume({ out: { catalog, active } } as unknown as Watch.Broadcast);
	try {
		// Each write opens a group at its time, so the writes take distinct ones.
		user.update({ name: "Alice" }, Net.Time.Timestamp.fromMillis(1));
		preview.update({ info: { video: true } }, Net.Time.Timestamp.fromMillis(1));
		await flush();
		expect(consumed.user.name.peek()).toBe("Alice");
		expect(consumed.preview.peek()).toEqual({ video: true });

		// A refused value ends its subscription: the last valid value stays and later ones are never read.
		user.update({ name: 42 }, Net.Time.Timestamp.fromMillis(2));
		await flush();
		expect(error).toHaveBeenCalledTimes(1);
		user.update({ name: "Bob" }, Net.Time.Timestamp.fromMillis(3));
		await flush();
		expect(consumed.user.name.peek()).toBe("Alice");

		// The other track is its own subscription.
		preview.update({ info: { video: false } }, Net.Time.Timestamp.fromMillis(2));
		await flush();
		expect(consumed.preview.peek()).toEqual({ video: false });
	} finally {
		consumed.close();
		error.mockRestore();
		user.finish();
		preview.finish();
		net.close();
	}
});

test("deltas cannot grow a participant's metadata without bound", async () => {
	onTestFinished(new Manual().install().close);
	const net = new Net.Broadcast.Producer();
	const catalog = new Signal<ExtendedCatalog | undefined>({ hang: { user: { track: TRACK.user } } });
	const active = new Signal<Net.Broadcast.Consumer | undefined>(net.consume());
	const track = defined(net.createTrack(TRACK.user, { timescale: Net.Time.Timescale.MILLI }));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const consumed = consume({ out: { catalog, active } } as unknown as Watch.Broadcast);
	let ms = 0;
	const frame = (value: unknown) => ({
		payload: new TextEncoder().encode(JSON.stringify(value)),
		timestamp: Net.Time.Timestamp.fromMillis(++ms),
	});
	try {
		// Each frame is small, and only their sum passes the 64 KiB budget.
		const group = track.appendGroup(frame({ name: "Alice" }));
		for (let i = 0; i < 3; i++) group.writeFrame(frame({ [`pad${i}`]: "x".repeat(20 * 1024) }));
		group.writeFrame(frame({ name: "Bob" }));
		await flush();
		expect(consumed.user.name.peek()).toBe("Bob");
		expect(warn).not.toHaveBeenCalled();

		group.writeFrame(frame({ name: "Mallory", pad3: "x".repeat(20 * 1024) }));
		group.writeFrame(frame({ name: "Mallory" }));
		await flush();
		expect(consumed.user.name.peek()).toBe("Bob");
		expect(warn).toHaveBeenCalledTimes(1);

		// Only that group is lost: the next snapshot is read.
		track.appendGroup(frame({ name: "Carol" })).finish();
		await flush();
		expect(consumed.user.name.peek()).toBe("Carol");
	} finally {
		consumed.close();
		warn.mockRestore();
		net.close();
	}
});

test("metadata past the size limit is not published, and the next value that fits is", async () => {
	onTestFinished(new Manual().install().close);
	const net = new Net.Broadcast.Producer();
	const catalog = new Signal<ExtendedCatalog>({});
	const active = new Signal(net);
	const user = userFields({ name: "Alice" });
	const error = spyOn(console, "error").mockImplementation(() => {});
	const served = serve({ out: { active }, catalog } as unknown as Publish.Broadcast, {
		user,
		preview: new Signal<Preview>({}),
	});
	const consumed = consume({ out: { catalog, active: new Signal(net.consume()) } } as unknown as Watch.Broadcast);
	try {
		await flush();
		expect(consumed.user.name.peek()).toBe("Alice");

		user.avatar.set(`data:,${"x".repeat(64 * 1024)}`);
		await flush();
		expect(error).toHaveBeenCalledTimes(1);
		expect(consumed.user.avatar.peek()).toBeUndefined();

		user.avatar.set("https://example.com/alice.png");
		user.name.set("Bob");
		await flush();
		expect(consumed.user.avatar.peek()).toBe("https://example.com/alice.png");
		expect(consumed.user.name.peek()).toBe("Bob");
	} finally {
		consumed.close();
		served.close();
		error.mockRestore();
		net.close();
	}
});

test("an unrelated catalog update keeps the metadata subscriptions", async () => {
	onTestFinished(new Manual().install().close);
	const net = new Net.Broadcast.Producer();
	const hang = { user: { track: TRACK.user }, preview: { track: TRACK.preview } };
	const catalog = new Signal<ExtendedCatalog | undefined>({ hang });
	const active = new Signal<Net.Broadcast.Consumer | undefined>(net.consume());
	const user = new Json.Snapshot.Producer({
		track: defined(net.createTrack(TRACK.user, { timescale: Net.Time.Timescale.MILLI })),
	});
	const preview = new Json.Snapshot.Producer({
		track: defined(net.createTrack(TRACK.preview, { timescale: Net.Time.Timescale.MILLI })),
	});
	user.update({ name: "Alice" }, Net.Time.Timestamp.fromInstant(Net.Clock.now()));
	preview.update({ info: { video: true } }, Net.Time.Timestamp.fromInstant(Net.Clock.now()));
	const consumed = consume({ out: { catalog, active } } as unknown as Watch.Broadcast);
	const names: (string | undefined)[] = [];
	const previews: Preview[] = [];
	const watcher = new Effect();
	watcher.run((effect) => {
		names.push(effect.get(consumed.user.name));
	});
	watcher.run((effect) => {
		previews.push(effect.get(consumed.preview));
	});
	try {
		await flush();
		expect(names.at(-1)).toBe("Alice");
		const seen = [names.length, previews.length];

		// A new rendition and an app's own entry leave both track names alone.
		const extra = { ...hang, chat: { track: "hang/chat.json" } };
		catalog.set({ video: { renditions: {} }, hang: extra });
		await flush();
		expect([names.length, previews.length]).toEqual(seen);

		// Renaming one track resubscribes only that one.
		const other = defined(net.createTrack("other.json", { timescale: Net.Time.Timescale.MILLI }));
		catalog.set({ hang: { ...hang, user: { track: "other.json" } } });
		await flush();
		expect(names.at(-1)).toBeUndefined();
		expect(previews.length).toBe(seen[1]);
		other.close();
	} finally {
		watcher.close();
		consumed.close();
		user.finish();
		preview.finish();
		net.close();
	}
});

test("a malformed hang catalog section is refused as absent", async () => {
	const net = new Net.Broadcast.Producer();
	const catalog = new Signal<ExtendedCatalog | undefined>(
		JSON.parse('{"hang":{"user":{"track":5},"preview":"hang/preview.json"}}'),
	);
	const active = new Signal<Net.Broadcast.Consumer | undefined>(net.consume());
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const consumed = consume({ out: { catalog, active } } as unknown as Watch.Broadcast);
	try {
		await flush();
		expect(consumed.user.name.peek()).toBeUndefined();
		expect(consumed.preview.peek()).toEqual({});
		expect(warn).toHaveBeenCalledTimes(1);
	} finally {
		consumed.close();
		warn.mockRestore();
		net.close();
	}
});

test("replacing the active broadcast with the same catalog drops old metadata and chat", async () => {
	const clock = new Manual().install();
	function publisher() {
		const net = new Net.Broadcast.Producer();
		const reader = net.consume();
		const userTrack = defined(net.createTrack(TRACK.user, { timescale: Net.Time.Timescale.MILLI }));
		const user = new Json.Snapshot.Producer({ track: userTrack });
		const previewTrack = defined(net.createTrack(TRACK.preview, { timescale: Net.Time.Timescale.MILLI }));
		const preview = new Json.Snapshot.Producer({ track: previewTrack });
		const chat = Chat.Producer.create(net);
		return {
			reader,
			chat,
			update(name: string, video: boolean) {
				user.update({ name }, Json.next(userTrack, Net.Time.Timestamp.fromInstant(Net.Clock.now())));
				preview.update(
					{ info: { video } },
					Json.next(previewTrack, Net.Time.Timestamp.fromInstant(Net.Clock.now())),
				);
			},
			close() {
				chat.close();
				user.finish();
				preview.finish();
				reader.close();
				net.close();
			},
		};
	}
	const old = publisher();
	const replacement = publisher();
	const active = new Signal(old.reader);
	const catalog = new Signal({ hang: { user: { track: TRACK.user }, preview: { track: TRACK.preview } } });
	const metadata = consume({ out: { active, catalog } } as unknown as Watch.Broadcast);
	let chat = Chat.Consumer.subscribe(active.peek());
	try {
		old.update("Alice", true);
		old.chat.send("old");
		expect((await chat.next())?.value).toEqual({ checkpoint: { index: 0, records: ["old"] } });
		await flush();
		expect(metadata.user.name.peek()).toBe("Alice");
		expect(metadata.preview.peek()).toEqual({ video: true });

		active.set(replacement.reader);
		// Chat subscriptions belong to the application, independently of consume().
		chat.close();
		chat = Chat.Consumer.subscribe(active.peek());
		await flush();
		expect(metadata.user.name.peek()).toBeUndefined();
		expect(metadata.preview.peek()).toEqual({});
		old.update("stale", true);
		old.chat.send("stale");
		await flush();
		expect(metadata.user.name.peek()).toBeUndefined();
		expect(metadata.preview.peek()).toEqual({});

		replacement.update("Bob", false);
		replacement.chat.send("new");
		expect((await chat.next())?.value).toEqual({ checkpoint: { index: 0, records: ["new"] } });
		await flush();
		expect(metadata.user.name.peek()).toBe("Bob");
		expect(metadata.preview.peek()).toEqual({ video: false });
	} finally {
		chat.close();
		metadata.close();
		old.close();
		replacement.close();
		clock.close();
	}
});
