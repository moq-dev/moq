import type { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { wireOf } from "../wire.ts";
import type { Session } from "./session.ts";

const BUSY = Path.from("busy");

/**
 * Keep `session` carrying a subscription to a track `served`, the origin its peer publishes,
 * holds open with no frames, so a drain holds the session for its handover window rather than
 * closing it once it is idle.
 */
export function busy(session: Session | undefined, served: OriginProducer): void {
	if (!session) throw new Error("no session to keep busy");
	const route = served.route(BUSY);
	route.broadcast.createTrack("busy");
	const reader = wireOf(session).consume(BUSY).track("busy").subscribe().ordered();
	void reader.readFrame().catch(() => {});
}
