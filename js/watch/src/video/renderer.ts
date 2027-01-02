import * as Video from "@moq/browser/video";
import { Duration } from "@moq/clock";
import { Derived, Effect, type Getter, getter, type Inputs, type Readonlys, readonlys, Signal } from "@moq/signals";
import type { Decoder } from "./decoder.ts";
import { measureLead } from "./refresh.ts";

// Fraction of the canvas that must intersect the viewport before it counts as visible.
const INTERSECTION_THRESHOLD = 0.01;

/**
 * Controls when video is downloaded relative to the canvas position.
 *
 * - `"never"`: never download video.
 * - `"always"`: always download video, regardless of the canvas position or tab visibility.
 * - a CSS length (`"0px"`, `"200px"`, `"100%"`, ...): download while the canvas is within
 *   that distance of the viewport (used as the {@link IntersectionObserver} `rootMargin`) and
 *   the tab is visible. `"0px"` means strictly on screen; larger values pre-warm the video
 *   before it scrolls in. An `OffscreenCanvas` has no place in the viewport, so it downloads
 *   while the tab is visible.
 */
export type Visible = "never" | "always" | (string & {});

/** What holds back video that is only hidden. @internal */
export type Hidden = "tab" | "offscreen";

/** Signals the renderer reads. */
export type RendererInput = {
	/** The canvas to draw into, or undefined to draw nothing. */
	canvas: Getter<Video.Canvas | undefined>;

	/** When video is downloaded relative to the canvas position. See {@link Visible}. Defaults to "20%". */
	visible: Getter<Visible>;

	/** Which graphics API draws the frames. See {@link Video.Backend}. Defaults to "auto". */
	backend: Getter<Video.Backend>;
};

/** Signals the renderer derives. */
export type RendererOutput = {
	/** The media timestamp of the most recently painted frame. */
	timestamp: Getter<Duration | undefined>;
	/** Whether the canvas should currently download per the configured distance and tab focus. */
	visible: Getter<boolean>;
	/**
	 * Why drawing stopped, or undefined while healthy. Branch on its `name`:
	 *
	 * - `"NotSupportedError"`: `"webgpu"` was requested where WebGPU cannot render a `VideoFrame`.
	 * - `"InvalidStateError"`: the canvas cannot be drawn to anymore, because the GPU went away with
	 *   no replacement or the canvas already holds another kind of context. Pass a fresh canvas to recover.
	 */
	error: Getter<Error | undefined>;
};

/** Constructor properties for {@link Renderer}. */
export type RendererProps = Inputs<RendererInput> & {
	/** Decoder supplying video frames. */
	decoder: Decoder;
};

/** Renders decoded video to a canvas. */
export class Renderer {
	/** The decoder supplying frames. */
	readonly decoder: Decoder;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<RendererInput>;

	// Whether the canvas should currently download per the configured distance and tab focus.
	// The owner combines this with `paused` to drive the decoder's `enabled` input.
	#visible = new Signal(false);

	#hidden = new Signal<Hidden | undefined>(undefined);
	/**
	 * Why {@link RendererOutput.visible} holds video back: its tab is hidden, or the canvas is further
	 * from the viewport than the configured distance. Undefined while visible, and where neither is the
	 * cause: `"never"`, no canvas, or a canvas not measured yet.
	 *
	 * @internal Part of the player's state.
	 */
	readonly hidden: Getter<Hidden | undefined> = this.#hidden;

	#video: Video.Renderer;

	/** The derived outputs, read-only. */
	readonly out: Readonlys<RendererOutput>;

	/**
	 * The most recently painted frame. A paused player stops downloading once it has a poster.
	 *
	 * @internal A `VideoFrame` cannot leave the thread that paints it.
	 */
	readonly painted: Getter<VideoFrame | undefined>;

	#signals = new Effect();

