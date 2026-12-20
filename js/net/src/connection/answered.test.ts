import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Signal } from "@moq/signals";
import { Handle, type Request, Unsupported } from "../auth.ts";
import { SessionCode, SessionError } from "../error.ts";
import * as Ietf from "../ietf/index.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair, type MockTransport, manual, settlesWithin, waitFor } from "../mock.ts";
import * as Path from "../path.ts";
import { wireOf } from "../wire.ts";
import { accept as acceptSession, connect } from "./index.ts";
import { Connection } from "./pool.ts";
import { Reload } from "./reload.ts";
import { heldOf, Verdict } from "./tokens.ts";

const URL_ = new URL("https://example.com/");
const DELAY = { initial: Duration.millis(1), multiplier: 2, max: Duration.millis(1), timeout: null };

/** The token a server's request carries as text, where the connection's own credential is "connection". */
function named(request: Request): string {
	return request.token.byteLength === 0 ? "connection" : new TextDecoder().decode(request.token);
}

/** Grants everything and refuses nothing. */
const GRANT = { publish: Path.Prefixes.all(), subscribe: new Path.Prefixes() };

/**
 * A lite-07 relay that answers each token itself: `decide` accepts or rejects the request, and
 * may hold it, such as a token a test answers later.
 */
function relay(decide: (token: string, request: Request) => void) {
	const stub = function StubWebTransport(target: string | URL) {
		const pair = createMockTransportPair(Lite.ALPN_07);
		void acceptSession({ transport: pair.server, url: new URL(target) }).then(async (session) => {
			const requests = session.auth.requests();
			for (;;) {
				const request = await requests.next();
				if (!request) break;
				decide(named(request), request);
			}
		});
		return pair.client;
	};
	return stub as unknown as typeof WebTransport;
}

/**
 * A lite-06 relay, which has no AUTH: it accepts any credential but `refused`, whose session it
 * closes once `release` resolves, before its SETUP. `dials` counts the dials, and `served` holds
 * the server side of each session it accepted.
 */
