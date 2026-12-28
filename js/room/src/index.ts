/**
 * Headless multi-participant rooms over MoQ.
 *
 * A room is a path prefix. The connection URL and token root already carry it;
 * this package has no service and no storage. Participants are discovered from
 * the announce stream, identity is the path before `camera`/`screen`, and each
 * participant publishes `{identity}/camera.hang` (camera + mic, hd/sd) and
 * `{identity}/screen.hang` (screenshare, whose announce/unannounce is the share
 * lifecycle).
 *
 * @module
 */

/** Re-export of {@link https://www.npmjs.com/package/@moq/clock | @moq/clock}, the time units this package's signatures take. */
export * as Clock from "@moq/clock";

/** Chat messages exchanged in the room. */
export * as Chat from "./chat.ts";
export { Local, type LocalControls, type LocalOutput, type LocalProps } from "./local.ts";
/** The `hang/*.json` user and presence tracks each participant serves, for apps that publish or read them directly. */
export * as Metadata from "./metadata.ts";
/** The room path convention, `{identity}/{camera|screen}.hang`, for apps that parse announcements themselves. */
export * as Paths from "./path.ts";
export {
	Member,
	type MemberOutput,
	type MemberProps,
	Remote,
	type RemoteInput,
	type RemoteOutput,
	type RemoteProps,
} from "./remote.ts";
export { Room, type RoomOutput, type RoomProps } from "./room.ts";
export {
	type Participant,
	Roster,
	type RosterControls,
	type RosterInput,
	type RosterOutput,
	type RosterProps,
} from "./roster.ts";
export type { Source } from "./source.ts";
export { type Claims, claims } from "./token.ts";