	constructor(props: RendererProps) {
		this.decoder = props.decoder;
		this.in = {
			canvas: getter(props?.canvas),
			visible: getter(props?.visible ?? "20%"),
			backend: getter(props?.backend ?? "auto"),
		};

		this.#video = new Video.Renderer({
			timing: "media",
			canvas: this.in.canvas,
			frame: this.decoder.out.frame,
			display: this.decoder.out.display,
			presentation: new Derived(
				[
					this.decoder.catalog ?? this.decoder.source.out.catalog,
					this.decoder.out.interlaced,
					this.decoder.still,
				],
				(catalog, interlaced, still) =>
					still ? {} : { rotation: catalog?.rotation, flip: catalog?.flip, interlaced },
			),
			backend: this.in.backend,
		});
		this.#signals.cleanup(() => this.#video.close());

		const frame = this.#video.out.frame;
		this.painted = frame;
		this.out = readonlys({
			timestamp: new Derived([frame], (frame) => (frame ? Duration.micros(frame.timestamp) : undefined)),
			visible: this.#visible,
			error: this.#video.out.error,
		});

		this.#signals.run(this.#runVisible.bind(this));
		this.#signals.run(this.#runLead.bind(this));
		this.#signals.cleanup(() => this.decoder.lead.set(Duration.ZERO));
	}

	// Tell the decoder how long a picture takes to show once drawn, so it releases each one that early
	// and it shows with its sound.
	#runLead(effect: Effect): void {
		if (!effect.get(this.in.canvas)) {
			this.decoder.lead.set(Duration.ZERO);
			return;
		}
		if (!effect.get(this.decoder.in.enabled)) return;

		// A hidden page throttles its callbacks, so keep the last measurement until it shows again.
		const page = typeof document === "undefined" ? undefined : document;
		const hidden = new Signal(page?.hidden ?? false);
		if (page) effect.event(page, "visibilitychange", () => hidden.set(page.hidden));
		effect.run((inner) => {
			if (!inner.get(hidden)) measureLead(inner, this.decoder.lead);
		});
	}

	// Track whether the canvas should currently download per the configured distance and tab focus.
	#runVisible(effect: Effect): void {
		const visible = effect.get(this.in.visible);

		// "never" forces the check off; "always" forces it on regardless of viewport or tab state.
		if (visible === "never") {
			this.#visible.set(false);
			return;
		}

		if (visible === "always") {
			this.#visible.set(true);
			effect.cleanup(() => this.#visible.set(false));
			return;
		}

		// A distance gates on the viewport (used as the rootMargin) and the tab being visible.
		const canvas = effect.get(this.in.canvas);
		if (!canvas) {
			this.#visible.set(false);
			return;
		}

		// Without a place in the viewport, only the tab's visibility applies, and a worker has no tab.
		const offscreen = typeof OffscreenCanvas !== "undefined" && canvas instanceof OffscreenCanvas;
		const page = typeof document === "undefined" ? undefined : document;
		let intersecting: boolean | undefined = offscreen ? true : undefined;
		const update = () => {
			this.#visible.set(intersecting === true && !page?.hidden);
			this.#hidden.set(page?.hidden ? "tab" : intersecting === false ? "offscreen" : undefined);
		};
		update();
		if (page) effect.event(page, "visibilitychange", update);
		effect.cleanup(() => {
			this.#visible.set(false);
			this.#hidden.set(undefined);
		});
		if (offscreen) return;

		const callback = (entries: IntersectionObserverEntry[]) => {
			for (const entry of entries) {
				intersecting = entry.isIntersecting;
				update();
			}
		};

		// `visible` is a CSS length, but the programmatic API accepts arbitrary strings. An
		// invalid rootMargin throws a SyntaxError, so fall back to the default margin.
		let observer: IntersectionObserver;
		try {
			observer = new IntersectionObserver(callback, { threshold: INTERSECTION_THRESHOLD, rootMargin: visible });
		} catch {
			console.warn(`moq-watch: invalid visible margin "${visible}", using "0px"`);
			observer = new IntersectionObserver(callback, { threshold: INTERSECTION_THRESHOLD });
		}

		observer.observe(canvas as HTMLCanvasElement);
		effect.cleanup(() => observer.disconnect());
	}

	/** Close the track and all associated resources. */
	close() {
		this.#signals.close();
	}
}
