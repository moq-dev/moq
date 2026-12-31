import { expect, test } from "bun:test";
import { Path } from "@moq/net";
import { type Grant, GrantSchema, RefusalSchema, RequestSchema, TokenSchema } from "./contract.ts";

// The fixtures below are what the Rust `moq_auth::Request` and `Grant` serialize to,
// so a server written against these schemas reads what a relay sends.

test("a connect request parses with every field", () => {
	const request = RequestSchema.parse({
		id: "00ff",
		event: "connect",
		node: "relay-1",
		transport: "quic",
		remote: "203.0.113.9:4433",
		local: "[::1]:443",
		server_name: "relay.example",
		host: "relay.example",
		alpn: "moq-lite-05",
		path: "/demo/room",
		query: "jwt=abc",
		role: "publisher",
		implementation: "moq-net-js/0.4.2",
		relay: "moq-relay/0.22.0",
		tls: {
			name: "edge0",
			fingerprint: "ab".repeat(32),
			chain: ["ab".repeat(32), "cd".repeat(32)],
			expires: 4102444800,
			issuer: "CN=cluster",
			serial: "abc123",
		},
	});
	expect(RequestSchema.safeParse({ ...request, tls: { ...request.tls, expires: -1 } }).success).toBe(false);
	expect(request.event).toBe("connect");
	expect(request.tls?.name).toBe("edge0");
	expect(request.tls?.serial).toBe("abc123");
	const legacy = RequestSchema.parse({
		...request,
		tls: { name: "edge0", fingerprint: "ab".repeat(32), issuer: "CN=cluster" },
	});
	expect(legacy.tls?.serial).toBeUndefined();
	expect(request.tls?.chain?.[1]).toBe("cd".repeat(32));
	expect(request.implementation).toBe("moq-net-js/0.4.2");
	expect(request.relay).toBe("moq-relay/0.22.0");
});

test("an event the server does not know is refused, not guessed", () => {
	expect(() => RequestSchema.parse({ id: "1", event: "future", node: "n", transport: "quic", path: "/" })).toThrow();
});

test("an end request carries its facts beside the rest", () => {
	const request = RequestSchema.parse({
		id: "00ff",
		event: "end",
		node: "relay-1",
		transport: "unix",
		path: "",
		reason: "disconnected",
		duration: 1.5,
		bytes: { sent: 10, received: 20 },
	});
	if (request.event !== "end") throw new Error("expected an end");
	expect(RequestSchema.safeParse({ ...request, duration: -0.1 }).success).toBe(false);
	expect(request.reason).toBe("disconnected");
	expect(request.bytes.received).toBe(20);

	const invalid = RequestSchema.parse({
		id: "00ff",
		event: "end",
		node: "relay-1",
		transport: "unix",
		path: "",
		reason: "invalid",
		duration: 1.5,
		bytes: { sent: 10, received: 20 },
	});
	if (invalid.event !== "end") throw new Error("expected an end");
	expect(invalid.reason).toBe("invalid");
});

test("an attachment has its own identity through its end", () => {
	const base = { id: "connection", node: "relay", transport: "quic", path: "/room" };
	expect(() => RequestSchema.parse({ ...base, event: "attach" })).toThrow();
	const attach = RequestSchema.parse({ ...base, event: "attach", auth: "credential" });
	const end = RequestSchema.parse({
		...base,
		event: "end",
		auth: "credential",
		reason: "dropped",
		duration: 1,
		bytes: { sent: 0, received: 0 },
	});
	const revalidate = RequestSchema.parse({ ...base, event: "revalidate", auth: "credential" });
	if (attach.event !== "attach" || end.event !== "end" || revalidate.event !== "revalidate") {
		throw new Error("parsed the wrong event");
	}
	expect(attach.auth).toBe("credential");
	expect(revalidate.auth).toBe(attach.auth);
	expect(end.auth).toBe(attach.auth);
	expect(end.id).toBe(attach.id);
	// The connection's own events carry none, and a connect has none to carry.
	const own = RequestSchema.parse({ ...base, event: "revalidate" });
	if (own.event !== "revalidate") throw new Error("parsed the wrong event");
	expect(own.auth).toBeUndefined();
	expect(RequestSchema.parse({ ...base, event: "connect", auth: "credential" })).not.toHaveProperty("auth");
});

