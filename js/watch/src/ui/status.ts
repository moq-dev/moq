import type { Getter } from "@moq/signals";
import type { PlayerState } from "../player.ts";

/** All a status component reads from the player. Those with a button add the action it takes. */
export type Watched = { readonly out: { readonly state: Getter<PlayerState> } };

/** What the status pill says, and how it looks. */
export type Badge = { variant: "live" | "dvr" | "paused" | "loading" | "connecting" | "error"; text: string };

/** The status pill for `state`, or undefined where a center notice says more. */
export function badge(state: PlayerState): Badge | undefined {
	switch (state.kind) {
		case "idle":
			return state.reason === "no-url" ? { variant: "error", text: "No URL" } : undefined;
		case "connecting":
			if (state.retry) return { variant: "error", text: "Disconnected" };
			return { variant: "connecting", text: "Connecting" };
		case "loading":
			return { variant: "loading", text: "Loading" };
		case "paused":
			return { variant: "paused", text: "Paused" };
		case "buffering":
		case "playing":
			return state.live ? { variant: "live", text: "Live" } : { variant: "dvr", text: "DVR" };
		case "failed":
			return state.source === "connection" ? { variant: "error", text: "Disconnected" } : undefined;
		case "offline":
		case "unsupported":
			return undefined;
	}
}

/** Whether the viewer paused playback, whatever else the player is doing. */
export function isPaused(state: PlayerState): boolean {
	return state.kind === "paused" || ("paused" in state && state.paused);
}

/** Whether media is on, which the notices about part of it are for. */
export function isOn(state: PlayerState): state is Extract<PlayerState, { kind: "buffering" | "playing" }> {
	return state.kind === "buffering" || state.kind === "playing";
}

/** Whether to show a spinner: the player is waiting on data, not on the viewer. */
export function isWaiting(state: PlayerState): boolean {
	return state.kind === "buffering" || (state.kind === "loading" && !state.paused);
}
