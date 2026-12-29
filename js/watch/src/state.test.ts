import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import { Snapshot } from "@moq/json";
import { Connection, Origin, Path } from "@moq/net";
import { Effect } from "@moq/signals";
import { key } from "../../json/src/key.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { Player, type PlayerState } from "./player.ts";
import { fakePlayer } from "./state.test-util.ts";
import { observeState } from "./state.ts";
import { waitFor } from "./wait-for.test-util.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

type Fake = ReturnType<typeof fakePlayer>;
const unsupported = new DOMException("no supported renditions", "NotSupportedError");
const broken = new DOMException("invalid encoded video", "EncodingError");

// The state `player` settles on once `change` applied.
async function settle(change: (player: Fake) => void): Promise<PlayerState> {
	const player = fakePlayer();
	change(player);
	const effect = new Effect();
	try {
		const state = observeState(effect, player);
		await yieldNow();
		return state.peek();
	} finally {
		effect.close();
	}
}

const leave = (p: Fake) => p.broadcast.peek().out.status.set("offline");
const refuse = (p: Fake) => {
	p.broadcast.peek().out.status.set("error");
	p.broadcast.peek().out.error.set(new Error("unauthorized"));
};
const audioOnly = (p: Fake) => {
	p.video.source.out.catalog.set({ renditions: {} });
	p.video.source.out.config.set(undefined);
};
const playing = { kind: "playing", live: true, audioBlocked: false } as const;
const buffering = { kind: "buffering", live: true, audioBlocked: false } as const;