test("a SETUP token parses as the Rust vector", () => {
	// What `moq_auth::Request` serializes a CAT of bytes 00 fb ff to.
	const request = RequestSchema.parse(
		JSON.parse(
			'{"id":"00ff","event":"connect","node":"relay-1","transport":"quic","path":"/demo/room","token":{"kind":1,"value":"APv_"}}',
		),
	);
	expect(request.token).toEqual({ kind: 1, value: "APv_" });

	expect(() =>
		RequestSchema.parse({
			id: "1",
			event: "connect",
			node: "n",
			transport: "quic",
			path: "/",
			token: { kind: 0, value: "AP+/" },
		}),
	).toThrow();

	// Not a length or final character any byte string encodes to, which Rust refuses too.
	for (const value of ["A", "AB", "APv_A"]) {
		expect(() => TokenSchema.parse({ kind: 0, value })).toThrow();
	}
	for (const value of ["", "AA", "AAA", "AAAA", "AQ", "AAE"]) {
		expect(TokenSchema.parse({ kind: 0, value }).value).toBe(value);
	}
});

test("an embedded session parses as the Rust vector, with its verified identity", () => {
	// What `moq_auth::Request` serializes an embedder's session to.
	const request = RequestSchema.parse(
		JSON.parse(
			'{"id":"00ff","event":"connect","node":"relay-1","transport":"embedded","path":"/room","identity":"ed25519:9c41"}',
		),
	);
	expect(request.transport).toBe("embedded");
	expect(request.identity).toBe("ed25519:9c41");

	// A relay that predates the field sends none.
	const older = RequestSchema.parse({ id: "1", event: "connect", node: "n", transport: "quic", path: "/" });
	expect(older.identity).toBeUndefined();
});

test("publishing parses as the Rust vectors, absent until the session publishes", () => {
	const parse = (json: string) => RequestSchema.parse(JSON.parse(json));
	const connect = parse('{"id":"00ff","event":"connect","node":"relay-1","transport":"quic","path":"/demo/room"}');
	expect(connect).not.toHaveProperty("publishing");

	for (const [json, publishing] of [
		[
			'{"id":"00ff","event":"revalidate","node":"relay-1","transport":"quic","path":"/demo/room","publishing":true}',
			true,
		],
		[
			'{"id":"00ff","event":"end","reason":"dropped","duration":0.0,"bytes":{"sent":0,"received":0},"node":"relay-1","transport":"quic","path":"/demo/room","publishing":false}',
			false,
		],
	] as const) {
		const request = parse(json);
		expect(request.publishing).toBe(publishing);
		// Nothing is lost or renamed on the way through.
		expect(JSON.parse(JSON.stringify(request))).toEqual(JSON.parse(json));
	}
	expect(RequestSchema.safeParse({ ...connect, publishing: "true" }).success).toBe(false);
});

test("a connect must not carry end facts", () => {
	expect(() => RequestSchema.parse({ id: "1", event: "end", node: "n", transport: "quic", path: "/" })).toThrow();
});

test("WebTransport and future transport names follow the Rust contract", () => {
	for (const [incoming, expected] of [
		["webtransport", "webtransport"],
		["carrier-pigeon", "unknown"],
	] as const) {
		const request = RequestSchema.parse({ id: "1", event: "connect", node: "n", transport: incoming, path: "/" });
		expect(request.transport).toBe(expected);
	}
});

test("malformed transport values are refused", () => {
	for (const transport of [undefined, null, 1, {}, []]) {
		expect(() => RequestSchema.parse({ id: "1", event: "connect", node: "n", transport, path: "/" })).toThrow();
	}
});

