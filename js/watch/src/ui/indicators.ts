import type { Connection } from "@moq/net";
import type { Effect, Getter } from "@moq/signals";
import type { Status } from "../broadcast.ts";
import type { Player } from "../player.ts";
import { primary } from "./components/primary.ts";

type Input = {
	url?: URL;
	connection: Connection.Status;
	broadcast: Status;
	connectionError?: Error;
	broadcastError?: Error;
	paused: boolean;
	videoUnsupported: boolean;
	codec?: { kind: "video" | "audio"; names: string[] };
	videoStalled: boolean;
	audioStalled: boolean;
};

type Badge = { variant: "live" | "loading" | "connecting" | "error"; text: string };

function badge({ url, connection, broadcast }: Input): Badge | undefined {
	// The center overlay already explains these states.
	if (broadcast === "offline" || broadcast === "error" || broadcast === "unsupported") return;
	if (!url) return { variant: "error", text: "No URL" };
	if (connection === "disconnected") return { variant: "error", text: "Disconnected" };
	if (connection === "connecting" || broadcast === "connecting") return { variant: "connecting", text: "Connecting" };
	if (broadcast === "loading") return { variant: "loading", text: "Loading" };
	return { variant: "live", text: "Live" };
}

// What a viewer sees. The live badge describes the broadcast and can coexist with the spinner.
function indicators(input: Input) {
	const { broadcast, videoStalled, audioStalled, paused, videoUnsupported, codec, connectionError, broadcastError } =
		input;
	const online = broadcast === "loading" || broadcast === "live";
	let unsupported: string | undefined;
	if (broadcast === "unsupported") unsupported = "Update your player to watch this broadcast";
	else if (online && codec) {
		unsupported = `This ${codec.kind} codec is not supported by your browser`;
		if (codec.names.length) unsupported += `: ${codec.names.join(", ")}`;
	}

	// A connection that gave up explains more than an older refusal of the broadcast.
	let refused: string | undefined;
	if (connectionError || broadcastError) {
		refused = connectionError ? "Could not connect" : "This broadcast was refused";
		const message = (connectionError ?? broadcastError)?.message;
		if (message) refused += `: ${message}`;
	}

	return {
		badge: badge(input),
		buffering: online && !paused && !videoUnsupported && (broadcast === "loading" || videoStalled || audioStalled),
		offline: broadcast === "offline",
		refused,
		unsupported,
	};
}

/** The shared status of the center notices and live badge. */
export type Indicators = Getter<ReturnType<typeof indicators> | undefined>;

type Viewer = Pick<Player, "video" | "audio" | "broadcast"> & {
	connection: Pick<Connection, "status" | "url" | "error">;
	controls: Pick<Player["in"], "paused" | "delay">;
};

/** Follow the same player and connection signals in the custom element and headless playback. */
export function observeIndicators(parent: Effect, player: Viewer): Indicators {
	return parent.computed((effect) => {
		const { video, audio, broadcast, connection, controls } = player;
		const { kind, catalog, error } = primary(effect, player);
		const codec =
			effect.get(error)?.name === "NotSupportedError"
				? {
						kind,
						names: [...new Set(Object.values(effect.get(catalog)?.renditions ?? {}).map((r) => r.codec))],
					}
				: undefined;
		return indicators({
			url: effect.get(connection.url),
			connection: effect.get(connection.status),
			connectionError: effect.get(connection.error),
			broadcast: effect.get(broadcast.out.status),
			broadcastError: effect.get(broadcast.out.error),
			paused: effect.get(controls.paused),
			videoUnsupported: effect.get(video.source.out.error)?.name === "NotSupportedError",
			codec,
			videoStalled: !!effect.get(video.source.out.config) && effect.get(video.out.stalled),
			// The ring starts stalled and drains when disabled. Only downloaded audio can buffer.
			audioStalled:
				effect.get(audio.in.enabled) &&
				!!effect.get(audio.source.out.config) &&
				effect.get(controls.delay) !== "instant" &&
				effect.get(audio.out.stalled),
		});
	});
}