function closing(refused: string, release: Promise<void>) {
	const served: MockTransport[] = [];
	const dials = new Signal(0);
	const stub = function StubWebTransport(target: string | URL) {
		dials.update((n) => n + 1);
		const pair = createMockTransportPair(Lite.ALPN_06);
		const url = new URL(target);
		if (url.searchParams.get("jwt") === refused) {
			void release.then(() => pair.server.close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" }));
		} else {
			served.push(pair.server);
			void acceptSession({ transport: pair.server, url });
		}
		return pair.client;
	};
	return { dials, served, stub: stub as unknown as typeof WebTransport };
}

function loop(versions: string[], tokens: Signal<readonly string[]>) {
	return new Reload({ url: URL_, versions, websocket: { enabled: false }, tokens, backoff: DELAY });
}

/** Whether `promise` rejected with a session close of `code`, once everything pending has run. */
async function refusal(promise: Promise<unknown>): Promise<SessionError | undefined> {
	try {
		await promise;
	} catch (err) {
		return err instanceof SessionError ? err : undefined;
	}
	return undefined;
}

/** Whether `promise` rejected, once everything pending has run. */
async function rejection(promise: Promise<unknown>): Promise<void> {
	let rejected = false;
	try {
		await promise;
	} catch {
		rejected = true;
	}
	expect(rejected).toBe(true);
}

test("a set granted in band answers, and a later set the peer refuses answers with its refusal", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	globalThis.WebTransport = relay((token, request) => {
		if (token === "revoked") request.reject(SessionCode.Unauthorized, "no");
		else request.accept(GRANT);
	});
	const tokens = new Signal<readonly string[]>(["connection", "a"]);
	const reload = loop(["moq-lite-07"], tokens);
	try {
		await clock.drive(reload.answered());

		tokens.set(["connection", "revoked"]);
		const err = await clock.drive(refusal(reload.answered()));
		expect(err?.code).toBe(SessionCode.Unauthorized);
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a close that refuses the connection credential answers a session without AUTH", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	const { promise: release, resolve } = Promise.withResolvers<void>();
	const { dials, served, stub } = closing("old", release);
	globalThis.WebTransport = stub;
	const tokens = new Signal<readonly string[]>(["ok"]);
	const reload = loop(["moq-lite-06"], tokens);
	try {
		// The server's SETUP accepts the first credential, so the refusing session's close is
		// retried rather than ending the URL.
		await clock.drive(waitFor(reload.established, (established) => established !== undefined));
		// Swapped while no session is live, so no session takes it in band.
		served[0]?.close({ closeCode: 0, reason: "restart" });
		await clock.drive(waitFor(reload.established, (established) => established === undefined));
		tokens.set(["old"]);
		await clock.drive(waitFor(dials, (n) => n >= 2));
		await clock.advance(Duration.millis(10));
		const waiting = refusal(reload.answered());
		resolve();
		const err = await clock.drive(waiting);
		expect(err?.code).toBe(SessionCode.Unauthorized);

		// The replacement is accepted by the server's SETUP, which is the answer without AUTH.
		tokens.set(["new"]);
		await clock.drive(reload.answered());
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a credential in the URL is judged for each dial like a token", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	const dialed: URL[] = [];
	const served: MockTransport[] = [];
	// What the relay's own auth was asked: the connection's credential, which it takes from the URL.
	const asked: string[] = [];
	// A relay that reads its credential from the URL and refuses "revoked" in band.
	globalThis.WebTransport = function StubWebTransport(target: string | URL) {
		const url = new URL(target);
		dialed.push(url);
		const pair = createMockTransportPair(Lite.ALPN_07);
		served.push(pair.server);
		void acceptSession({ transport: pair.server, url }).then(async (session) => {
			const requests = session.auth.requests();
			for (;;) {
				const request = await requests.next();
				if (!request) break;
				asked.push(named(request));
				if (url.searchParams.get("auth") === "revoked") {
					request.reject(SessionCode.Unauthorized, "no");
					pair.server.close({ closeCode: SessionCode.Unauthorized, reason: "no" });
				} else request.accept(GRANT);
			}
		});
		return pair.client;
	} as unknown as typeof WebTransport;
	const tokens = new Signal<readonly string[]>(["first"]);
	const reload = new Reload({
		url: URL_,
		versions: ["moq-lite-07"],
		websocket: { enabled: false },
		tokens,
		urlAuth: true,
		backoff: DELAY,
	});
	try {
		await clock.drive(reload.answered());
		expect(dialed[0]?.searchParams.get("auth")).toBe("first");
		expect(dialed[0]?.searchParams.has("jwt")).toBe(false);
		// The configured URL stays the key, so a new credential never starts another sequence.
		expect(reload.url.peek()?.href).toBe(URL_.href);

		// A replacement while the session lives waits for the next dial, and rides no AUTH stream
		// to a relay that takes no token of its own.
		tokens.set(["rotated"]);
		let settled = false;
		const settle = () => {
			settled = true;
		};
		void reload.answered().then(settle, settle);
		await clock.advance(Duration.millis(10));
		expect(asked).toEqual(["connection"]);
		expect(settled).toBe(false);

		// The relay drops the session; the redial presents the replacement, which it refuses.
		served[0]?.close({ closeCode: 0, reason: "restart" });
		await clock.drive(waitFor(reload.established, (established) => established === undefined));
		tokens.set(["revoked"]);
		const err = await clock.drive(refusal(reload.answered()));
		expect(err?.code).toBe(SessionCode.Unauthorized);
		expect(dialed.at(-1)?.searchParams.get("auth")).toBe("revoked");

		// The loop is still live, and the next credential is judged on its own.
		tokens.set(["second"]);
		await clock.drive(reload.answered());
		expect(dialed.at(-1)?.searchParams.get("auth")).toBe("second");
		expect(reload.error.peek()).toBeUndefined();
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a lite-07 session up past the healthy bar without an AUTH_OK never reads as connected", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	const held = new Signal<readonly Request[]>([]);
	globalThis.WebTransport = relay((_token, request) => held.update((requests) => [...requests, request]));
	const reload = loop(["moq-lite-07"], new Signal<readonly string[]>([]));
	const statuses: string[] = [];
	const unsubscribe = reload.status.subscribe((status) => statuses.push(status));
	try {
		const [credential] = await clock.drive(waitFor(held, (requests) => requests.length > 0));
		// Uptime stands in for an answer only on moq-lite 03/04, which have none.
		await clock.advance(Duration.millis(5000));
		expect(statuses).not.toContain("connected");
		expect(reload.established.peek()).toBeUndefined();

		credential?.accept(GRANT);
		await clock.drive(waitFor(reload.status, (status) => status === "connected"));
		expect(reload.established.peek()).toBeDefined();
	} finally {
		unsubscribe();
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a kept credential counts only once the peer refuses it", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	const issued: { revoke(code: SessionCode, reason: string): void }[] = [];
	globalThis.WebTransport = relay((token, request) => {
		const grant = request.accept(GRANT);
		if (token === "connection") issued.push(grant);
	});
	const tokens = new Signal<readonly string[]>(["connection", "a", "b"]);
	const reload = loop(["moq-lite-07"], tokens);
	try {
		await clock.drive(reload.answered());

		// Nothing new to grant, and the credential still stands.
		tokens.set(["connection", "a"]);
		await clock.drive(reload.answered());

		issued[0]?.revoke(SessionCode.Unauthorized, "removed");
		const session = reload.established.peek();
		if (!session) throw new Error("not connected");
		await clock.drive(waitFor(wireOf(session).auth.credential, (verdict) => verdict instanceof Error));
		tokens.set(["connection"]);
		const err = await clock.drive(refusal(reload.answered()));
		expect(err?.code).toBe(SessionCode.Unauthorized);
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a kept credential the peer ends cleanly after granting it refuses the next set", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	const issued: { close(): void }[] = [];
	globalThis.WebTransport = relay((token, request) => {
		const grant = request.accept(GRANT);
		if (token === "connection") issued.push(grant);
	});
	const tokens = new Signal<readonly string[]>(["connection", "a"]);
	const reload = loop(["moq-lite-07"], tokens);
	try {
		await clock.drive(reload.answered());

		issued[0]?.close();
		const session = reload.established.peek();
		if (!session) throw new Error("not connected");
		await clock.drive(waitFor(wireOf(session).auth.credential, (verdict) => verdict instanceof Error));

		// The set keeps the dropped credential, so it is refused rather than answered by "b" alone.
		tokens.set(["connection", "b"]);
		await clock.drive(rejection(reload.answered()));
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a set replaced before its answer moves the wait to the replacement", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	globalThis.WebTransport = relay((token, request) => {
		// "slow" is never answered.
		if (token !== "slow") request.accept(GRANT);
	});
	const tokens = new Signal<readonly string[]>(["connection"]);
	const reload = loop(["moq-lite-07"], tokens);
	try {
		await clock.drive(reload.answered());

		tokens.set(["connection", "slow"]);
		let answered = false;
		const waiting = reload.answered().then(() => {
			answered = true;
		});
		await clock.advance(Duration.millis(10));
		expect(answered).toBe(false);

		tokens.set(["connection", "fast"]);
		await clock.drive(waiting);
		expect(answered).toBe(true);
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a connection answers once its loop ends with the abort's error", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	globalThis.WebTransport = relay((token, request) => {
		if (token !== "slow") request.accept(GRANT);
	});
	const tokens = new Signal<readonly string[]>(["connection", "slow"]);
	const connection = new Connection({
		url: URL_,
		versions: ["moq-lite-07"],
		websocket: { enabled: false },
		tokens,
		backoff: DELAY,
	});
	try {
		await clock.advance(Duration.millis(10));
		const waiting = refusal(connection.answered());
		connection.auth.peek()?.abort(new SessionError(SessionCode.Unauthorized));
		const err = await clock.drive(waiting);
		expect(err?.code).toBe(SessionCode.Unauthorized);
	} finally {
		connection.close();
		globalThis.WebTransport = original;
	}
});

test("a first dial the peer refuses answers with its failure", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	// Closed before the handshake finishes, so the dial never yields a session.
	globalThis.WebTransport = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_06);
		pair.server.close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
		return pair.client;
	} as unknown as typeof WebTransport;
	const reload = loop(["moq-lite-06"], new Signal<readonly string[]>(["old", "extra"]));
	try {
		const err = await clock.drive(refusal(reload.answered()));
		expect(err?.code).toBe(SessionCode.Unauthorized);
		// The refusal answers the connection credential that dial carried, and nothing else.
		const old = reload.watch("old").peek();
		expect(old.verdict).toBeInstanceOf(SessionError);
		expect((old.verdict as SessionError).code).toBe(SessionCode.Unauthorized);
		expect(old.grant).toBeUndefined();
		expect(reload.watch("extra").peek().verdict).toBeUndefined();
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("releasing a connection that holds no loop ends its wait", async () => {
	const connection = new Connection({ tokens: ["old"] });
	const waiting = connection.answered();
	connection.close();
	await expect(waiting).rejects.toThrow("connection closed");
});

test("each configured token reports its own verdict when another grants the same path", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	const held: Request[] = [];
	globalThis.WebTransport = relay((token, request) => {
		if (token === "alpha") request.reject(SessionCode.Unauthorized, "bad signature");
		else if (token === "beta") held.push(request);
		else request.accept(GRANT);
	});
	const tokens = new Signal<readonly string[]>(["connection", "alpha", "beta"]);
	const reload = loop(["moq-lite-07"], tokens);
	try {
		const alpha = reload.watch("alpha");
		const beta = reload.watch("beta");
		const primary = reload.watch("connection");
		const refused = await clock.drive(waitFor(alpha, (status) => status.verdict instanceof Error));
		expect((refused.verdict as SessionError).code).toBe(SessionCode.Unauthorized);
		expect(refused.grant).toBeUndefined();
		await clock.drive(waitFor(primary, (status) => status.grant !== undefined));
		expect(primary.peek().verdict).toBeNull();
		expect(beta.peek()).toEqual({ verdict: undefined, grant: undefined });

		// A revocation after a grant names the revoked token alone.
		const issued = held[0]?.accept(GRANT);
		await clock.drive(waitFor(beta, (status) => status.grant !== undefined));
		expect(beta.peek().verdict).toBeNull();
		issued?.revoke(SessionCode.Unauthorized, "revoked");
		const revoked = await clock.drive(waitFor(beta, (status) => status.verdict instanceof Error));
		expect((revoked.verdict as SessionError).code).toBe(SessionCode.Unauthorized);
		expect(revoked.grant).toBeUndefined();
		expect(primary.peek().verdict).toBeNull();
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a replaced token stays observable while its grant is held", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	const waiting: Request[] = [];
	globalThis.WebTransport = relay((token, request) => {
		if (token === "new") waiting.push(request);
		else request.accept(GRANT);
	});
	const tokens = new Signal<readonly string[]>(["connection", "old"]);
	const reload = loop(["moq-lite-07"], tokens);
	try {
		await clock.drive(reload.answered());
		const old = reload.watch("old");
		tokens.set(["connection", "new"]);
		await clock.advance(Duration.millis(10));
		expect(waiting.length).toBe(1);
		expect(old.peek().verdict).toBeNull();
		expect(old.peek().grant).toBeDefined();

		waiting[0]?.accept(GRANT);
		await clock.drive(waitFor(old, (status) => status.grant === undefined));
		expect(old.peek().verdict).toBeUndefined();
		expect(reload.watch("new").peek().verdict).toBeNull();
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a connection's token watch follows its loop", async () => {
	using clock = manual();
	const original = globalThis.WebTransport;
	globalThis.WebTransport = relay((token, request) => {
		if (token === "alpha") request.reject(SessionCode.Unauthorized, "bad signature");
		else request.accept(GRANT);
	});
	const connection = new Connection({
		url: URL_,
		versions: ["moq-lite-07"],
		websocket: { enabled: false },
		tokens: ["connection", "alpha"],
		backoff: DELAY,
	});
	try {
		const alpha = connection.watch("alpha");
		expect(alpha.peek()).toEqual({ verdict: undefined, grant: undefined });
		const refused = await clock.drive(waitFor(alpha, (status) => status.verdict instanceof Error));
		expect((refused.verdict as SessionError).code).toBe(SessionCode.Unauthorized);
		await clock.drive(waitFor(connection.watch("connection"), (status) => status.verdict === null));
	} finally {
		connection.close();
		globalThis.WebTransport = original;
	}
});

test("a rotated request credential waits for a peer verdict", async () => {
	using clock = manual();
	const auth = new Handle();
	const tokens = new Signal<readonly string[]>(["old"]);
	const verdict = new Verdict(tokens, auth);
	const dial = async () => {
		verdict.dialing();
		const pair = createMockTransportPair(Ietf.ALPN.DRAFT_22);
		const [client, server] = await Promise.all([
			connect({ url: URL_, auth, transport: pair.client, tokens: tokens.peek() }),
			acceptSession({ url: URL_, transport: pair.server }),
		]);
		verdict.connected(client);
		return { client, server };
	};
	const first = await dial();
	await verdict.answered();
	const rotate = (value: string) => {
		tokens.set([value]);
		verdict.refresh();
		heldOf(first.client)?.update(tokens.peek(), true);
	};
	rotate("second");
	const session = wireOf(first.client).auth;
	const second = session.sessionCredential.peek();
	if (!second) throw new Error("missing replacement");
	expect(new TextDecoder().decode(second)).toBe("second");
	expect(await settlesWithin(verdict.answered(), clock)).toBe(false);
	expect(verdict.status("second").verdict).toBeUndefined();
	session.refusedCarried(second, SessionCode.Expired);
	expect((await refusal(verdict.answered()))?.code).toBe(SessionCode.Expired);
	expect(verdict.status("second").verdict).toBeInstanceOf(SessionError);
	rotate("third");
	session.refusedCarried(second, SessionCode.Expired);
	const waiting = verdict.answered();
	expect(await settlesWithin(waiting, clock)).toBe(false);
	first.client.abort();
	first.server.abort();
	await first.client.closed;
	const next = await dial();
	await waiting;
	expect(verdict.status("third").verdict).toBeNull();
	tokens.set(["third", "extra"]);
	verdict.refresh();
	heldOf(next.client)?.update(tokens.peek(), true);
	await expect(verdict.answered()).rejects.toBeInstanceOf(Unsupported);
	expect(verdict.status("extra").verdict).toBeInstanceOf(Unsupported);
	tokens.set(["fourth"]);
	verdict.refresh();
	heldOf(next.client)?.update(tokens.peek(), true);
	expect(await settlesWithin(verdict.answered(), clock)).toBe(false);
	next.client.abort();
	next.server.abort();
	await next.client.closed;
	tokens.set(["fourth", "extra"]);
	verdict.refresh();
	expect(verdict.status("fourth").verdict).toBeUndefined();
	verdict.dialing();
	const denied = new Error("redial refused");
	verdict.refused("fourth", denied);
	expect(verdict.status("fourth").verdict).toBe(denied);
	verdict.dialing();
	tokens.set(["other", "fourth"]);
	verdict.refresh();
	expect(verdict.status("fourth").verdict).toBeInstanceOf(Unsupported);
});
