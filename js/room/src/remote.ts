/**
 * A remote participant: camera and screen watch pipelines plus metadata.
 *
 * @module
 */

import type { Duration } from "@moq/clock";
import type * as Moq from "@moq/net";
import { Effect, type Getter, type GetterInit, getter, type Readonlys, readonlys, Signal } from "@moq/signals";
import * as Watch from "@moq/watch";
import { consume, type Preview, type UserInput } from "./metadata.ts";
import { KIND, type Kind } from "./path.ts";

/** Constructor options for {@link Member}. */
export interface MemberProps {
	/** `camera` or `screen`. */
	kind: Kind;
	/** Broadcast path relative to the connection root. */
	path: Moq.Path.Valid;
	/** Reconnecting connection whose origin supplies the broadcast. */
	connection: Moq.Connection;
}

/** One watched broadcast (camera or screen) for a remote participant. */
export class Member {
	/** `camera` or `screen`. */
	readonly kind: Kind;
	/** Broadcast path relative to the connection root. */
	readonly path: Moq.Path.Valid;

	/** Canvas to paint into; assign from the app. */
	readonly canvas = new Signal<HTMLCanvasElement | undefined>(undefined);
	/** Mute this member's audio; defaults to true. */
	readonly muted = new Signal(true);
	/** Playback volume, 0..1. */
	readonly volume = new Signal(0.5);

	/** The painted video's media timestamp and the video received so far. */
	readonly video: Readonlys<{
		timestamp: Getter<Duration | undefined>;
		stats: Getter<Watch.Video.Stats | undefined>;
	}>;
	/** The playing audio's media timestamp and the audio received so far. */
	readonly audio: Readonlys<{
		timestamp: Getter<Duration | undefined>;
		stats: Getter<Watch.Audio.Stats | undefined>;
	}>;

	/** Published participant identity and display fields. */
	readonly user: Readonlys<UserInput>;
	/** Published presence fields. */
	readonly preview: Getter<Preview>;

	#metadata: ReturnType<typeof consume>;
	#signals = new Effect();

	constructor(props: MemberProps) {
		this.kind = props.kind;
		this.path = props.path;

		const player = new Watch.Player({
			origin: props.connection.origin,
			name: props.path,
			video: { canvas: this.canvas },
			audio: { muted: this.muted, volume: this.volume },
			viewer: { viewers: props.connection.viewers },
		});
		this.#signals.cleanup(() => player.close());
		this.video = { timestamp: player.renderer.out.timestamp, stats: player.video.out.stats };
		this.audio = { timestamp: player.audio.out.timestamp, stats: player.audio.out.stats };

		this.#metadata = consume(player.broadcast);
		this.user = this.#metadata.user;
		this.preview = this.#metadata.preview;
		this.#signals.cleanup(() => this.#metadata.close());
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#signals.close();
	}
}

/** Constructor options for {@link Remote}. */
export interface RemoteProps {
	/** Participant identity. */
	identity: Moq.Path.Valid;
	/** Reconnecting connection whose origin supplies this participant's broadcasts. */
	connection: Moq.Connection;
	/** The live camera broadcast's path, watched while set. */
	camera?: GetterInit<Moq.Path.Valid | undefined>;
	/** The live screen broadcast's path, watched while set. */
	screen?: GetterInit<Moq.Path.Valid | undefined>;
}

/**
 * Groups one identity's `camera` and `screen` broadcasts.
 *
 * User and preview metadata come from the camera broadcast when it is live,
 * otherwise from the screen.
 */
export class Remote {
	/** Participant identity. */
	readonly identity: Moq.Path.Valid;

	readonly #camera = new Signal<Member | undefined>(undefined);
	readonly #screen = new Signal<Member | undefined>(undefined);
	readonly #user = {
		id: new Signal<string | undefined>(undefined),
		name: new Signal<string | undefined>(undefined),
		avatar: new Signal<string | undefined>(undefined),
		color: new Signal<string | undefined>(undefined),
	};
	readonly #preview = new Signal<Preview>({});

	/** The live camera member, if announced. */
	readonly camera: Getter<Member | undefined>;
	/** The live screen member, if announced. */
	readonly screen: Getter<Member | undefined>;
	/** Published participant identity and display fields. */
	readonly user: Readonlys<UserInput>;
	/** Published presence fields. */
	readonly preview: Getter<Preview>;

	#signals = new Effect();

	constructor(props: RemoteProps) {
		this.identity = props.identity;
		this.camera = this.#camera;
		this.screen = this.#screen;
		this.user = readonlys(this.#user);
		this.preview = this.#preview;

		for (const [kind, path, slot] of [
			[KIND.camera, getter(props.camera), this.#camera],
			[KIND.screen, getter(props.screen), this.#screen],
		] as const) {
			this.#signals.run((effect) => {
				const current = effect.get(path);
				if (current === undefined) return;
				const member = new Member({ kind, path: current, connection: props.connection });
				effect.cleanup(() => member.close());
				effect.set(slot, member, undefined);
			});
		}

		this.#signals.run((effect) => {
			const member = effect.get(this.#camera) ?? effect.get(this.#screen);
			if (!member) {
				this.#user.id.set(undefined);
				this.#user.name.set(undefined);
				this.#user.avatar.set(undefined);
				this.#user.color.set(undefined);
				this.#preview.set({});
				return;
			}
			this.#user.id.set(effect.get(member.user.id));
			this.#user.name.set(effect.get(member.user.name));
			this.#user.avatar.set(effect.get(member.user.avatar));
			this.#user.color.set(effect.get(member.user.color));
			this.#preview.set(effect.get(member.preview));
		});
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#signals.close();
	}
}
