/**
 * A remote participant: camera and screen watch pipelines plus metadata.
 *
 * @module
 */

import type * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, readonlys, Signal } from "@moq/signals";
import * as Watch from "@moq/watch";
import { primary } from "./flow.ts";
import { consume, type Preview, type UserInput } from "./metadata.ts";
import { KIND, type Kind } from "./path.ts";

/** Signals a member reads. */
export type MemberInput = {
	/** Read-side origin that supplies the broadcast, normally a connection's `origin`. */
	origin: Getter<Moq.Origin.Reader | undefined>;
	/** Where the player claims a viewer target, normally the connection's `viewers`; absent claims nothing. */
	viewers: Getter<Pick<Moq.Bandwidth.Viewers, "watch"> | undefined>;
};

/** Constructor options for {@link Member}. */
export type MemberProps = Inputs<MemberInput> & {
	/** `camera` or `screen`. */
	kind: Kind;
	/** Broadcast path relative to the origin. */
	path: Moq.Path.Valid;
};

/** Signals a member derives. */
export type MemberOutput = {
	/** Published presence fields. */
	preview: Getter<Preview>;
};

/** One watched broadcast (camera or screen) for a remote participant. */
export class Member {
	/** `camera` or `screen`. */
	readonly kind: Kind;
	/** Broadcast path relative to the origin. */
	readonly path: Moq.Path.Valid;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<MemberInput>;

	/** Canvas to paint into; assign from the app. */
	readonly canvas = new Signal<HTMLCanvasElement | undefined>(undefined);
	/** Download near the canvas by default (`"20%"`). Use `"always"` to receive video without a canvas. */
	readonly visible = new Signal<Watch.Video.Visible>("20%");
	/** Desired video rendition, or automatic selection when absent. */
	readonly target = new Signal<Watch.Video.Target | undefined>(undefined);
	/** Stereo position from -1 (left) to 1 (right). `undefined` bypasses the panner. */
	readonly pan = new Signal<number | undefined>(undefined);
	/** Mute this member's audio; defaults to false. */
	readonly muted = new Signal(false);
	/** Playback volume, 0..1. */
	readonly volume = new Signal(0.5);

	/**
	 * The playback pipeline, e.g. `player.renderer.out.timestamp` for the painted video's media
	 * timestamp or `player.audio.out.stats` for the audio received so far.
	 */
	readonly player: Watch.Player;

	/** Published participant identity and display fields. */
	readonly user: Readonlys<UserInput>;

	/** The derived outputs, read-only. */
	readonly out: Readonlys<MemberOutput>;

	#signals = new Effect();

	constructor(props: MemberProps) {
		this.kind = props.kind;
		this.path = props.path;
		this.in = {
			origin: getter(props.origin),
			viewers: getter(props.viewers),
		};

		this.player = new Watch.Player({
			origin: this.in.origin,
			name: props.path,
			video: { canvas: this.canvas, visible: this.visible, target: this.target },
			audio: { muted: this.muted, volume: this.volume, pan: this.pan },
			viewer: { viewers: this.in.viewers },
		});
		this.#signals.cleanup(() => this.player.close());

		const metadata = consume(this.player.broadcast);
		this.#signals.cleanup(() => metadata.close());
		this.user = metadata.user;
		this.out = { preview: metadata.preview };
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#signals.close();
	}
}

/** Signals a remote reads. */
export type RemoteInput = MemberInput & {
	/** The live camera broadcast's path, watched while set. */
	camera: Getter<Moq.Path.Valid | undefined>;
	/** The live screen broadcast's path, watched while set. */
	screen: Getter<Moq.Path.Valid | undefined>;
};

/** Constructor options for {@link Remote}. */
export type RemoteProps = Inputs<RemoteInput> & {
	/** Participant identity. */
	identity: Moq.Path.Valid;
};

/** Signals a remote derives. */
export type RemoteOutput = {
	/** The live camera member, if announced. */
	camera: Getter<Member | undefined>;
	/** The live screen member, if announced. */
	screen: Getter<Member | undefined>;
	/** Published presence fields. */
	preview: Getter<Preview>;
};

/**
 * Groups one identity's `camera` and `screen` broadcasts.
 *
 * User and preview metadata come from the camera broadcast when it is live,
 * otherwise from the screen.
 */
export class Remote {
	/** Participant identity. */
	readonly identity: Moq.Path.Valid;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<RemoteInput>;

	readonly #out = {
		camera: new Signal<Member | undefined>(undefined),
		screen: new Signal<Member | undefined>(undefined),
		preview: new Signal<Preview>({}),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<RemoteOutput> = this.#out;

	readonly #user = {
		id: new Signal<string | undefined>(undefined),
		name: new Signal<string | undefined>(undefined),
		avatar: new Signal<string | undefined>(undefined),
		color: new Signal<string | undefined>(undefined),
	};
	/** Published participant identity and display fields. */
	readonly user: Readonlys<UserInput> = readonlys(this.#user);

	#signals = new Effect();

	constructor(props: RemoteProps) {
		this.identity = props.identity;
		this.in = {
			origin: getter(props.origin),
			viewers: getter(props.viewers),
			camera: getter(props.camera),
			screen: getter(props.screen),
		};

		for (const [kind, path, slot] of [
			[KIND.camera, this.in.camera, this.#out.camera],
			[KIND.screen, this.in.screen, this.#out.screen],
		] as const) {
			this.#signals.run((effect) => {
				const current = effect.get(path);
				if (current === undefined) return;
				const member = new Member({ kind, path: current, origin: this.in.origin, viewers: this.in.viewers });
				effect.cleanup(() => member.close());
				effect.set(slot, member, undefined);
			});
		}

		this.#signals.run((effect) => {
			const member = primary(effect.get(this.#out.camera), () => effect.get(this.#out.screen));
			if (!member) {
				this.#user.id.set(undefined);
				this.#user.name.set(undefined);
				this.#user.avatar.set(undefined);
				this.#user.color.set(undefined);
				this.#out.preview.set({});
				return;
			}
			this.#user.id.set(effect.get(member.user.id));
			this.#user.name.set(effect.get(member.user.name));
			this.#user.avatar.set(effect.get(member.user.avatar));
			this.#user.color.set(effect.get(member.user.color));
			this.#out.preview.set(effect.get(member.out.preview));
		});
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#signals.close();
	}
}
