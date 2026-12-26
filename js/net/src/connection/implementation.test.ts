import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Ietf from "../ietf/index.ts";
import { IMPLEMENTATION } from "../implementation.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair } from "../mock.ts";
import { accept } from "./accept.ts";
import { connect } from "./connect.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const url = new URL("https://localhost/test");

/** Connect a mock pair over `protocol`, each side advertising what it is given. */
async function session(
	protocol: string,
	client: string | undefined,
	server: string | undefined,
	versions?: readonly string[],
) {
	const pair = createMockTransportPair(protocol);
	const [dialed, accepted] = await Promise.all([
		connect({ url, transport: pair.client, implementation: client }),
		accept({ url, transport: pair.server, implementation: server, versions }),
	]);
	const peers = await Promise.all([dialed.peerImplementation, accepted.peerImplementation]);
	dialed.abort();
	accepted.abort();
	await Promise.all([dialed.closed, accepted.closed]);
	return { client: peers[0], server: peers[1] };
}

// The lite Setup Stream and the moq-transport uni SETUP each carry it on their own path.
for (const protocol of [Lite.ALPN_07, Ietf.ALPN.DRAFT_18]) {
	test(`each side reads the other's implementation over ${protocol}`, async () => {
		expect(await session(protocol, "client/1", "server/2")).toEqual({ client: "server/2", server: "client/1" });
	});

	test(`an empty implementation is omitted over ${protocol}`, async () => {
		expect(await session(protocol, "", undefined)).toEqual({ client: IMPLEMENTATION, server: undefined });
	});
}

// Older lite versions ignore the parameter, including the compat SETUP path.
for (const [protocol, versions] of [
	[Lite.ALPN_05, undefined],
	[Lite.ALPN_06, undefined],
	[Lite.ALPN_04, undefined],
	[Lite.ALPN, ["moq-lite-02"]],
] as const) {
	test(`a lite version before 07 reads no implementation over ${protocol}`, async () => {
		expect(await session(protocol, "client/1", "server/2", versions)).toEqual({
			client: undefined,
			server: undefined,
		});
	});
}

test("a session that closes before the peer's SETUP reads no implementation", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const accepted = await accept({ url, transport: pair.server });
	pair.client.close();
	expect(await accepted.peerImplementation).toBeUndefined();
});
