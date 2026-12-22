import { expect, spyOn, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { type Getter, Signal } from "@moq/signals";
import { type Grant, Handle } from "./auth.ts";
import { AuthSession, enforceGrant, renewCarried } from "./auth_session.ts";
import { GrantView, Tally } from "./auth_tally.ts";
import { Held } from "./connection/tokens.ts";
import * as Path from "./path.ts";
import { fakeTransport } from "./transport.test-util.ts";

/** How many reactions `run` attached to each promise, by `then` on it. */
async function reactions(run: () => Promise<void>): Promise<number[]> {
	const then = Promise.prototype.then;
	const counts = new Map<Promise<unknown>, number>();
	// biome-ignore lint/suspicious/noThenProperty: counts reactions on every promise.
	Promise.prototype.then = function (this: Promise<unknown>, ...args: Parameters<typeof then>) {
		counts.set(this, (counts.get(this) ?? 0) + 1);
		return then.apply(this, args);
	} as typeof then;
	try {
		await run();
	} finally {
		// biome-ignore lint/suspicious/noThenProperty: restores the original.
		Promise.prototype.then = then;
	}
	return [...counts.values()];
}

test.each([2, 64])("churn over %i live broadcasts leaves no reaction behind per change", async (live) => {
	const everything = new Path.Prefixes([Path.Prefix.parse("")]);
	const counts = await reactions(async () => {
		const { promise: closed, resolve: close } = Promise.withResolvers<WebTransportCloseInfo>();
		const quic = fakeTransport({ closed, close: () => {} });
		const advertised = new Signal<ReadonlyMap<Path.Valid, unknown> | undefined>(new Map());
		const grant = new Signal<Grant | undefined>({ publish: everything, subscribe: everything });
		const enforcing = enforceGrant({ quic, advertised, grant, setupAnswered: Promise.resolve() });
		// A live table that keeps changing: one broadcast swaps out per update.
		for (let i = 0; i < 1_000; i++) {
			advertised.set(new Map(Array.from({ length: live }, (_, j) => [Path.from(`live/${i + j}`), i])));
			await yieldNow();
		}
		close({});
		await enforcing;
	});
	expect(Math.max(...counts)).toBeLessThan(10);
});

test("a session that closes during an authorization wait ends enforcement without closing it again", async () => {
	const { promise: closed, resolve: close } = Promise.withResolvers<WebTransportCloseInfo>();
	const quic = fakeTransport({ closed });
	using reported = spyOn(console, "error").mockImplementation(() => {});
	// Nothing granted yet, and an authorization that is never answered.
	const grant = new Signal<Grant | undefined>({ publish: new Path.Prefixes(), subscribe: new Path.Prefixes() });
	const table = new Signal<ReadonlyMap<Path.Valid, unknown> | undefined>(new Map([[Path.from("live"), 0]]));
	// Counts the change callbacks the enforcer holds on the table, which must go with it.
	let registered = 0;
	const advertised = {
		peek: () => table.peek(),
		changed: (fn: (value: ReadonlyMap<Path.Valid, unknown> | undefined) => void) => {
			registered++;
			const dispose = table.changed(fn);
			return () => {
				registered--;
				dispose();
			};
		},
	} as unknown as Getter<ReadonlyMap<Path.Valid, unknown> | undefined>;
	let waiting = 0;
	const auth = {
		ready: (_path: Path.Valid, _direction: string, { signal }: { signal?: AbortSignal } = {}) =>
			new Promise<boolean>((_, reject) => {
				waiting++;
				signal?.addEventListener("abort", () => reject(signal.reason), { once: true });
			}),
	} as unknown as AuthSession;

	let done = false;
	const enforcing = enforceGrant({ quic, advertised, grant, setupAnswered: Promise.resolve(), auth }).then(() => {
		done = true;
	});
	for (let i = 0; i < 10 && waiting === 0; i++) await yieldNow();
	expect(waiting).toBe(1);

	close({});
	for (let i = 0; i < 10 && !done; i++) await yieldNow();
	expect(done).toBe(true);
	expect(reported).not.toHaveBeenCalled();
	await enforcing;
	expect(registered).toBe(0);
});

test("a session close that releases an authorization wait judges nothing", async () => {
	const { promise: closed, resolve: close } = Promise.withResolvers<WebTransportCloseInfo>();
	const quic = fakeTransport({ closed });
	using reported = spyOn(console, "error").mockImplementation(() => {});
	const grant = new Signal<Grant | undefined>({
		publish: new Path.Prefixes([Path.Prefix.parse("baz")]),
		subscribe: new Path.Prefixes(),
	});
	const advertised = new Signal<ReadonlyMap<Path.Valid, unknown> | undefined>(new Map([[Path.from("foo/bar"), 0]]));
	// The session's close drops its pending tokens, which releases the wait before the
	// enforcer hears of the transport's close.
	let isClosed = false;
	const { promise: released, resolve: release } = Promise.withResolvers<boolean>();
	let waiting = 0;
	const auth = {
		get isClosed() {
			return isClosed;
		},
		ready: () => {
			waiting++;
			return released;
		},
	} as unknown as AuthSession;

	const enforcing = enforceGrant({ quic, advertised, grant, setupAnswered: Promise.resolve(), auth });
	for (let i = 0; i < 10 && waiting === 0; i++) await yieldNow();
	expect(waiting).toBe(1);

	isClosed = true;
	release(true);
	await enforcing;
	expect(reported).not.toHaveBeenCalled();
	close({});
});

/** A token change renews what a moq-transport session's requests carry, unless its URL pinned its own. */
test("a token change renews the carried credential unless the URL pinned it", () => {
	const text = (session: AuthSession) => {
		const token = session.sessionCredential.peek();
		return token && new TextDecoder().decode(token);
	};
	const none = { publish: new Path.Prefixes(), subscribe: new Path.Prefixes() };
	const dialed = (pinned: boolean) => {
		const handle = new Handle();
		const session = new AuthSession({ requests: true, peerGrant: none, handle });
		session.carry(new TextEncoder().encode("first"), pinned);
		renewCarried(handle, "second");
		const carried = text(session);
		session.close();
		return carried;
	};
	expect(dialed(false)).toBe("second");
	expect(dialed(true)).toBe("first");

	// moq-lite requests carry no token.
	const lite = new AuthSession({ peerGrant: none });
	lite.carry(new TextEncoder().encode("first"), false);
	expect(lite.sessionCredential.peek()).toBeUndefined();
	lite.close();
});

test("changing extras while draining leaves the carried primary pending", async () => {
	const handle = new Handle();
	let draining = false;
	const peerGrant = { publish: new Path.Prefixes(), subscribe: new Path.Prefixes() };
	const session = new AuthSession({ requests: true, peerGrant, handle, draining: () => draining });
	const held = new Held(handle, { url: new URL("https://relay.example"), connection: "old" });
	held.update(["replacement"], true);
	await yieldNow();
	draining = true;
	held.update(["replacement", "extra"], true);
	expect(held.verdict("replacement")).toBeUndefined();
	expect(held.status("replacement")?.verdict).toBeUndefined();
	session.close();
});

test("an unanswered session leaves an absent handle grant quiet", async () => {
	const handle = new Handle();
	let changes = 0;
	const stop = handle.grant.subscribe(() => changes++);
	const session = new AuthSession({
		handle,
		peerGrant: { publish: new Path.Prefixes(), subscribe: new Path.Prefixes() },
	});
	await yieldNow();
	expect(changes).toBe(0);
	session.close();
	await yieldNow();
	expect(changes).toBe(0);
	stop();
});

test("a grant shrinking during authorization does not invalidate a sibling admitted in the same table", async () => {
	const { promise: closed, resolve: close } = Promise.withResolvers<WebTransportCloseInfo>();
	const quic = fakeTransport({ closed });
	using reported = spyOn(console, "error").mockImplementation(() => {});
	const advertised = new Signal(
		new Map([
			[Path.from("pending"), 0],
			[Path.from("live"), 0],
		]),
	);
	const grant = new Tally();
	const before = { publish: new Path.Prefixes([Path.Prefix.parse("live")]), subscribe: new Path.Prefixes() };
	const after = { publish: new Path.Prefixes([Path.Prefix.parse("pending")]), subscribe: new Path.Prefixes() };
	grant.replace(undefined, before);
	const view = new GrantView(() => grant);
	const auth = {
		ready: async (path: Path.Valid) => {
			if (path !== "pending") return false;
			grant.replace(before, after);
			view.revision.set(1);
			return true;
		},
	} as unknown as AuthSession;
	const enforcing = enforceGrant({ quic, advertised, grant: view, setupAnswered: Promise.resolve(), auth });
	await yieldNow();
	close({});
	await enforcing;
	expect(reported).not.toHaveBeenCalled();
});
