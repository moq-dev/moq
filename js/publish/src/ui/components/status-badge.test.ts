import { expect, onTestFinished, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Path } from "@moq/net";
import { Prefixes } from "@moq/net/prefix";
import { Effect, Signal } from "@moq/signals";
import { manual } from "../../../../net/src/mock.ts";
import { Camera, Microphone, type State } from "../../source/index.ts";
import { deriveStatus, type Status, statusBadge } from "./status-badge.ts";

const healthy: Status = {
	url: new URL("https://example.org"),
	connection: "connected",
	granted: true,
	announced: true,
	video: "ready",
	audio: "ready",
};

test.each<[string, Status["video"], Status["audio"]]>([
	["Camera denied", "denied", "ready"],
	["Microphone denied", "ready", "denied"],
	["Camera and microphone denied", "denied", "denied"],
	["Camera and microphone failed", "denied", "lost"],
	["Camera failed", "lost", "off"],
	["Video failed", "failed", "ready"],
	["Audio failed", "ready", "failed"],
	["Video and audio failed", "failed", "failed"],
	["Click to enable audio", "ready", "gesture"],
	["Waiting for camera", "opening", "ready"],
	["Waiting for camera and microphone", "opening", "opening"],
	["Starting video", "starting", "ready"],
	["Starting audio", "off", "starting"],
	["No source", "off", "off"],
	["Video only", "ready", "off"],
	["Audio only", "off", "ready"],
	["Live", "ready", "ready"],
])("%s: video %s, audio %s", (text, video, audio) => {
	expect(deriveStatus({ ...healthy, video, audio }).text).toBe(text);
});

test("a click comes after what no click fixes", () => {
	expect(deriveStatus({ ...healthy, video: "failed", audio: "gesture" }).text).toBe("Video failed");
	expect(deriveStatus({ ...healthy, granted: false, audio: "gesture" }).text).toBe("Name not allowed");
});

type Catalog = { enabled?: boolean };

/** The signals `<moq-publish>` exposes for a healthy camera with no viewers, and its badge. */
function setup() {
	const clock = manual();
	const globals = stubGlobals({
		document: { createElement: () => ({ dataset: {}, append() {} }) },
	});
	const state = {
		status: new Signal("connected"),
		grant: new Signal<{ publish: Prefixes } | undefined>(undefined),
		name: new Signal(Path.from("room/me.hang")),
		announce: new Signal(true),
		muted: new Signal(false),
		blocked: new Signal<"gesture" | "failed" | undefined>(undefined),
		video: media(),
		audio: media(),
	};
	const holder = (type: typeof Camera | typeof Microphone, device: Signal<State>) =>
		new Signal(Object.assign(Object.create(type.prototype), { out: { state: device } }));
	const encoder = (track: ReturnType<typeof media>, extra = {}) => ({
		in: { enabled: track.enabled, capture: new Signal({ in: { source: track.source }, ...extra }) },
		// Idle: an audio encoder waits for a subscriber.
		out: { catalog: track.catalog, error: new Signal(undefined), active: new Signal(false) },
		failed: track.failed,
	});
	const publish = {
		out: {
			connection: new Signal({
				url: new Signal(healthy.url),
				status: state.status,
				auth: new Signal({ grant: state.grant }),
			}),
		},
		broadcast: { in: { name: state.name, announce: state.announce } },
		sources: {
			video: holder(Camera, state.video.device),
			audio: holder(Microphone, state.audio.device),
		},
		video: encoder(state.video),
		audio: { ...encoder(state.audio, { blocked: state.blocked }), muted: state.muted },
	};

	const effect = new Effect();
	// Only the text node's content is read back, which is the last element created.
	const created: { dataset: { variant?: string }; textContent?: string }[] = [];
	const create = document.createElement;
	document.createElement = ((tag: string) => {
		const element = create(tag) as never;
		created.push(element);
		return element;
	}) as never;
	statusBadge(effect, publish as never);
	const [wrapper, , text] = created;

	onTestFinished(() => {
		effect.close();
		globals[Symbol.dispose]();
		clock[Symbol.dispose]();
	});
	return {
		...state,
		/** The badge once every effect has run, checking its color agrees about being live. */
		async read() {
			for (let i = 0; i < 3; i++) await yieldNow();
			expect(wrapper.dataset.variant === "live").toBe(text.textContent === "LIVE");
			return text.textContent;
		},
	};
}

