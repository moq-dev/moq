// The OfflineMeansOffline and RefusalIsExplained paths in `flow.test.ts`: the player reads
// "connecting" rather than "offline" until a session could have announced the broadcast, so the
// viewer is never told OFFLINE about its own connection, and a refused token reads as a failed connection.

import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import * as Json from "@moq/json";
import { Origin, Path } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { key } from "../../json/src/key.test-util.ts";
import { accept, connect } from "../../net/src/connection/index.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { createMockTransportPair } from "../../net/src/mock.ts";
import { Broadcast } from "./broadcast.ts";
import { defined } from "./defined.test-util.ts";
import type MoqWatch from "./element.ts";
import { offlineIndicator } from "./ui/components/offline-indicator.ts";
import { refusedIndicator } from "./ui/components/refused-indicator.ts";
import { fake, stubDocument } from "./ui/dom.test-util.ts";
import { observeIndicators } from "./ui/indicators.ts";
import type { Tab } from "./ui/state.ts";
import { waitFor } from "./wait-for.test-util.ts";

const url = new URL("https://relay.example/room");

test("a live broadcast reads connecting until connected and again once the connection drops", async () => {
	onTestFinished(new Manual().install().close);
	// The publisher is live on the relay until the end.
	const relay = new Origin.Producer();
	const name = Path.from("live.hang");
	const route = relay.route(name);
	const producer = new Json.Snapshot.Producer<Catalog.Root>({
		track: defined(route.broadcast.createTrack(Catalog.TRACK)),
		deltas: false,
	});
	producer.update({}, key());

	const viewer = new Origin.Producer();
	const source = new Broadcast({ origin: viewer, name, catalogFormat: "hang", enabled: true });
	const seen = new Set<string>();
	const watching = new Effect();
	watching.run((effect) => {
		seen.add(effect.get(source.out.status));
	});
	const dial = async () => {
		const pair = createMockTransportPair(Lite.ALPN_06);
		return Promise.all([
			connect({ url, transport: pair.client, consume: viewer }),
			accept({ transport: pair.server, url, publish: relay.consume() }),
		]);
	};
	try {
		// Still dialing.
		expect(source.out.status.peek()).toBe("connecting");

		let [client, server] = await dial();
		await waitFor(source.out.status, (status) => status === "live");

		// The viewer's connection drops, though the publisher never stopped.
		client.abort();
		server.abort();
		await waitFor(source.out.status, (status) => status === "connecting");
		expect(route.broadcast.closed.peek()).toBeUndefined();

		[client, server] = await dial();
		await waitFor(source.out.status, (status) => status === "live");
		expect(seen.has("offline")).toBe(false);

		// Only the publisher stopping, with a session there to say so, reads offline.
		route.close();
		await waitFor(source.out.status, (status) => status === "offline");
		client.abort();
		server.abort();
	} finally {
		watching.close();
		source.close();
		producer.finish();
		route.close();
		viewer.close();
		relay.close();
	}
});

test("the badge says CONNECTING or DISCONNECTED in place of OFFLINE, and a refused token as a failed connection", async () => {
	using _document = stubDocument();

	// A connection that is redialing, or that stopped on a refused token: no session, so the
	// broadcast reads connecting.
	const connection = {
		url: new Signal(url),
		status: new Signal<string>("connecting"),
		error: new Signal<Error | undefined>(undefined),
	};
	const broadcast = { out: { status: new Signal("connecting"), error: new Signal(undefined) } };
	const watch = {
		connection,
		out: { connection: new Signal(connection), broadcast: new Signal(broadcast) },
		controls: { paused: new Signal(false) },
		video: {
			out: { error: new Signal(undefined) },
			source: {
				out: { catalog: new Signal(undefined), config: new Signal(undefined), error: new Signal(undefined) },
			},
		},
		audio: {
			in: { enabled: new Signal(false) },
			blocked: new Signal(false),
			source: { out: { catalog: new Signal(undefined), error: new Signal(undefined) } },
		},
		broadcast,
		sync: { out: { delay: new Signal({ asMillis: () => 0 }) } },
	} as unknown as MoqWatch;

	// `@moq/browser/ui` defines a custom element at import, so give it a base class first.
	const element = globalThis.HTMLElement;
	globalThis.HTMLElement ??= class {} as unknown as typeof HTMLElement;
	const { liveBadge } = await import("./ui/components/live-badge.ts");

	const effect = new Effect();
	try {
		const indicators = observeIndicators(effect, watch);
		const badge = fake(
			liveBadge(effect, watch, {
				indicators,
				tab: new Signal<Tab>("latency"),
				panel: new Signal(false),
				chrome: new Signal(true),
			}),
		);
		const offline = fake(offlineIndicator(effect, indicators));
		const refused = fake(refusedIndicator(effect, watch, indicators));
		for (const status of ["connecting", "disconnected"]) {
			connection.status.set(status);
			await waitFor(
				() =>
					badge.dataset.variant === (status === "connecting" ? "connecting" : "error") &&
					offline.style.display === "none",
				(value) => value,
			);
			expect(badge.dataset.variant).toBe(status === "connecting" ? "connecting" : "error");
			expect(badge.style.display).toBe("");
			expect(offline.style.display).toBe("none");
		}

		// Connected, with the relay's announcements still on their way.
		connection.status.set("connected");
		await waitFor(
			() => badge.dataset.variant === "connecting" && offline.style.display === "none",
			(value) => value,
		);
		expect(badge.dataset.variant).toBe("connecting");
		expect(offline.style.display).toBe("none");

		// The relay refused the token, so the loop stopped.
		connection.status.set("disconnected");
		connection.error.set(new Error("unauthorized"));
		await waitFor(
			() => refused.shown("span") !== undefined,
			(value) => value,
		);
		expect(refused.shown("span")?.textContent).toBe("Could not connect");
		expect(refused.shown("button")).toBeDefined();
		expect(offline.style.display).toBe("none");
	} finally {
		effect.close();
		globalThis.HTMLElement = element;
	}
});
