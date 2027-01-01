/**
 * The `hang/*.json` metadata convention: a catalog section pointing at JSON
 * snapshot tracks on the same broadcast.
 *
 * Core carries `user.json` (id, name, avatar) and `preview.json` (presence
 * booleans). An app may add its own entries to the same catalog section; this
 * module passes them through untouched. Room chat is `Chat.TRACK`.
 *
 * @module
 */

import { Duration } from "@moq/clock";
import type { Root as CatalogRoot } from "@moq/hang/catalog";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import type * as Publish from "@moq/publish";
import { Effect, type Getter, type Readonlys, readonlys, Signal } from "@moq/signals";
import type * as Watch from "@moq/watch";
import * as z from "zod/mini";

/** Delivery priority for hang metadata tracks: below the catalog, above audio. */
export const PRIORITY = 90;

// The most JSON one participant's metadata track may make us hold, in bytes: they are untrusted, and
// deltas could otherwise grow it without bound. Far above a profile, or an avatar given as a URL.
const MAX_SIZE = 64 * 1024;

/** The hang catalog tracks this package serves and reads. */
export const TRACK = {
	/** The track carrying {@link User}. */
	user: "hang/user.json",
	/** The track carrying {@link Preview}. */
	preview: "hang/preview.json",
} as const;

/** Display name, id, and avatar published on `hang/user.json`. */
export type User = {
	/** The app's own user ID, passed through uninterpreted. */
	id?: string;
	/** The display name. */
	name?: string;
	/** An avatar, such as an image URL, passed through uninterpreted. */
	avatar?: string;
	/** A display colour, such as a CSS colour, passed through uninterpreted. */
	color?: string;
};

/** Presence published on `hang/preview.json`. */
export type Preview = {
	/** Whether the participant is publishing a microphone. */
	audio?: boolean;
	/** Whether the participant is publishing a camera. */
	video?: boolean;
	/** Whether the participant is sharing a screen. */
	screen?: boolean;
	/** The display name, copied from {@link User} so a roster can show it without reading user.json. */
	name?: string;
	/** The avatar, copied from {@link User} so a roster can show it without reading user.json. */
	avatar?: string;
	/** Whether a chat message from the participant is live. */
	chat?: boolean;
	/** Whether the participant is composing a chat message. */
	typing?: boolean;
};

// A remote publisher's values are untrusted, so a consumer validates each against these. Keep them
// in step with the types above, which stay spelled out for the API docs.
const UserSchema: z.ZodMiniType<User> = z.object({
	id: z.optional(z.string()),
	name: z.optional(z.string()),
	avatar: z.optional(z.string()),
	color: z.optional(z.string()),
});

const PreviewSchema: z.ZodMiniType<Preview> = z.object({
	audio: z.optional(z.boolean()),
	video: z.optional(z.boolean()),
	screen: z.optional(z.boolean()),
	name: z.optional(z.string()),
	avatar: z.optional(z.string()),
	chat: z.optional(z.boolean()),
	typing: z.optional(z.boolean()),
});

// `hang/preview.json` wraps the presence in `info`.
const PreviewTrackSchema = z.object({ info: z.optional(PreviewSchema) });

const TrackRefSchema = z.object({ track: z.string() });

// Validates only the entries this module reads, so an app's own entries pass through.
const HangSchema = z.looseObject({ user: z.optional(TrackRefSchema), preview: z.optional(TrackRefSchema) });

/** Points a `hang` catalog section at a track. */
export type TrackRef = {
	/** The track name. */
	track: string;
};

/** The `hang` catalog section. An app's own keys pass through. */
export type HangCatalog = {
	/** Where {@link User} is published. */
	user?: TrackRef;
	/** Where {@link Preview} is published. */
	preview?: TrackRef;
};

/** A hang catalog with the optional `hang` section. */
export type ExtendedCatalog = CatalogRoot & {
	/** The section naming the metadata tracks, absent when the broadcast publishes none. */
	hang?: HangCatalog;
};

/** Signals a publisher reads when serving user metadata. */
export type UserInput = {
	/** The app's own user ID, passed through uninterpreted. */
	id: Getter<string | undefined>;
	/** The display name. */
	name: Getter<string | undefined>;
	/** An avatar, such as an image URL, passed through uninterpreted. */
	avatar: Getter<string | undefined>;
	/** A display colour, such as a CSS colour, passed through uninterpreted. */
	color: Getter<string | undefined>;
};

