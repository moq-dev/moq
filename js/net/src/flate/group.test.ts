import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { StreamCode } from "../error.ts";
import { Producer as Group } from "../group.ts";
import { hooks } from "../internal.ts";
import { Timestamp } from "../time.ts";
import { Producer as Track } from "../track.ts";
import { Decoder } from "./decoder.ts";
import { Encoder } from "./encoder.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const payload = new TextEncoder().encode("one shared compression window ".repeat(100));

test("synchronous writers store slices; plain readers share one charged inflated copy", async () => {
	const track = new Track("compressed", { compression: "deflate" });
	const group = hooks.appendNext(track);
	const first = group.mirror();
	const second = group.mirror();
	const raw = group.mirror();
	group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
	group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
	group.finish();
	const stored = hooks.groupCacheBytes(group);
	expect(stored).toBeLessThan(payload.length);
	const inflating = spyOn(Decoder.prototype, "frame");
	try {
		const slice = await hooks.readGroupFrame(raw, true);
		expect(slice?.inflated).toBe(payload.length);
		expect(inflating).toHaveBeenCalledTimes(0);
		const a = await first.readFrame();
		const b = await second.readFrame();
		expect(a?.payload).toBe(b?.payload);
		expect(a?.payload).toEqual(payload);
		expect(inflating).toHaveBeenCalledTimes(1);
		expect(hooks.groupCacheBytes(group)).toBe(stored + payload.length);
		await first.readFrame();
		await second.readFrame();
		expect(inflating).toHaveBeenCalledTimes(2);
	} finally {
		inflating.mockRestore();
		track.finish();
		track.close();
	}
});

test("received slices are forwarded byte-for-byte and exact declarations fail all plain readers", async () => {
	const group = new Group(0n);
	hooks.bindGroupCompression(group, true);
	const slice = new Encoder().frame(payload);
	hooks.writeGroupFrame(group, { payload: slice, timestamp: Timestamp.unscaled(0n) }, payload.length + 1);
	group.finish();
	const raw = await hooks.readGroupFrame(group.mirror(), true);
	expect(raw?.frame.payload).toBe(slice);
	const bad = group.mirror();
	await expect(bad.readFrame()).rejects.toThrow(/declared size/);
	expect(bad.closed.peek()).toBeInstanceOf(Error);
	await expect(group.mirror().readFrame()).rejects.toThrow(/declared size/);
});

test("a slice that fails to decode fails its open group, which takes no more frames", async () => {
	const group = new Group(0n);
	hooks.bindGroupCompression(group, true);
	const raw = group.consume();
	const slice = new Encoder().frame(payload);
	hooks.writeGroupFrame(group, { payload: slice, timestamp: Timestamp.unscaled(0n) }, payload.length + 1);
	await expect(group.consume().readFrame()).rejects.toThrow(/declared size/);
	expect(group.closed.peek()).toBeInstanceOf(Error);
	expect(() =>
		hooks.writeGroupFrame(group, { payload: slice, timestamp: Timestamp.unscaled(0n) }, payload.length),
	).toThrow();
	await expect(raw.readFrame()).rejects.toThrow(/declared size/);
});

test("shedding a received compressed tail inflates nothing it drops", async () => {
	const bytes = new Uint8Array(1024 * 1024).fill(42);
	const budget = 32 * 1024 * 1024;
	const encoder = new Encoder();
	// Reuse the same dictionary-dependent stream for both reader modes.
	const slices = Array.from({ length: budget / bytes.length + 4 }, () => encoder.frame(bytes));
	const last = encoder.frame(bytes);
	const inflated = spyOn(Decoder.prototype, "frame");
	const skipped = spyOn(Decoder.prototype, "skip");
	try {
		for (const readPlain of [false, true]) {
			inflated.mockClear();
			const group = new Group(0n);
			hooks.bindGroupCompression(group, true);
			const raw = group.consume();
			const plain = readPlain ? group.consume() : undefined;
			const slow = group.consume();
			for (const slice of slices) {
				hooks.writeGroupFrame(group, { payload: slice, timestamp: Timestamp.unscaled(0n) }, bytes.length);
				const frame = await hooks.readGroupFrame(raw, true);
				expect(frame?.frame.payload).toBe(slice);
				if (plain) expect((await plain.readFrame())?.payload).toEqual(bytes);
				expect(hooks.groupCacheBytes(group)).toBeLessThanOrEqual(budget);
			}
			await expect(slow.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
			hooks.writeGroupFrame(group, { payload: last, timestamp: Timestamp.unscaled(0n) }, bytes.length);
			// A plain reader that kept up reads on. One arriving after the slices went builds on them.
			if (plain) expect((await plain.readFrame())?.payload).toEqual(bytes);
			else await expect(raw.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
			expect(inflated).toHaveBeenCalledTimes(readPlain ? slices.length + 1 : 0);
			expect(skipped).toHaveBeenCalledTimes(0);
			group.finish();
			// The stored slices still reach a reader that takes them.
			if (plain) expect((await hooks.readGroupFrame(raw, true))?.frame.payload).toBe(last);
		}
	} finally {
		inflated.mockRestore();
		skipped.mockRestore();
	}
});

test("empty frames preserve the window", async () => {
	const track = new Track("compressed", { compression: "deflate" });
	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
	group.writeFrame({ payload: new Uint8Array(), timestamp: Timestamp.unscaled(group.start) });
	const reader = group.mirror();
	group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
	group.finish();
	for (const expected of [payload, new Uint8Array(), payload])
		expect((await reader.readFrame())?.payload).toEqual(expected);
	track.finish();
	track.close();
});

test("a cut compressed group preserves its committed frames before returning its error", async () => {
	const track = new Track("compressed", { compression: "deflate" });
	const group = hooks.appendNext(track);
	const reader = group.mirror();
	group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
	const cut = new Error("cut");
	hooks.abortGroup(group, cut);
	expect((await reader.readFrame())?.payload).toEqual(payload);
	await expect(reader.readFrame()).rejects.toThrow(cut);
	track.finish();
	track.close();
});

test("a shared plain read cannot change a later synchronous write's admission", async () => {
	const track = new Track("compressed", { compression: "deflate" });
	const group = hooks.appendNext(track);
	const reader = group.mirror();
	const size = 32 * 1024 * 1024;
	group.writeFrame({ payload: new Uint8Array(size), timestamp: Timestamp.unscaled(group.start) });
	expect((await reader.readFrame())?.payload.length).toBe(size);
	// The plain-byte budget is full, but another empty frame still fits, regardless of readers.
	expect(() =>
		group.writeFrame({ payload: new Uint8Array(), timestamp: Timestamp.unscaled(group.start) }),
	).not.toThrow();
	group.finish();
	expect((await reader.readFrame())?.payload.length).toBe(0);
	track.finish();
	track.close();
});

test("refresh measures stored slices without inflating a compressed group", () => {
	const track = new Track("compressed", { compression: "deflate" });
	const group = hooks.appendNext(track);
	const payload = Uint8Array.from({ length: 1024 }, (_, index) => index % 251);
	for (let index = 0; index < 3; index++) group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
	const inflating = spyOn(Decoder.prototype, "frame");
	try {
		expect(hooks.overRefresh(group, 1)).toBe(false);
		expect(inflating).toHaveBeenCalledTimes(0);
	} finally {
		inflating.mockRestore();
		group.finish();
		track.finish();
		track.close();
	}
});