test("a grant round trips and is validated", () => {
	const grant = GrantSchema.parse({
		publish: ["alice"],
		subscribe: [""],
		root: "pid/room",
		expires: 4102444800,
		revalidate: 60,
		tier: "websocket",
		label: "project/key/123",
		publisher: "publisher-1",
	});
	expect(grant.publish).toEqual(["alice"]);
	expect(grant.subscribe).toEqual([""]);
	expect(GrantSchema.parse(grant)).toEqual(grant);

	expect(() => GrantSchema.parse({})).toThrow(/name something/);
	expect(() => GrantSchema.parse({ publish: [""], revalidate: 60 })).toThrow(/must expire/);
	expect(() => GrantSchema.parse({ publish: [""], expires: 4102444800, revalidate: 0 })).toThrow();
	// The Rust side reads whole seconds; a fraction would be refused there.
	expect(() => GrantSchema.parse({ publish: [""], expires: 4102444800, revalidate: 0.5 })).toThrow();
	expect(() => GrantSchema.parse({ publish: [""], expires: 4102444800.5 })).toThrow();
	expect(() => GrantSchema.parse({ publish: ["a/**/b/**"] })).toThrow();
	expect(() => GrantSchema.parse({ publish: [""], label: "project/*" })).toThrow(/invalid path/);
	expect(() => GrantSchema.parse({ publish: [""], publisher: "" })).toThrow();
	expect(() => GrantSchema.parse({ publish: [""], publisher: "x".repeat(129) })).toThrow();
	expect(GrantSchema.parse({ publish: [""], publisher: "opaque id / 1" }).publisher).toBe("opaque id / 1");
});

test("grant roots and both sides of a mount are paths a session can publish at", () => {
	const deep = Array(Path.MAX_PARTS).fill("a\\/b").join("/");
	const long = "é".repeat(2048);
	const grants = (path: string) => [{ root: path }, { mounts: { [path]: "target" } }, { mounts: { at: path } }];
	for (const path of ["", ".svc", "a/*", "a\\\\b", deep, long]) {
		expect(path).toBe(Path.from(path));
		for (const fields of grants(path)) {
			expect(GrantSchema.parse({ subscribe: [""], ...fields })).toEqual({ subscribe: [""], ...fields });
		}
	}
	for (const path of ["/a", "a/", "a//b", "a\\b", "a\\", "\ud800", `${deep}/b`, `${long}b`]) {
		expect(() => Path.from(path)).toThrow();
		for (const fields of grants(path)) {
			expect(GrantSchema.safeParse({ subscribe: [""], ...fields }).success).toBe(false);
		}
	}
	// TEMPORARY MIGRATION (see `Path.signable`): valid paths, but none a session publishes until 0.24.
	for (const path of ["a\\/", "a\\//b"]) {
		expect(path).toBe(Path.from(path));
		for (const fields of grants(path)) {
			expect(GrantSchema.safeParse({ subscribe: [""], ...fields }).success).toBe(false);
		}
	}
});

test("mounts preserve __proto__ and enforce their cardinality", () => {
	const mounts = JSON.parse('{"__proto__":"target","room":"archive"}');
	const grant = GrantSchema.parse({ publish: [""], mounts });
	expect(Object.keys(grant.mounts ?? {})).toEqual(["__proto__", "room"]);
	const tooMany = Object.fromEntries(Array.from({ length: 1025 }, (_, i) => [`room${i}`, "target"]));
	expect(GrantSchema.safeParse({ publish: [""], mounts: tooMany }).success).toBe(false);
});

test("a capped grant is typed as the relay reads it", () => {
	// Typed, so a server cannot put the cap anywhere the relay would skip it.
	const grant: Grant = { publish: { path: ["alice"], rate: 8_000_000 }, subscribe: [""] };
	expect(GrantSchema.parse(JSON.parse(JSON.stringify(grant)))).toEqual(grant);
	// A cap alone names nothing.
	expect(() => GrantSchema.parse({ publish: { path: [], rate: 8000 } })).toThrow(/name something/);
});