const cases: [string, (player: Fake) => void, PlayerState][] = [
	["playing", () => {}, playing],
	["rewound", (p) => p.controls.mode.set("dvr"), { ...playing, live: false }],
	["disabled", (p) => p.controls.enabled.set(false), { kind: "idle", reason: "disabled", paused: false }],
	["no URL", (p) => p.connection.peek()?.url.set(undefined), { kind: "idle", reason: "no-url", paused: false }],
	["loading", (p) => p.broadcast.peek().out.status.set("loading"), { kind: "loading", paused: false }],
	["offline", leave, { kind: "offline", paused: false }],
	["connecting", (p) => p.broadcast.peek().out.status.set("connecting"), { kind: "connecting", paused: false }],
	[
		"a connection turned off",
		(p) => {
			p.broadcast.peek().out.status.set("connecting");
			p.connection.peek()?.status.set("disconnected");
			p.connection.peek()?.enabled.set(false);
		},
		{ kind: "idle", reason: "disabled", paused: false },
	],
	[
		"a closed connection",
		(p) => {
			p.broadcast.peek().out.status.set("connecting");
			p.connection.peek()?.status.set("disconnected");
			p.connection.peek()?.closed.set(null);
		},
		{ kind: "idle", reason: "disabled", paused: false },
	],
	[
		"redialing",
		(p) => {
			p.broadcast.peek().out.status.set("connecting");
			p.connection.peek()?.status.set("disconnected");
			p.connection.peek()?.failure.set(new Error("unreachable"));
		},
		{ kind: "connecting", paused: false, retry: { message: "unreachable" } },
	],
	[
		// The page's own catalog is accepted before there is a session to read from.
		"a manual catalog while dialing",
		(p) => {
			p.broadcast.peek().out.active.set(undefined);
			p.connection.peek()?.status.set("connecting");
		},
		{ kind: "connecting", paused: false },
	],
	// The broadcast outlives a dropped connection while another route carries it.
	["media still arriving while redialing", (p) => p.connection.peek()?.status.set("disconnected"), playing],
	["no connection to report", (p) => p.connection.set(undefined), playing],
	[
		"a connection that gave up",
		(p) => p.connection.peek()?.error.set(new Error("unauthorized")),
		{ kind: "failed", source: "connection", message: "unauthorized", paused: false },
	],
	["a refused broadcast", refuse, { kind: "failed", source: "broadcast", message: "unauthorized", paused: false }],
	[
		"an unreadable catalog",
		(p) => {
			refuse(p);
			p.broadcast.peek().catalogError.set(new Error("unauthorized"));
		},
		{ kind: "failed", source: "catalog", message: "unauthorized", paused: false },
	],
	[
		"a catalog too new",
		(p) => p.broadcast.peek().out.status.set("unsupported"),
		{ kind: "unsupported", reason: "catalog", message: "the catalog needs a newer player", paused: false },
	],
	[
		"unsupported video",
		(p) => {
			p.video.source.out.error.set(unsupported);
			p.video.source.out.config.set(undefined);
		},
		{
			kind: "unsupported",
			reason: "video",
			codecs: ["avc1.640028"],
			message: "no supported renditions",
			paused: false,
		},
	],
	[
		"unsupported audio alone",
		(p) => {
			audioOnly(p);
			p.audio.source.out.error.set(unsupported);
		},
		{ kind: "unsupported", reason: "audio", codecs: ["opus"], message: "no supported renditions", paused: false },
	],
	[
		"failed video",
		(p) => p.video.out.error.set(broken),
		{ kind: "failed", source: "video", message: "invalid encoded video", paused: false },
	],
	[
		"video the publisher withdrew after it failed",
		(p) => {
			p.video.out.error.set(broken);
			p.video.source.out.config.set(undefined);
		},
		playing,
	],
	[
		"failed audio alone",
		(p) => {
			audioOnly(p);
			p.audio.out.error.set(new Error());
		},
		{ kind: "failed", source: "audio", message: "Error", paused: false },
	],
	[
		"a lost canvas",
		(p) => p.renderer.out.error.set(new Error("context lost")),
		{ kind: "failed", source: "renderer", message: "context lost", paused: false },
	],
	[
		"a lost canvas with no video for it",
		(p) => {
			audioOnly(p);
			p.renderer.out.error.set(new Error("context lost"));
		},
		playing,
	],
	[
		"failed audio beside video",
		(p) => p.audio.out.error.set(broken),
		{ ...playing, secondaryError: { source: "audio", kind: "failed", message: "invalid encoded video" } },
	],
	[
		"unsupported audio beside video",
		(p) => p.audio.source.out.error.set(unsupported),
		{
			...playing,
			secondaryError: {
				source: "audio",
				kind: "unsupported",
				codecs: ["opus"],
				message: "no supported renditions",
			},
		},
	],
	["paused", (p) => p.controls.paused.set(true), { kind: "paused", live: true }],
	[
		"paused while rewound and stalled",
		(p) => {
			p.controls.paused.set(true);
			p.controls.mode.set("dvr");
			p.video.out.stalled.set(true);
		},
		{ kind: "paused", live: false },
	],
	["stalled video", (p) => p.video.out.stalled.set(true), { ...buffering, cause: "network" }],
	[
		"stalled on evicted video, whatever audio waits on",
		(p) => {
			p.video.out.stalled.set(true);
			p.video.cause.set("evicted");
			p.audio.out.stalled.set(true);
		},
		{ ...buffering, cause: "evicted" },
	],
	[
		"stalled on the audio decoder",
		(p) => {
			p.audio.out.stalled.set(true);
			p.audio.cause.set("decoder");
		},
		{ ...buffering, cause: "decoder" },
	],
	[
		"an audio graph still loading",
		(p) => {
			p.audio.out.stalled.set(true);
			p.audio.cause.set(undefined);
		},
		buffering,
	],
	[
		"muted audio, whose ring reads stalled",
		(p) => {
			p.audio.in.enabled.set(false);
			p.audio.out.stalled.set(true);
		},
		playing,
	],
	[
		"instant playback, which has no audio",
		(p) => {
			p.controls.delay.set("instant");
			p.audio.out.stalled.set(true);
		},
		playing,
	],
	[
		"blocked autoplay",
		(p) => {
			p.audio.out.blocked.set(true);
			p.audio.out.stalled.set(true);
		},
		{ ...playing, audioBlocked: true },
	],
	[
		"stalled video beside blocked autoplay",
		(p) => {
			p.audio.out.blocked.set(true);
			p.video.out.stalled.set(true);
		},
		{ ...buffering, audioBlocked: true, cause: "network" },
	],
	["a hidden tab", (p) => p.renderer.hidden.set("tab"), { ...playing, videoHidden: "tab" }],
	["off-screen", (p) => p.renderer.hidden.set("offscreen"), { ...playing, videoHidden: "offscreen" }],
	[
		"off-screen with nothing to see",
		(p) => {
			audioOnly(p);
			p.renderer.hidden.set("offscreen");
		},
		playing,
	],
];

