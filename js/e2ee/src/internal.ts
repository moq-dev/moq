// Package-private state the public modules share without exporting it.
import type { Track as NetTrack } from "@moq/net";
import type { Claim, Keys } from "./key.ts";
import type { Pump } from "./pump.ts";
import type { Terminal } from "./terminal.ts";

/** State one track producer shares with its groups. */
export interface Writer {
	pump: Pump;
	// The net track's committed info, which every timestamp is rescaled to before encryption.
	track: Pick<NetTrack.Info, "timescale">;
	// Set by release or abort: no new writes, including on existing groups.
	closed: boolean;
	aborted?: Error;
	// The track's claim. A group holding this writer keeps its scope's claims alive while it can
	// still encrypt under its start.
	claim: Claim;
}

/** State one track subscriber shares with its groups. */
export interface Reader {
	// One open in flight across the stream track's groups; net reads wait outside it.
	pump: Pump;
	keys: Keys;
	terminal: Terminal;
}