test("hidden exclusions nest under publish, written as the Rust crate writes them", () => {
	const parse = (publish: unknown) => GrantSchema.parse({ publish }).publish;
	expect(parse({ path: [""], exclude_hidden: ["robot/d"] })).toEqual({
		path: [""],
		exclude_hidden: ["robot/d"],
	});
	expect(parse({ path: [""], exclude_hidden: ["robot/d/**"], rate: 8000 })).toEqual({
		path: [""],
		rate: 8000,
		exclude_hidden: ["robot/d"],
	});
	// Neither capped nor excluding, so only the list is written.
	expect(parse({ path: [""], exclude_hidden: [] })).toEqual([""]);
	for (const grant of [
		{ publish: { path: [""] } },
		{ publish: [""], exclude_hidden: ["robot/d"] },
		{ publish: { path: [""], exclude_hidden: null } },
		{ publish: { path: [""], exclude_hidden: ["robot/*"] } },
		{ subscribe: { path: [""], exclude_hidden: ["robot/d"] } },
	]) {
		expect(GrantSchema.safeParse(grant).success, JSON.stringify(grant)).toBe(false);
	}
});

test("a tunnel-only grant is useful, spelled as the Rust crate writes it", () => {
	const grant: Grant = { dial: ["svc"], accept: [""] };
	expect(GrantSchema.parse(grant)).toEqual(grant);
	// An older relay refuses even an empty verb, so parsing drops it.
	const media = GrantSchema.parse({ publish: ["a"], dial: [], accept: [] });
	expect(Object.keys(media)).toEqual(["publish"]);
	for (const bad of [
		{ dial: [], accept: [] },
		{ dial: ["svc/**"] },
		{ accept: ["**"] },
		{ dial: "svc" },
		{ accept: { path: ["svc"], rate: 1000 } },
		{ publish: [""], dial: null },
	]) {
		expect(GrantSchema.safeParse(bad).success).toBe(false);
	}
});

test("a push-only grant is useful, spelled as the Rust crate writes it", () => {
	for (const grant of [{ push: ["inbox"] }, { listen: [""] }, { push: ["a"], listen: ["b"] }] satisfies Grant[]) {
		expect(GrantSchema.parse(grant)).toEqual(grant);
	}
	// An older relay refuses even an empty verb, so parsing drops it.
	expect(GrantSchema.parse({ publish: ["a"], push: [], listen: [] })).toEqual({ publish: ["a"] });
});

test("grant metadata passes through as given, and a refusal never echoes it", () => {
	const metadata = JSON.parse('{"user":"alice","__proto__":"kept"}');
	expect(JSON.stringify(GrantSchema.parse({ publish: [""], metadata }))).toBe(
		'{"publish":[""],"metadata":{"user":"alice","__proto__":"kept"}}',
	);
	// A relay that predates the field refuses even an empty set, so parsing drops it.
	expect(GrantSchema.parse({ publish: [""], metadata: {} })).toEqual({ publish: [""] });

	for (const bad of [
		"secret",
		["secret"],
		{ secret: 7 },
		{ "": "secret" },
		{ user: "secret\n" },
		// Lone surrogates, which only pair up once joined.
		{ "secret\ud83d": "\ude00" },
	]) {
		const { error } = GrantSchema.safeParse({ publish: [""], metadata: bad });
		expect(error?.message).toContain("metadata must be");
		expect(error?.message).not.toContain("secret");
	}
});

test("a grant with a field the relay does not know is refused", () => {
	for (const extra of [{ publish_rate: 8000 }, { upstream: true }, { future: {} }, { link: "downstream" }]) {
		expect(GrantSchema.safeParse({ publish: [""], ...extra }).success).toBe(false);
	}
});