describe("PlayerState", () => {
	test.each(cases)("%s", async (_, change, expected) => {
		const state = await settle(change);
		expect(state).toStrictEqual(expected);
		expect(JSON.parse(JSON.stringify(state))).toStrictEqual(expected);
		expect(structuredClone(state)).toStrictEqual(expected);
	});

	test.each(cases)("%s still says whether it is paused", async (_, change) => {
		const state = await settle((player) => {
			change(player);
			player.controls.paused.set(true);
		});
		expect(state.kind === "paused" || ("paused" in state && state.paused)).toBe(true);
	});

	// Each is worse news than everything after it, so stacking the later ones on top changes nothing.
	test("the state that explains the most wins", async () => {
		const ranked: [string, string | undefined, (player: Fake) => void][] = [
			["idle", undefined, (p) => p.connection.peek()?.url.set(undefined)],
			["failed", "connection", (p) => p.connection.peek()?.error.set(new Error("gone"))],
			["failed", "broadcast", refuse],
			["connecting", undefined, (p) => p.broadcast.peek().out.status.set("connecting")],
			["offline", undefined, leave],
			["failed", "video", (p) => p.video.out.error.set(broken)],
			["failed", "renderer", (p) => p.renderer.out.error.set(broken)],
			["loading", undefined, (p) => p.broadcast.peek().out.status.set("loading")],
			["paused", undefined, (p) => p.controls.paused.set(true)],
			["buffering", undefined, (p) => p.video.out.stalled.set(true)],
		];
		for (const [index, [kind, source]] of ranked.entries()) {
			const state = await settle((player) => {
				for (const [, , change] of ranked.slice(index).reverse()) change(player);
			});
			const shown: (string | undefined)[] = [state.kind, "source" in state ? state.source : undefined];
			expect(shown).toEqual([kind, source]);
		}
	});

	// A lent connection swapped in while the broadcast stays put must still move the state.
	test("follows a swapped connection", async () => {
		const player = fakePlayer();
		player.connection.peek()?.error.set(new Error("unauthorized"));
		const effect = new Effect();
		try {
			const state = observeState(effect, player);
			await yieldNow();
			expect(state.peek()).toMatchObject({ kind: "failed", source: "connection" });
			player.connection.set(fakePlayer().connection.peek());
			await yieldNow();
			expect(state.peek()).toEqual(playing);
		} finally {
			effect.close();
		}
	});
});

test("a mode switch after a failed catalog loads again rather than playing", async () => {
	const origin = new Origin.Producer();
	const name = Path.from("live.hang");
	const route = origin.route(name);
	const track = defined(route.broadcast.createTrack(Catalog.TRACK));
	// Its rendition's broadcast escapes the root, which a player refuses.
	const bad = Catalog.VideoConfigSchema.parse({
		codec: "avc1.42001f",
		container: { kind: "legacy" },
		broadcast: "../../x",
	});
	new Snapshot.Producer<Catalog.Root>({ track, deltas: false }).update({ video: { renditions: { bad } } }, key());
	const logged = spyOn(console, "error").mockImplementation(() => {});
	const player = new Player({ origin, name });
	const { state } = player.out;
	try {
		await waitFor(state, ({ kind }) => kind === "failed");
		const seen: PlayerState["kind"][] = [];
		const dispose = state.subscribe(({ kind }) => seen.push(kind));
		player.controls.mode.set("dvr");
		await waitFor(state, ({ kind }) => kind !== "failed");
		await yieldNow();
		dispose();
		expect(seen).toContain("loading");
		expect(seen).not.toContain("playing");
	} finally {
		player.close();
		route.close();
		origin.close();
		logged.mockRestore();
	}
});

test("a real connection turned off or closed is idle rather than connecting", async () => {
	const connection = new Connection({ enabled: false, url: new URL("https://relay.test/") });
	const player = new Player({ connection, name: Path.from("live.hang") });
	const { state } = player.out;
	const idle = { kind: "idle", reason: "disabled", paused: false } as const;
	try {
		await waitFor(state, ({ kind }) => kind === "idle");
		expect(state.peek()).toEqual(idle);
		connection.close();
		connection.enabled.set(true);
		await yieldNow();
		expect(state.peek()).toEqual(idle);
	} finally {
		player.close();
		connection.close();
	}
});

test("a real player reports its broadcast, a failed catalog, a pause, and closing", async () => {
	const origin = new Origin.Producer();
	const name = Path.from("live.hang");
	const player = new Player({ origin, name, paused: true, catalogFormat: "manual", catalog: {} });
	const { state } = player.out;
	const error = console.error;
	console.error = () => {};
	try {
		expect(state.peek()).toEqual({ kind: "connecting", paused: true });
		await waitFor(state, ({ kind }) => kind === "paused");
		expect(state.peek()).toEqual({ kind: "paused", live: true });
		player.controls.paused.set(false);
		await waitFor(state, ({ kind }) => kind === "playing");

		player.controls.catalog.set({ version: -1 });
		await waitFor(state, ({ kind }) => kind === "failed");
		expect(state.peek()).toMatchObject({ source: "catalog", paused: false });
		player.controls.catalog.set({ version: Catalog.VERSION + 1 });
		await waitFor(state, ({ kind }) => kind === "unsupported");
		expect(state.peek()).toMatchObject({ reason: "catalog" });

		player.controls.enabled.set(false);
		await waitFor(state, ({ kind }) => kind === "idle");
		player.controls.enabled.set(true);
		player.controls.catalogFormat.set("hang");
		await waitFor(state, ({ kind }) => kind === "connecting");
	} finally {
		console.error = error;
		player.close();
		origin.close();
	}
	expect(state.peek()).toEqual({ kind: "idle", reason: "disabled", paused: false });
});