/** Writable user fields a publisher owns. */
export type UserFields = {
	/** The app's own user ID, passed through uninterpreted. */
	id: Signal<string | undefined>;
	/** The display name. */
	name: Signal<string | undefined>;
	/** An avatar, such as an image URL, passed through uninterpreted. */
	avatar: Signal<string | undefined>;
	/** A display colour, such as a CSS colour, passed through uninterpreted. */
	color: Signal<string | undefined>;
};

/** Seed values for {@link UserFields}. */
export type UserProps = {
	/** The app's own user ID, passed through uninterpreted. */
	id?: string | Signal<string | undefined>;
	/** The display name. */
	name?: string | Signal<string | undefined>;
	/** An avatar, such as an image URL, passed through uninterpreted. */
	avatar?: string | Signal<string | undefined>;
	/** A display colour, such as a CSS colour, passed through uninterpreted. */
	color?: string | Signal<string | undefined>;
};

/** Create the writable user signals a publisher owns. */
export function userFields(props?: UserProps): UserFields {
	return {
		id: Signal.from(props?.id),
		name: Signal.from(props?.name),
		avatar: Signal.from(props?.avatar),
		color: Signal.from(props?.color),
	};
}

/** The publication returned by {@link serve}. */
export type Served = {
	/** Finish the metadata tracks and remove their catalog entries. */
	close: () => void;
};

// Subscribers may skip the catalog update that removes the tracks when a publication closes.
const servedBroadcasts = new WeakSet<Publish.Broadcast>();

/**
 * Publish the fixed {@link TRACK} names and advertise them in the catalog's
 * `hang` section, preserving app-owned entries.
 *
 * Keep each track's JSON within 64 KiB: a larger value is logged and not published, leaving the last
 * one in place, so give a big avatar as a URL instead of inlining it.
 *
 * @throws If metadata was already served on this broadcast, even if its
 * publication has been closed. Use a new broadcast to serve again.
 */
export function serve(
	broadcast: Publish.Broadcast,
	{
		user,
		preview,
	}: {
		/** The fields to publish on user.json. */
		user: UserInput;
		/** The presence to publish on preview.json. */
		preview: Getter<Preview>;
	},
): Served {
	if (servedBroadcasts.has(broadcast)) {
		throw new Error("Metadata was already served on this broadcast. Use a new broadcast to serve again.");
	}

	broadcast.catalog.mutate((catalog) => {
		const extended = catalog as ExtendedCatalog;
		if (!extended.hang) extended.hang = {};
		extended.hang.user = { track: TRACK.user };
		extended.hang.preview = { track: TRACK.preview };
	});

	const signals = new Effect();
	signals.cleanup(() => {
		broadcast.catalog.mutate((catalog) => {
			const hang = (catalog as ExtendedCatalog).hang;
			if (!hang) return;
			delete hang.user;
			delete hang.preview;
			if (Object.keys(hang).length === 0) {
				delete (catalog as ExtendedCatalog).hang;
			}
		});
	});

	serveSnapshot(broadcast, TRACK.user, signals, (effect) => ({
		id: effect.get(user.id),
		name: effect.get(user.name),
		avatar: effect.get(user.avatar),
		color: effect.get(user.color),
	}));

	serveSnapshot(broadcast, TRACK.preview, signals, (effect) => ({
		info: effect.get(preview),
	}));

	servedBroadcasts.add(broadcast);
	return { close: () => signals.close() };
}

function serveSnapshot<T>(
	broadcast: Publish.Broadcast,
	name: string,
	effect: Effect,
	value: (effect: Effect) => T,
): void {
	effect.run((effect) => {
		const net = effect.get(broadcast.out.active);
		if (!net) return;

		// A day-long cache so a late joiner still replays the latest value. Each value is stamped
		// when written, so the track is timed.
		const track = net.createTrack(name, {
			timescale: Moq.Time.Timescale.MILLI,
			maxAge: Duration.millis(86_400_000),
			priority: PRIORITY,
		});
		if (!track) throw new Error(`the track ${name} already exists`);
		effect.cleanup(() => {
			track.finish();
			track.close();
		});

		// Readers drop a group past their budget, so never write one: a value that fits again then opens
		// a fresh group instead of a delta in the dropped one.
		const producer = new Json.Snapshot.Producer<T>({ track, maxGroupBytes: MAX_SIZE });
		effect.cleanup(() => producer.finish());

		effect.run((effect) => {
			producer.update(value(effect), Json.next(track, Moq.Time.Timestamp.fromInstant(Moq.Clock.now())));
		});
	});
}