function media() {
	return {
		enabled: new Signal(true),
		device: new Signal<State>({ kind: "live", media: {} }),
		source: new Signal<object | undefined>({}),
		catalog: new Signal<Catalog | undefined>({}),
		failed: new Signal(false),
	};
}

test("an idle publisher with no viewers and no grant is live", async () => {
	expect(await setup().read()).toBe("LIVE");
});

test("startup names what it waits for until the broadcast is announced", async () => {
	const env = setup();
	env.announce.set(false);
	for (const track of [env.video, env.audio]) {
		track.device.set({ kind: "prompting" });
		track.source.set(undefined);
		track.catalog.set(undefined);
	}
	expect(await env.read()).toBe("WAITING FOR CAMERA AND MICROPHONE");
	env.video.source.set({});
	expect(await env.read()).toBe("WAITING FOR MICROPHONE");
	env.video.catalog.set({});
	env.audio.source.set({});
	expect(await env.read()).toBe("STARTING AUDIO");
	env.audio.catalog.set({});
	expect(await env.read()).toBe("STARTING");
	env.announce.set(true);
	expect(await env.read()).toBe("LIVE");
});

test("an ungranted name is refused until a later grant or another name fits", async () => {
	const env = setup();
	const grant = (...prefixes: string[]) => env.grant.set({ publish: Prefixes.parse(prefixes) });
	grant("lobby");
	expect(await env.read()).toBe("NAME NOT ALLOWED");
	grant("lobby", "room");
	expect(await env.read()).toBe("LIVE");
	grant();
	expect(await env.read()).toBe("NAME NOT ALLOWED");
	grant("lobby");
	env.name.set(Path.from("lobby/me.hang"));
	expect(await env.read()).toBe("LIVE");
});

test.each(["video", "audio"] as const)("a failed %s encoder is named until it recovers", async (kind) => {
	const env = setup();
	env[kind].failed.set(true);
	// A failure keeps the last config listed as disabled, and a refused codec lists none.
	for (const catalog of [{ enabled: false }, undefined]) {
		env[kind].catalog.set(catalog);
		expect(await env.read()).toBe(`${kind.toUpperCase()} FAILED`);
	}
	env[kind].failed.set(false);
	expect(await env.read()).toBe(`STARTING ${kind.toUpperCase()}`);
	env[kind].catalog.set({});
	expect(await env.read()).toBe("LIVE");
});

test("audio held for the first gesture asks for a click", async () => {
	const env = setup();
	env.blocked.set("gesture");
	env.audio.catalog.set(undefined);
	expect(await env.read()).toBe("CLICK TO ENABLE AUDIO");
	env.blocked.set("failed");
	expect(await env.read()).toBe("AUDIO FAILED");
	env.blocked.set(undefined);
	expect(await env.read()).toBe("STARTING AUDIO");
	env.audio.catalog.set({});
	expect(await env.read()).toBe("LIVE");

	// A replacement graph that fails leaves the running one, and its config, in place.
	env.blocked.set("failed");
	expect(await env.read()).toBe("LIVE");
});

test("a camera that comes back restores the badge", async () => {
	const env = setup();
	env.video.device.set({ kind: "prompting" });
	env.video.source.set(undefined);
	expect(await env.read()).toBe("WAITING FOR CAMERA");
	env.video.device.set({ kind: "ended", reason: "error", error: new Error("unplugged") });
	expect(await env.read()).toBe("CAMERA FAILED");
	env.video.device.set({ kind: "live", media: {} });
	env.video.source.set({});
	expect(await env.read()).toBe("LIVE");
});

test("muting and hiding narrow the badge, and showing waits for the new config", async () => {
	const env = setup();
	env.muted.set(true);
	expect(await env.read()).toBe("VIDEO ONLY");
	env.muted.set(false);
	env.video.enabled.set(false);
	env.video.catalog.set({ enabled: false });
	expect(await env.read()).toBe("AUDIO ONLY");
	env.video.enabled.set(true);
	expect(await env.read()).toBe("STARTING VIDEO");
	env.video.catalog.set({});
	expect(await env.read()).toBe("LIVE");
});
