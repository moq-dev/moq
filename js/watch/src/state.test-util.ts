import { Signal } from "@moq/signals";
import type { Status } from "./broadcast.ts";
import type { Cause } from "./flow.ts";
import type { Hidden } from "./video/renderer.ts";

type Renditions = { renditions: Record<string, { codec: string }> };

/** Every signal a player's state is made from, playing video beside audio until a test says otherwise. */
export function fakePlayer() {
	const connection = {
		url: new Signal<URL | undefined>(new URL("https://relay.test/")),
		status: new Signal<"connecting" | "connected" | "disconnected">("connected"),
		error: new Signal<Error | undefined>(undefined),
		failure: new Signal<Error | undefined>(undefined),
		enabled: new Signal(true),
		closed: new Signal<Error | null | undefined>(undefined),
	};
	const broadcast = {
		out: {
			status: new Signal<Status>("live"),
			active: new Signal<object | undefined>({}),
			error: new Signal<Error | undefined>(undefined),
		},
		catalogError: new Signal<Error | undefined>(undefined),
	};
	const media = (codec: string) => ({
		cause: new Signal<Cause | undefined>("network"),
		in: { enabled: new Signal(true) },
		out: {
			stalled: new Signal(false),
			error: new Signal<Error | undefined>(undefined),
			blocked: new Signal(false),
		},
		source: {
			out: {
				catalog: new Signal<Renditions | undefined>({ renditions: { main: { codec } } }),
				config: new Signal<object | undefined>({ codec }),
				error: new Signal<Error | undefined>(undefined),
			},
		},
	});
	return {
		connection: new Signal<typeof connection | undefined>(connection),
		broadcast: new Signal(broadcast),
		video: media("avc1.640028"),
		audio: media("opus"),
		renderer: {
			hidden: new Signal<Hidden | undefined>(undefined),
			out: { error: new Signal<Error | undefined>(undefined) },
		},
		controls: {
			enabled: new Signal(true),
			paused: new Signal(false),
			mode: new Signal<"live" | "dvr">("live"),
			delay: new Signal<"auto" | "instant">("auto"),
		},
	};
}
