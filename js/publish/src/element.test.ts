import { afterAll, afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { Duration, type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FakeElement, Registry, stubGlobals } from "@moq/common/test";
import * as Moq from "@moq/net";
import { Signal } from "@moq/signals";
import { FakeConnection } from "../../net/src/connection/fake.test-util.ts";
import { accept } from "../../net/src/connection/index.ts";
import { SessionCode } from "../../net/src/error.ts";
import { ALPN_06 } from "../../net/src/lite/version.ts";
import { createMockTransportPair, type MockTransport, waitFor } from "../../net/src/mock.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

mock.module("./audio/capture-worklet.ts?worklet", () => ({ default: async () => "blob:capture" }));

mock.module("./video/capture-worker.ts?worklet", () => ({ default: async () => "blob:worker" }));

// Just enough of the DOM to import the element, construct it and drive its callbacks. Native attribute
// reactions and their errors are covered by publish-ui.browser.ts.
const registry = new Registry();
const globals = stubGlobals({
	HTMLElement: FakeElement,
	customElements: registry,
	MutationObserver: class {
		observe() {}
		disconnect() {}
	},
	HTMLVideoElement: class {},
});
afterAll(() => globals[Symbol.dispose]());

const { default: MoqPublish } = await import("./element.ts");

// Effects rerun in a later task, so each check waits one out.
const settle = () => yieldNow();

test("importing the publish entrypoint registers the element", () => {
	expect(registry.get("moq-publish")).toBe(MoqPublish);
});

test("defaults and child observation wait for the first mount", async () => {
	const observe = spyOn(MutationObserver.prototype, "observe");
	const disconnect = spyOn(MutationObserver.prototype, "disconnect");
	const el = new MoqPublish();
	const reflect = spyOn(el, "setAttribute");
	try {
		await settle();
		expect(observe).not.toHaveBeenCalled();
		expect(reflect).not.toHaveBeenCalled();
		el.connectedCallback();
		await settle();
		expect(observe).toHaveBeenCalledTimes(1);
		el.disconnectedCallback();
		expect(disconnect).toHaveBeenCalledTimes(1);
		el.visible = "never";
		await settle();
		expect(reflect).toHaveBeenCalledWith("visible", "never");
		el.connectedCallback();
		await settle();
		expect(observe).toHaveBeenCalledTimes(2);
		expect(el.visible).toBe("never");
	} finally {
		el.close();
		observe.mockRestore();
		disconnect.mockRestore();
	}
});

test("a corrected attribute resumes the element", async () => {
	const el = new MoqPublish();
	try {
		el.connectedCallback();
		await settle();
		expect(el.connection.enabled.peek()).toBe(true);

		expect(() => el.attributeChangedCallback("backend", null, "bad")).toThrow();
		await settle();
		expect(el.connection.enabled.peek()).toBe(false);

		el.attributeChangedCallback("backend", "bad", null);
		await settle();
		expect(el.connection.enabled.peek()).toBe(true);
	} finally {
		el.close();
	}
});

test("boolean attributes accept only explicit true and false forms and recover after invalid markup", async () => {
	const el = new MoqPublish();
	el.connectedCallback();
	try {
		for (const [name, read] of [
			["muted", () => el.muted],
			["stats", () => el.stats],
		] as const) {
			for (const [value, expected] of [
				["", true],
				[name, true],
				[name.toUpperCase(), true],
				["TRUE", true],
				["1", true],
				["false", false],
				["0", false],
			] as const) {
				el.attributeChangedCallback(name, `old-${name}-${value}`, value);
				expect(read()).toBe(expected);
			}
			for (const value of ["no", "off", "yes", "flase"]) {
				expect(() => el.attributeChangedCallback(name, "0", value)).toThrow(`invalid ${name}`);
				expect(el.connection.enabled.peek()).toBe(false);
				el.attributeChangedCallback(name, value, "0");
				expect(el.connection.enabled.peek()).toBe(true);
			}
		}
	} finally {
		el.close();
	}
});

// A page's explicit disable wins: correcting a refused attribute must not turn the element back on.
test("an explicit disable survives an invalid attribute being corrected", async () => {
	const el = new MoqPublish();
	try {
		el.connectedCallback();
		await settle();

		el.connection.enabled.set(false);
		expect(() => el.attributeChangedCallback("backend", null, "bad")).toThrow();
		await settle();
		el.attributeChangedCallback("backend", "bad", null);
		await settle();
		expect(el.connection.enabled.peek()).toBe(false);

		// Nor does moving the element to another place in the document.
		el.disconnectedCallback();
		el.connectedCallback();
		await settle();
		expect(el.connection.enabled.peek()).toBe(false);

		// The page turning it back on resumes it.
		el.connection.enabled.set(true);
		await settle();
		expect(el.connection.enabled.peek()).toBe(true);
	} finally {
		el.close();
	}
});

// The element is already off while detached, so the page's disable there must still count.
test("an explicit disable while detached survives reattaching", async () => {
	const el = new MoqPublish();
	try {
		el.connectedCallback();
		await settle();
		el.disconnectedCallback();
		el.connection.enabled.set(false);
		el.connectedCallback();
		await settle();
		expect(el.connection.enabled.peek()).toBe(false);
	} finally {
		el.close();
	}
});

test("close releases the connection for good", async () => {
	const el = new MoqPublish();
	el.connectedCallback();
	await settle();
	el.close();
	expect(await el.connection.closed).toBeNull();
	// Idempotent, and a later mount does nothing.
	el.close();
	el.connectedCallback();
	await settle();
	expect(el.connection.closed.peek()).toBeNull();
});

test("a lent connection suspends the element's own and is followed, never configured or closed", async () => {
	const el = new MoqPublish();
	const own = el.connection;
	const { connection } = el.out;
	expect(connection.peek()).toBe(own);
	using first = new FakeConnection();
	using second = new FakeConnection();
	const probe = spyOn(first.probe, "subscribe");
	const probeChanged = spyOn(first.probe, "changed");
	const discard = spyOn(el.audio, "discard");
	try {
		// Bun has no VideoEncoder, and a lent origin would start one.
		el.visible = "never";
		// Lent before the first mount.
		el.connection = first;
		el.url = "https://own.test/";
		el.connectedCallback();
		await settle();
		expect(el.connection).toBe(first);
		expect(connection.peek()).toBe(first);
		expect(own.enabled.peek()).toBe(false);
		expect(own.status.peek()).toBe("disconnected");
		expect(el.broadcast.in.origin.peek()).toBe(first.origin.peek());
		// The element runs on the lent connection, so the broadcast is on.
		expect(el.broadcast.enabled.peek()).toBe(true);
		// The URL configures the element's own connection, not the lent one.
		expect(own.url.peek()?.href).toBe("https://own.test/");
		expect(first.url.peek()).toBeUndefined();
		// Nobody reads stats, so nothing asks the lent connection for PROBE updates.
		expect(probe).not.toHaveBeenCalled();
		expect(probeChanged).not.toHaveBeenCalled();
		// Each swap drops audio captured for the previous connection's audience.
		expect(discard).toHaveBeenCalledTimes(1);

		// Swapped while mounted.
		const changed = connection.changed();
		el.connection = second;
		expect(await changed).toBe(second);
		await settle();
		expect(el.broadcast.in.origin.peek()).toBe(second.origin.peek());
		expect(own.enabled.peek()).toBe(false);
		expect(discard).toHaveBeenCalledTimes(2);

		// Released: the element's own connection resumes.
		el.url = undefined;
		el.connection = undefined;
		await settle();
		expect(el.connection).toBe(own);
		expect(connection.peek()).toBe(own);
		expect(own.enabled.peek()).toBe(true);
		expect(el.broadcast.in.origin.peek()).toBe(own.origin.peek());

		// Lending again after mount, then tearing down, leaves the lent connection open.
		el.connection = first;
		await settle();
		expect(own.enabled.peek()).toBe(false);
		el.disconnectedCallback();
		el.close();
		expect(own.closed.peek()).toBeNull();
		expect(first.closed.peek()).toBeUndefined();
		expect(second.closed.peek()).toBeUndefined();
		expect(first.enabled.peek()).toBe(true);
	} finally {
		el.close();
		probe.mockRestore();
		probeChanged.mockRestore();
		discard.mockRestore();
	}
});

// Assigning the element's own connection back must not suspend it as if it were lent.
test("assigning the element's own connection keeps it running", async () => {
	const el = new MoqPublish();
	try {
		el.connectedCallback();
		const own = el.connection;
		el.connection = own;
		await settle();
		expect(el.connection.enabled.peek()).toBe(true);
	} finally {
		el.close();
	}
});

// A page's disable of the element's own connection is its choice for that connection, so it holds
// across a loan, and does not stop the element publishing over the lent one.
test("a page's disable of the own connection survives a loan", async () => {
	const el = new MoqPublish();
	using connection = new FakeConnection();
	try {
		el.visible = "never";
		el.connectedCallback();
		await settle();
		const own = el.connection;
		own.enabled.set(false);
		el.connection = connection;
		await settle();
		expect(el.broadcast.enabled.peek()).toBe(true);
		el.connection = undefined;
		await settle();
		expect(own.enabled.peek()).toBe(false);
		expect(el.broadcast.enabled.peek()).toBe(false);
	} finally {
		el.close();
	}
});

// A lent connection's own `enabled` suspends the element, so disabling a shared connection releases
// every borrower's capture; the element never writes it.
test("disabling a lent connection suspends the element", async () => {
	const el = new MoqPublish();
	using connection = new FakeConnection();
	try {
		el.visible = "never";
		connection.enabled.set(false);
		el.connection = connection;
		el.connectedCallback();
		await settle();
		expect(el.broadcast.enabled.peek()).toBe(false);
		connection.enabled.set(true);
		await settle();
		expect(el.broadcast.enabled.peek()).toBe(true);
		connection.enabled.set(false);
		await settle();
		expect(el.broadcast.enabled.peek()).toBe(false);
		// Ending the loan stops following it.
		el.connection = undefined;
		await settle();
		expect(el.broadcast.enabled.peek()).toBe(true);
		connection.enabled.set(true);
		connection.enabled.set(false);
		await settle();
		expect(el.broadcast.enabled.peek()).toBe(true);
		expect(el.connection.enabled.peek()).toBe(true);

		// A closed element never observes a lent connection again.
		el.close();
		const subscribe = spyOn(connection.enabled, "subscribe");
		el.connection = connection;
		expect(subscribe).not.toHaveBeenCalled();
		expect(el.connection).not.toBe(connection);
		subscribe.mockRestore();
	} finally {
		el.close();
	}
});

// A page can create, attach and point the element at a screen in one click, and each capture is a prompt.
test("a screen selected as the element is created prompts once", async () => {
	const original = Object.getOwnPropertyDescriptor(navigator, "mediaDevices");
	const prompt = mock(() => new Promise<MediaStream>(() => {}));
	Object.defineProperty(navigator, "mediaDevices", { configurable: true, value: { getDisplayMedia: prompt } });
	const el = new MoqPublish();
	try {
		el.idle = "release";
		el.connectedCallback();
		el.muted = true;
		el.source = "screen";
		for (let i = 0; i < 5; i++) await settle();
		expect(prompt).toHaveBeenCalledTimes(1);
	} finally {
		el.close();
		if (original) Object.defineProperty(navigator, "mediaDevices", original);
		else Reflect.deleteProperty(navigator, "mediaDevices");
	}
});

function installMicrophoneCapture() {
	const original = Object.getOwnPropertyDescriptor(navigator, "mediaDevices");
	const stop = mock(() => {});
	const track = Object.assign(new EventTarget(), {
		stop,
		getSettings: () => ({ deviceId: "microphone" }),
		readyState: "live",
	});
	const stream = { getTracks: () => [track], getAudioTracks: () => [track] };
	let videoCalls = 0;
	let audioCalls = 0;
	const devices = Object.assign(new EventTarget(), {
		enumerateDevices: async () => [],
		getUserMedia: (constraints: MediaStreamConstraints) => {
			if (constraints.video) videoCalls++;
			if (constraints.audio) audioCalls++;
			return Promise.resolve(stream);
		},
	});
	Object.defineProperty(navigator, "mediaDevices", { configurable: true, value: devices });
	return {
		get videoCalls() {
			return videoCalls;
		},
		get audioCalls() {
			return audioCalls;
		},
		stop,
		[Symbol.dispose]() {
			if (original) Object.defineProperty(navigator, "mediaDevices", original);
			else Reflect.deleteProperty(navigator, "mediaDevices");
		},
	};
}

test("microphone source parses and captures audio without constructing a camera", async () => {
	using media = installMicrophoneCapture();
	const el = new MoqPublish();
	const reflect = spyOn(el, "setAttribute");
	try {
		el.connectedCallback();
		await settle();
		el.source = "microphone";
		el.visible = "always";
		el.idle = "hold";
		el.muted = true;
		await settle();
		await settle();

		expect(el.source).toBe("microphone");
		expect(reflect).toHaveBeenCalledWith("source", "microphone");
		expect(el.sources.video.peek()).toBeUndefined();
		expect(el.sources.audio.peek()).toBeDefined();
		expect(media.videoCalls).toBe(0);
		expect(media.audioCalls).toBe(1);
		expect(el.sources.audio.peek()?.out.state.peek().kind).toBe("live");
		expect(el.audio.in.capture.peek()?.in.enabled.peek()).toBe(true);
		expect(el.audio.muted.peek()).toBe(true);
	} finally {
		el.close();
		reflect.mockRestore();
	}
});

test("a muted microphone with idle release opens only after unmuting", async () => {
	using media = installMicrophoneCapture();
	const el = new MoqPublish();
	try {
		el.connectedCallback();
		await settle();
		el.source = "microphone";
		el.idle = "release";
		el.muted = true;
		await settle();
		await settle();
		expect(media.audioCalls).toBe(0);
		expect(el.sources.audio.peek()?.out.state.peek().kind).toBe("off");
		expect(el.audio.in.capture.peek()?.in.enabled.peek()).toBe(false);

		el.muted = false;
		await settle();
		await settle();
		expect(media.audioCalls).toBe(1);
		expect(el.sources.audio.peek()?.out.state.peek().kind).toBe("live");
		expect(el.audio.in.capture.peek()?.in.enabled.peek()).toBe(true);
		expect(media.videoCalls).toBe(0);
	} finally {
		el.close();
	}
});

// The source picker blames the camera for a startup failure, so nothing else may count as one.
test("a failed rendition is an error, but not a camera failure", async () => {
	using connection = new FakeConnection();
	const el = new MoqPublish();
	try {
		el.connection = connection;
		el.name = "failed.hang";
		el.connectedCallback();
		await settle();
		const rendition = el.broadcast.video("custom");
		await settle();
		const slot = rendition.slot.peek();
		if (!slot) throw new Error("expected a registered rendition");
		const failure = new Error("encoder failed");
		slot.error.set(failure);
		await settle();
		expect(el.source).toBeUndefined();
		expect(el.out.error.peek()).toBe(failure);
		expect(el.startupError.peek()).toBeUndefined();
	} finally {
		el.close();
	}
});

test.each([
	["open", "NotFoundError"],
	["pending", "NotFoundError"],
	["open", "OverconstrainedError"],
])("camera startup failure releases the microphone (%s, %s) and returns to source selection", async (timing, name) => {
	const original = Object.getOwnPropertyDescriptor(navigator, "mediaDevices");
	const stop = mock(() => {});
	const track = Object.assign(new EventTarget(), { stop, getSettings: () => ({}), readyState: "live" });
	// Only what the device owners read; installed below as an untyped `navigator.mediaDevices`.
	const stream = { getTracks: () => [track], getAudioTracks: () => [track] };
	const camera = Promise.withResolvers<typeof stream>();
	const mic = Promise.withResolvers<typeof stream>();
	const devices = Object.assign(new EventTarget(), {
		enumerateDevices: async () => [],
		getUserMedia: ({ video }: MediaStreamConstraints) => (video ? camera.promise : mic.promise),
	});
	Object.defineProperty(navigator, "mediaDevices", { configurable: true, value: devices });
	const el = new MoqPublish();
	const announced = mock(() => {});
	el.broadcast.announce.subscribe(announced);
	try {
		// Exercise the real device owners without starting a Web Audio graph in Bun.
		el.audio.in.capture.peek()?.close();
		el.connectedCallback();
		await settle();
		el.source = "camera";
		if (timing === "open") mic.resolve(stream);
		await settle();
		expect(el.sources.audio.peek()?.out.state.peek().kind).toBe(timing === "open" ? "live" : "prompting");
		expect(stop).not.toHaveBeenCalled();
		const error = new DOMException("unavailable", name);
		camera.reject(error);
		await settle();
		if (timing === "pending") mic.resolve(stream);
		await settle();
		expect(stop).toHaveBeenCalledTimes(1);
		expect(announced).not.toHaveBeenCalled();
		expect(el.source).toBeUndefined();
		expect(el.sources.video.peek()).toBeUndefined();
		expect(el.sources.audio.peek()).toBeUndefined();
		// The failure outlives the source it deselected, until the next selection.
		expect(el.out.error.peek()).toBe(error);
		expect(el.startupError.peek()).toBe(error);
		el.source = "camera";
		el.visible = "never";
		await settle();
		expect(el.source).toBe("camera");
		expect(el.sources.video.peek()).toBeDefined();
		// A hidden camera is not deselected, so its own failure stands until it is.
		expect(el.out.error.peek()).toBe(error);
		el.source = undefined;
		await settle();
		expect(el.out.error.peek()).toBeUndefined();
	} finally {
		el.close();
		if (original) Object.defineProperty(navigator, "mediaDevices", original);
		else Reflect.deleteProperty(navigator, "mediaDevices");
	}
});

// A relay over mock transports that admits every session, recording the credential each dial presents
// and the broadcasts the latest session announces.
function relay() {
	const dialed = new Signal<readonly (string | null)[]>([]);
	const announced = new Signal<readonly string[]>([]);
	const served: MockTransport[] = [];
	const stub = function StubWebTransport(target: string | URL) {
		dialed.update((jwts) => [...jwts, new URL(target).searchParams.get("jwt")]);
		const pair = createMockTransportPair(ALPN_06);
		served.push(pair.server);
		const consume = new Moq.Origin.Producer();
		const session = served.length;
		void (async () => {
			for await (const { kind, prefix } of consume.announced()) {
				if (served.length !== session) break;
				announced.update((paths) =>
					kind === "present"
						? [...paths, String(prefix)].sort()
						: paths.filter((path) => path !== String(prefix)),
				);
			}
		})();
		announced.set([]);
		void accept({ transport: pair.server, url: new URL(target), consume });
		return pair.client;
	};
	const installed = stubGlobals({ WebTransport: stub });
	return { dialed, announced, served, [Symbol.dispose]: () => installed[Symbol.dispose]() };
}

// The case #11957 asks for: one page-owned connection with renewing tokens behind several elements.
test("a shared connection renews its credential across an expiry and outlives one element", async () => {
	using _media = installMicrophoneCapture();
	using server = relay();
	const tokens = new Signal<readonly string[]>(["first"]);
	const shared = new Moq.Connection({
		url: new URL("https://relay.test/"),
		versions: ["moq-lite-06"],
		websocket: false,
		tokens,
		backoff: { initial: Duration.millis(1), multiplier: 2, max: Duration.millis(1), timeout: null },
	});
	const a = new MoqPublish();
	const b = new MoqPublish();
	try {
		a.name = Moq.Path.from("a.hang");
		b.name = Moq.Path.from("b.hang");
		for (const el of [a, b]) {
			el.source = "microphone";
			el.muted = true;
			el.connection = shared;
			el.connectedCallback();
		}
		await clock.drive(waitFor(shared.status, (status) => status === "connected"));
		expect(a.broadcast.in.origin.peek()).toBe(shared.origin.peek());
		expect(b.broadcast.in.origin.peek()).toBe(shared.origin.peek());
		await clock.drive(waitFor(server.announced, (paths) => paths.length === 2));
		expect(server.announced.peek()).toEqual(["a.hang", "b.hang"]);

		// The relay expires the admitted session; the page has already renewed its token.
		tokens.set(["second"]);
		server.served[0]?.close({ closeCode: SessionCode.Expired, reason: "expired" });
		await clock.drive(waitFor(server.dialed, (jwts) => jwts.includes("second")));
		await clock.drive(waitFor(shared.status, (status) => status === "connected"));
		expect(shared.error.peek()).toBeUndefined();
		expect(server.dialed.peek()).toEqual(["first", "second"]);
		// The redialed session announces both broadcasts again.
		await clock.drive(waitFor(server.announced, (paths) => paths.length === 2));
		expect(server.announced.peek()).toEqual(["a.hang", "b.hang"]);

		// One element leaving releases nothing the other still runs on.
		a.close();
		await clock.drive(yieldNow());
		expect(shared.closed.peek()).toBeUndefined();
		expect(shared.status.peek()).toBe("connected");
		expect(b.broadcast.in.origin.peek()).toBe(shared.origin.peek());
		expect(b.broadcast.enabled.peek()).toBe(true);
		await clock.drive(waitFor(server.announced, (paths) => paths.length === 1));
		expect(server.announced.peek()).toEqual(["b.hang"]);
	} finally {
		a.close();
		b.close();
		shared.close();
	}
});
