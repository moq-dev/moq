import { Duration } from "@moq/clock";

/**
 * How much longer than a player's own delay its subscription keeps a group. The group its buffer
 * starts with is that old as it is asked for, so without this it expires on its way. Mirrors
 * `moq_mux::container`'s `HEADROOM`.
 * @internal
 */
export const HEADROOM = Duration.millis(500);

/** Where a consumer stands against its join. @internal */
export interface Place {
	/** The first group read. */
	group: bigint;
	/**
	 * Whether it has read past the live edge it joined at, so nothing it still wants is older than its
	 * own delay.
	 */
	settled: boolean;
}
