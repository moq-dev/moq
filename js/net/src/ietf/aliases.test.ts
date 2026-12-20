import { expect, onTestFinished, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { DuplicateTrackAlias, RetiredTrackAlias, SharedTrackAlias, TrackAliases } from "./aliases.ts";

test("waits for the control message that establishes an alias", async () => {
	onTestFinished(new Manual().install().close);
	const aliases = new TrackAliases<object>();
	const track = {};
	const pending = aliases.get(7n);

	aliases.set(7n, track, { broadcast: "cam", name: "video" });

	expect(await pending).toBe(track);
});

test("resolves every subgroup waiting for the same alias", async () => {
	onTestFinished(new Manual().install().close);
	const aliases = new TrackAliases<object>();
	const track = {};
	const pending = [aliases.get(7n), aliases.get(7n)];

	aliases.set(7n, track, { broadcast: "cam", name: "video" });

	expect(await Promise.all(pending)).toEqual([track, track]);
});

test("rejects an alias used by two active tracks", () => {
	const aliases = new TrackAliases<object>();
	aliases.set(7n, {}, { broadcast: "cam", name: "video" });

	expect(() => aliases.set(7n, {}, { broadcast: "cam", name: "audio" })).toThrow(DuplicateTrackAlias);
});

// A track name may contain the separator a broadcast path uses, so identity has to keep the
// two apart: "a" + "b/c" and "a/b" + "c" are different tracks, and a publisher pointing one
// live alias at both is the collision section 11.1 makes fatal, not legal sharing.
test("a track name containing a slash does not collide with a longer namespace", () => {
	const aliases = new TrackAliases<object>();
	aliases.set(7n, {}, { broadcast: "a", name: "b/c" });

	expect(() => aliases.set(7n, {}, { broadcast: "a/b", name: "c" })).toThrow(DuplicateTrackAlias);
});

// Draft-22 section 3.1.3 lets a publisher give several subscriptions to one track the same
// alias. We cannot demux that, but it is a legal choice: failing the session over it would
// drop every other broadcast on the connection.
test("sharing an alias across subscriptions to one track is not fatal", () => {
	const aliases = new TrackAliases<object>();
	aliases.set(7n, {}, { broadcast: "cam", name: "video" });

	expect(() => aliases.set(7n, {}, { broadcast: "cam", name: "video" })).toThrow(SharedTrackAlias);
});

// Metadata keyed by an alias (the track's timescale) must only be torn down by whoever
// still owns the binding, so retirement reports ownership rather than returning void.
test("retire reports whether the caller still owned the alias", () => {
	const aliases = new TrackAliases<object>();
	const owner = {};
	aliases.set(7n, owner, { broadcast: "cam", name: "video" });

	expect(aliases.retire(7n, {})).toBe(false);
	expect(aliases.retire(7n, owner)).toBe(true);
});

test("does not let stale cleanup retire a reused alias", async () => {
	const aliases = new TrackAliases<object>();
	const active = {};
	aliases.set(7n, active, { broadcast: "cam", name: "video" });

	aliases.retire(7n, {});

	expect(await aliases.get(7n)).toBe(active);
});

// A cancelled subscription leaves its alias behind, so the groups the publisher is still
// sending are discarded at once instead of waiting out the timeout (draft-22 section 3.1.3).
test("a retired alias rejects late groups immediately", async () => {
	const aliases = new TrackAliases<object>();
	const track = {};
	aliases.set(7n, track, { broadcast: "cam", name: "video" });
	aliases.retire(7n, track);

	await expect(aliases.get(7n)).rejects.toBeInstanceOf(RetiredTrackAlias);
});

// A SUBSCRIBE_OK refused before its alias was bound leaves groups that overtook it waiting; the
// refusal rejects them and later ones at once, so a reuse of the alias never inherits them, while
// a binding another subscription holds stays.
test("a refused alias rejects waiting and late groups, but keeps a live binding", async () => {
	onTestFinished(new Manual().install().close);
	const aliases = new TrackAliases<object>();
	const track = { broadcast: "cam", name: "video" };
	const waiting = aliases.get(7n);
	aliases.refuse(7n, track);
	await expect(waiting).rejects.toBeInstanceOf(RetiredTrackAlias);
	await expect(aliases.get(7n)).rejects.toBeInstanceOf(RetiredTrackAlias);

	const kept = {};
	aliases.set(8n, kept, track);
	aliases.refuse(8n, track);
	expect(await aliases.get(8n)).toBe(kept);
});

// The publisher may point a retired alias at a new track, so a later SUBSCRIBE_OK
// reclaims it rather than colliding with the tombstone.
test("a later subscribe reclaims a retired alias", async () => {
	const aliases = new TrackAliases<object>();
	const old = {};
	aliases.set(7n, old, { broadcast: "cam", name: "video" });
	aliases.retire(7n, old);

	const fresh = {};
	aliases.set(7n, fresh, { broadcast: "cam", name: "video" });

	expect(await aliases.get(7n)).toBe(fresh);
});

// Subscribing to a track again forgets its tombstone, so a publisher that reuses the alias
// (draft-22 section 3.1.3) can have its first group beat the SUBSCRIBE_OK. Another track's
// tombstone still drops its stragglers at once.
test("a resubscribe lets a reused alias beat its SUBSCRIBE_OK", async () => {
	onTestFinished(new Manual().install().close);
	const aliases = new TrackAliases<object>();
	const catalog = { broadcast: "demo", name: "catalog.json" };
	const old = {};
	aliases.set(0n, old, catalog);
	aliases.retire(0n, old);
	const video = {};
	aliases.set(1n, video, { broadcast: "demo", name: "video" });
	aliases.retire(1n, video);

	aliases.resubscribe(catalog);

	const early = aliases.get(0n);
	const fresh = {};
	aliases.set(0n, fresh, catalog);
	expect(await early).toBe(fresh);
	await expect(aliases.get(1n)).rejects.toBeInstanceOf(RetiredTrackAlias);
});

// Tombstones are bounded: a session churning through subscriptions must not accumulate
// one entry per alias it ever used.
test("retired aliases are capped", async () => {
	const clock = new Manual();
	const installed = clock.install();
	using _clock = { [Symbol.dispose]: () => installed.close() };
	const aliases = new TrackAliases<object>();

	for (let i = 0n; i < 74n; i++) {
		const track = {};
		aliases.set(i, track, { broadcast: "cam", name: "video" });
		aliases.retire(i, track);
	}

	// The oldest tombstones are forgotten, so they fall back to the unknown-alias wait.
	const forgotten = aliases.get(0n).catch((error: unknown) => error);
	await clock.advance(Duration.millis(1000));
	expect(await forgotten).toHaveProperty("message", "unknown track alias: 0");
	await expect(aliases.get(73n)).rejects.toBeInstanceOf(RetiredTrackAlias);
});
