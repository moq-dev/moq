import { afterAll, expect, mock, spyOn, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { FakeElement, Registry, stubGlobals } from "@moq/common/test";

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

// Ignoring the replaced attribute would publish the camera an `invisible` page meant to hide.
test("the replaced invisible attribute suspends the element", async () => {
	const el = new MoqPublish();
	try {
		el.connectedCallback();
		await settle();
		expect(() => el.attributeChangedCallback("invisible", null, "")).toThrow('visible="never"');
		await settle();
		expect(el.connection.enabled.peek()).toBe(false);
		el.attributeChangedCallback("invisible", "", null);
		await settle();
		expect(el.connection.enabled.peek()).toBe(true);
		expect(() => {
			Reflect.set(el, "invisible", true);
		}).toThrow("visible");
		expect(el.visible).toBe("never");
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
	el.broadcast.in.announce.subscribe(announced);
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
		expect(el.cameraError.peek()).toBe(error);
		el.source = "camera";
		el.visible = "never";
		await settle();
		expect(el.source).toBe("camera");
		expect(el.cameraError.peek()).toBeUndefined();
	} finally {
		el.close();
		if (original) Object.defineProperty(navigator, "mediaDevices", original);
		else Reflect.deleteProperty(navigator, "mediaDevices");
	}
});