test("peer is a temporary alias that must agree with link", () => {
	// Read as the Rust crate reads it, and never written.
	for (const [link, read] of [
		[{ peer: true }, { link: "peer" }],
		[{ link: "peer" }, { link: "peer" }],
		[{ link: "upstream" }, { link: "upstream" }],
		[{ link: "upstream", peer: true }, { link: "upstream" }],
		[{ peer: false }, {}],
	] as const) {
		expect(GrantSchema.parse({ publish: [""], ...link })).toEqual({ publish: [""], ...read });
	}
	expect(() => GrantSchema.parse({ publish: [""], link: "upstream", peer: false })).toThrow(/not a peer/);
});

test("tiers are safe metrics labels of at most 64 bytes", () => {
	const longest = `a/${"b".repeat(62)}`;
	for (const tier of ['a"b', "a\\b", "a\nb", "/edge", "a//b", `${longest}c`]) {
		expect(() => GrantSchema.parse({ publish: [""], tier })).toThrow(/invalid tier/);
		expect(RefusalSchema.safeParse({ reason: "expired", tier }).success).toBe(false);
	}
	for (const tier of ["", "region/sjc", "a.b_c-D", longest]) {
		expect(GrantSchema.parse({ publish: [""], tier }).tier).toBe(tier);
		expect(RefusalSchema.parse({ reason: "expired", tier }).tier).toBe(tier);
	}
});

test("refusal reasons preserve verified attribution and accept future reasons", () => {
	for (const reason of ["refused", "forbidden", "expired", "malformed", "limit"] as const) {
		expect(RefusalSchema.parse({ reason, root: "tenant", tier: "edge" })).toEqual({
			reason,
			root: "tenant",
			tier: "edge",
		});
		expect(RefusalSchema.parse({ reason })).toEqual({ reason });
	}
	expect(RefusalSchema.parse({ reason: "future" })).toEqual({ reason: "refused" });
	expect(RefusalSchema.safeParse({ reason: 42 }).success).toBe(false);
});

test("a refusal detail reads as absent when invalid, keeping the reason", () => {
	expect(RefusalSchema.parse({ reason: "forbidden", detail: "plan-limit", tier: "edge" })).toEqual({
		reason: "forbidden",
		detail: "plan-limit",
		tier: "edge",
	});
	for (const detail of ["Quota", "", "a".repeat(33), 42, null]) {
		const parsed = RefusalSchema.parse({ reason: "forbidden", detail, tier: "edge" });
		expect(parsed.reason).toBe("forbidden");
		expect(parsed.tier).toBe("edge");
		expect(parsed.detail).toBeUndefined();
	}
	expect(RefusalSchema.parse({ reason: "forbidden" }).detail).toBeUndefined();
});

test("a forbidden end parses as the Rust vector, with the refusal detail", () => {
	// What `moq_auth::Request` serializes a session a re-check forbade to.
	const request = RequestSchema.parse(
		JSON.parse(
			'{"id":"00ff","event":"end","reason":"forbidden","duration":1.5,"bytes":{"sent":1,"received":2},"node":"relay-1","transport":"quic","path":"/room","detail":"plan-limit"}',
		),
	);
	if (request.event !== "end") throw new Error("expected an end");
	expect(request.reason).toBe("forbidden");
	expect(request.detail).toBe("plan-limit");

	// A relay that predates the field sends none.
	const { detail: _, ...older } = request;
	expect(RequestSchema.parse(older)).toEqual(older);
});

test("a refusal root reads normalized, and as absent when no path can spell it", () => {
	expect(RefusalSchema.parse({ reason: "expired", root: "/rooms/123/" }).root).toBe("rooms/123");
	expect(RefusalSchema.parse({ reason: "expired", root: "rooms/*" }).root).toBe("rooms/*");
	const unspellable = RefusalSchema.parse({ reason: "expired", root: "a".repeat(4097), tier: "edge" });
	expect(unspellable).toEqual({ reason: "expired", tier: "edge" });
	expect(unspellable.root).toBeUndefined();
});
