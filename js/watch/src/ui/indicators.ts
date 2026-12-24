import type { Connection } from "@moq/net";
import type { Effect, Getter } from "@moq/signals";
import type { Broadcast, Status } from "../broadcast.ts";
import type { Player } from "../player.ts";
import { primary, videoError } from "./components/primary.ts";

type Input = {
	url?: URL;
	connection: Connection.Status;
	broadcast: Status;
	connectionError?: Error;
	broadcastError?: Error;
	videoError?: Error;
	paused: boolean;
	codec?: { kind: "video" | "audio"; names: string[] };
	videoStalled: boolean;
	audioStalled: boolean;
	audioBlocked: boolean;
};

type Badge = { variant: "live" | "loading" | "connecting" | "error"; text: string };

function badge({ url, connection, broadcast, videoError }: Input): Badge | undefined {
	// The center overlay already explains these states.
	if (broadcast === "offline" || broadcast === "error" || broadcast === "unsupported") return;
	if (!url) return { variant: "error", text: "No URL" };
	if (connection === "disconnected") return { variant: "error", text: "Disconnected" };
	if (connection === "connecting" || broadcast === "connecting") return { variant: "connecting", text: "Connecting" };
	// Neither loading nor live once its video failed, which the center notice says.
	if (videoError) return;
	if (broadcast === "loading") return { variant: "loading", text: "Loading" };
	return { variant: "live", text: "Live" };
}

// What a viewer sees. The live badge describes the broadcast and can coexist with the spinner.
export function indicators(input: Input) {
	const { broadcast, videoStalled, audioStalled, audioBlocked, paused, codec } = input;
	const { connectionError, broadcastError, videoError } = input;
	const online = broadcast === "loading" || broadcast === "live";
	let unsupported: string | undefined;
	if (broadcast === "unsupported") unsupported = "Update your player to watch this broadcast";
	else if (online && codec) {
		unsupported = `This ${codec.kind} codec is not supported by your browser`;
		if (codec.names.length) unsupported += `: ${codec.names.join(", ")}`;
	}

	// A connection that gave up explains more than an older refusal of the broadcast. Its error means
	// nothing to a viewer, and the connection already logged it.
	let refused: string | undefined;
	if (connectionError) refused = "Could not connect";
	else if (broadcastError) {
		refused = "This broadcast was refused";
		if (broadcastError.message) refused += `: ${broadcastError.message}`;
	}

	// Anything that already explains why nothing plays takes the center.
	const failed = online && !refused && !unsupported && videoError ? "Could not play this video" : undefined;

	return {
		badge: badge(input),
		buffering:
			online &&
			!paused &&
			!videoError &&
			codec?.kind !== "video" &&
			// Audio the browser blocks waits on the viewer, not on data.
			(broadcast === "loading" || videoStalled || (audioStalled && !audioBlocked)),
		audioBlocked: audioBlocked && online && !paused && !refused && !unsupported,
		offline: broadcast === "offline",
		failed,
		refused,
		unsupported,
	};
}

/** The shared status of the center notices and live badge. */
export type Indicators = Getter<ReturnType<typeof indicators> | undefined>;

type Viewer = Pick<Player, "video" | "audio" | "broadcast"> & {
	connection: Pick<Connection, "status" | "url" | "error">;
	/** The connection in use when it can be swapped, as `<moq-watch>`'s can; otherwise `connection`. */
	out?: {
		readonly connection: Getter<Pick<Connection, "status" | "url" | "error">>;
		/** The broadcast being played when it can move to an archive; otherwise `broadcast`. */
		readonly broadcast?: Getter<Broadcast>;
	};
	controls: Pick<Player["in"], "paused" | "delay">;
};

/** Follow the same player and connection signals in the custom element and headless playback. */
export function observeIndicators(parent: Effect, player: Viewer): Indicators {
	return parent.computed((effect) => {
		const { video, audio, controls } = player;
		const broadcast = player.out?.broadcast ? effect.get(player.out.broadcast) : player.broadcast;
		const connection = player.out ? effect.get(player.out.connection) : player.connection;
		const { kind, source } = primary(effect, player);
		// Startup can finish while disabled renditions are still being checked.
		const codec = effect.get(source.out.error)
			? {
					kind,
					names: [
						...new Set(Object.values(effect.get(source.out.catalog)?.renditions ?? {}).map((r) => r.codec)),
					],
				}
			: undefined;
		return indicators({
			url: effect.get(connection.url),
			connection: effect.get(connection.status),
			connectionError: effect.get(connection.error),
			broadcast: effect.get(broadcast.out.status),
			broadcastError: effect.get(broadcast.out.error),
			videoError: videoError(effect, player),
			paused: effect.get(controls.paused),
			codec,
			videoStalled: !!effect.get(video.source.out.config) && effect.get(video.out.stalled),
			// The ring starts stalled and drains when disabled. Only downloaded audio can buffer, so
			// not audio that failed.
			audioStalled:
				effect.get(audio.in.enabled) &&
				!!effect.get(audio.source.out.config) &&
				!effect.get(audio.out.error) &&
				effect.get(controls.delay) !== "instant" &&
				effect.get(audio.out.stalled),
			audioBlocked: effect.get(audio.blocked),
		});
	});
}
