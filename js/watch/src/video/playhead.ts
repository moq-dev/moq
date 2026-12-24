import { Duration } from "@moq/clock";
import type * as Catalog from "@moq/hang/catalog";

// How far the incoming rendition may still trail the picture it replaces when we promote it,
// absorbing scheduling noise so the switch doesn't hinge on landing inside a single frame
// interval. The decoder holds the old picture until the promoted rendition has one as new, so this
// also bounds how long a switch can freeze the picture at normal delivery, never a visible step back.
const SLACK = Duration.millis(100);

/**
 * How far behind live a rendition's playhead can sit while still being at its own live edge.
 *
 * Its catalog `delay` behind the broadcast's earliest rendition, plus its own spread: frames arrive
 * one group at a time, so the sync buffer has to cover the group cadence or playback starves
 * between groups. The catalog `jitter` wins. Otherwise assume the publisher flushes each frame as
 * it's encoded, so a frame interval is the longest we wait. Undefined when the catalog declares
 * none of them.
 */
export function renditionJitter(config: Catalog.VideoConfig): Duration | undefined {
	const delay = renditionDelay(config);
	return delay?.network.add(delay.extra);
}

/** A rendition's network spread and catalog presentation offset. */
export interface RenditionDelay {
	network: Duration;
	extra: Duration;
}

/** Split a rendition's jitter target into network and catalog portions. */
export function renditionDelay(config: Catalog.VideoConfig): RenditionDelay | undefined {
	let network: Duration | undefined;
	if (config.jitter !== undefined) network = Duration.millis(config.jitter);
	else if (config.framerate) network = Duration.millis(Math.ceil(1000 / config.framerate));
	if (network === undefined && config.delay === undefined) return undefined;
	return { network: network ?? Duration.ZERO, extra: Duration.millis(config.delay ?? 0) };
}

/** The playheads involved in promoting a new rendition. */
export interface CaughtUp {
	/** The incoming rendition's playhead: the most recent timestamp it has rendered. */
	playhead: Duration;

	/** The outgoing rendition's playhead, or undefined when it has rendered nothing. */
	active?: Duration;
}

/**
 * Whether the incoming rendition has caught up enough to take over the picture.
 *
 * The bar is the outgoing playhead rather than the live edge, which is a moving target: the sync
 * buffer grows the moment a coarser rendition is selected, dropping live below the outgoing
 * playhead, and it runs ahead of both playheads whenever delivery is late, because the sync
 * reference only ever moves down. Barring on live would promote in the first case (replaying
 * everything between the two playheads) and stall the switch outright in the second. Waiting on
 * the outgoing playhead always terminates: live recovers at wall-clock rate, and the incoming
 * rendition fills its buffer meanwhile.
 */
export function caughtUp(props: CaughtUp): boolean {
	// Nothing is rendering from the outgoing rendition, so there's no picture to step back from.
	if (props.active === undefined) return true;

	return props.playhead.add(SLACK).ge(props.active);
}

/** The rendition delays that can be present during a track handoff. */
export interface SwitchJitter {
	/** The delay required by the rendition currently on screen. */
	active?: Duration;

	/** The delay required by the rendition preparing to replace it. */
	pending?: Duration;
}

/** The delay Sync must cover while a rendition switch is in flight. */
export function switchJitter(props: SwitchJitter): Duration | undefined {
	if (props.active === undefined) return props.pending;
	if (props.pending === undefined) return props.active;
	return props.active.max(props.pending);
}

/** The larger split target required while a rendition switch is in flight. */
export function switchDelay(props: { active?: RenditionDelay; pending?: RenditionDelay }): RenditionDelay | undefined {
	if (props.active === undefined) return props.pending;
	if (props.pending === undefined) return props.active;
	return props.active.network.add(props.active.extra).ge(props.pending.network.add(props.pending.extra))
		? props.active
		: props.pending;
}