/** The signals {@link consume} reads, and how to stop reading them. */
export type Consumed = {
	/** The latest user.json fields, each undefined until read. */
	user: Readonlys<UserInput>;
	/** The latest preview.json presence, empty until read. */
	preview: Getter<Preview>;
	/** Stop reading both tracks. */
	close: () => void;
};

/**
 * Subscribe to `user.json` and `preview.json` on a watched broadcast.
 *
 * Track names come from the catalog's `hang` section so a publisher that
 * renamed them still works. Missing sections leave the signals empty.
 */
export function consume(broadcast: Watch.BroadcastReader): Consumed {
	const user = {
		id: new Signal<string | undefined>(undefined),
		name: new Signal<string | undefined>(undefined),
		avatar: new Signal<string | undefined>(undefined),
		color: new Signal<string | undefined>(undefined),
	};
	const preview = new Signal<Preview>({});
	const signals = new Effect();

	// Each track name is its own computed, so a catalog update that leaves it alone, such as an
	// unrelated rendition or an app's own `hang` entry, keeps its subscription instead of clearing and reopening it.
	const hang = signals.computed((effect) => {
		const section = (effect.get(broadcast.out.catalog) as ExtendedCatalog | undefined)?.hang;
		if (section === undefined) return undefined;
		const parsed = HangSchema.safeParse(section);
		if (parsed.success) return parsed.data;
		console.warn("refused invalid hang catalog section:", parsed.error);
		return undefined;
	});
	const userTrack = signals.computed((effect) => effect.get(hang)?.user?.track);
	const previewTrack = signals.computed((effect) => effect.get(hang)?.preview?.track);

	signals.run((effect) => {
		const active = effect.get(broadcast.out.active);
		const track = effect.get(userTrack);
		effect.cleanup(() => {
			for (const field of Object.values(user)) field.set(undefined);
		});
		if (!active || track === undefined) return;

		subscribeJson(active, track, UserSchema, effect, (value) => {
			user.id.set(value.id);
			user.name.set(value.name);
			user.avatar.set(value.avatar);
			user.color.set(value.color);
		});
	});

	signals.run((effect) => {
		const active = effect.get(broadcast.out.active);
		const track = effect.get(previewTrack);
		effect.cleanup(() => preview.set({}));
		if (!active || track === undefined) return;

		subscribeJson(active, track, PreviewTrackSchema, effect, (value) => {
			preview.set(value.info ?? {});
		});
	});

	return {
		user: readonlys(user),
		preview,
		close: () => signals.close(),
	};
}

/**
 * Feed each value on `name` that matches `schema` to `update`.
 *
 * A value that does not match ends the subscription, as any failed read does: it never reaches the
 * UI and the last valid one stays. One past `MAX_SIZE` costs only its group, so the next snapshot
 * is still read.
 */
function subscribeJson<T>(
	broadcast: Moq.Broadcast.Consumer,
	name: string,
	schema: z.ZodMiniType<T>,
	effect: Effect,
	update: (value: T) => void,
): void {
	const consumer = new Json.Snapshot.Consumer<T>({
		track: broadcast.track(name),
		schema,
		subscription: { ranges: [{ start: { live: { min: null } }, priority: PRIORITY }] },
		maxSize: MAX_SIZE,
	});
	effect.cleanup(() => consumer.close());

	effect.spawn(async () => {
		// A failed read ends the loop, so release the subscription instead of downloading what nothing reads.
		try {
			for (;;) {
				const state = await effect.race([consumer.latest()]);
				if (effect.abort.aborted) break;
				if (state === undefined) break;
				update(state.value);
			}
		} finally {
			consumer.close();
		}
	});
}
