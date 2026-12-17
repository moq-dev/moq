/**
 * Metadata subscriptions: a track's groups and frame headers without the payload. The public surface of `meta.ts`, leaving its package-internal helpers out.
 *
 * @module
 */
export {
	Consumer,
	type Frame,
	Group,
	type Item,
	Ordered,
	Subscriber,
} from "./meta.ts";
