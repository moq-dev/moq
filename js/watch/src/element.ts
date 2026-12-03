/**
 * The `<moq-watch>` custom element: a broadcast player driven by HTML attributes, and
 * `<moq-sync>`, which plays every `<moq-watch>` inside it in step.
 *
 * Side-effectful: importing this registers both elements.
 *
 * @module
 */

import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Moq from "@moq/net";
import { Derived, Effect, Signal } from "@moq/signals";
import type * as Audio from "./audio/index.ts";
import { type Broadcast, CATALOG_FORMATS, type CatalogFormat } from "./broadcast.ts";
import { formatDuration, parseDuration } from "./duration.ts";
import { checkName, Echo } from "./echo.ts";
import { Player } from "./player.ts";
import { DELAY_MAX, type Delay, STRETCH, Sync } from "./sync.ts";
import type * as Text from "./text/index.ts";
import type * as Video from "./video/index.ts";

function invalidAttribute(name: string, value: unknown, expected: string, element = "moq-watch"): Error {
	return new Error(`${element}: invalid ${name}="${value}", expected ${expected}`);
}

function parseUrl(value: string | null): URL | undefined {
	if (value === null) return undefined;
	try {
		return new URL(value);
	} catch {
		throw invalidAttribute("url", value, "an absolute URL");
	}
}

// Parse the `versions` attribute: a comma-separated list, or the defaults when absent or empty.
// The setter refuses an unsupported or duplicate name.
function parseVersions(value: string | null): string[] | undefined {
	const versions = value
		?.split(",")
		.map((version) => version.trim())
		.filter((version) => version !== "");
	return versions?.length ? versions : undefined;
}

function parseVolume(value: string | null): number {
	if (value === null) return 0.5;
	const volume = Number(value);
	if (value.trim() && Number.isFinite(volume) && volume >= 0 && volume <= 1) return volume;
	throw invalidAttribute("volume", value, "a number from 0 to 1");
}

/** The attributes the element observes. */
const OBSERVED = [
	"url",
	"versions",
	"name",
	"paused",
	"volume",
	"muted",
	"visible",
	"backend",
	"video-priority",
	"audio-priority",
	"follow",
	// Renamed to `follow`, observed only to refuse it.
	"announced",
	// Renamed to `lookahead`, observed only to refuse it.
	"buffer",
	"delay",
	"lookahead",
	"stretch",
	"catalog-format",
	"captions",
	"echo",
] as const;

// Parse visibility, with the default only when the attribute is absent.
function parseVisible(value: string | null): Video.Visible {
	if (value === null) return "20%";
	const trimmed = value.trim();
	if (trimmed === "never" || trimmed === "always") return trimmed;
	if (/^-?\d+(\.\d+)?(px|%)$/.test(trimmed)) return trimmed as Video.Visible;
	if (/^-?\d+(\.\d+)?$/.test(trimmed)) return `${trimmed}px`;
	throw invalidAttribute("visible", value, '"never", "always", or a CSS length like "200px"');
}

// Parse the graphics backend, with the default only when absent.
function parseBackend(value: string | null): Video.Backend {
	if (value === null) return "auto";
	const trimmed = value.trim();
	if (trimmed === "auto" || trimmed === "webgpu" || trimmed === "2d") return trimmed;
	throw invalidAttribute("backend", value, '"auto", "webgpu", or "2d"');
}

// Parse the `video-priority` or `audio-priority` attribute: a signed byte, or hang's default for
// the kind when absent.
function parsePriority(kind: "video" | "audio", value: string | null): number {
	if (value === null) return Catalog.PRIORITY[kind];
	const trimmed = value.trim();
	const priority = Number(trimmed);
	if (/^-?\d+$/.test(trimmed) && priority >= -128 && priority <= 127) return priority;
	throw invalidAttribute(`${kind}-priority`, value, "an integer from -128 to 127");
}

// Parse the `delay` attribute: "auto" (adaptive), "instant" (no buffer, no pacing), or a duration.
function parseDelay(value: string | null): Delay {
	if (value === null) return "auto";
	const trimmed = value.trim();
	if (trimmed === "auto" || trimmed === "instant") return trimmed;
	const parsed = parseDuration(trimmed);
	if (parsed !== undefined) return parsed;
	throw invalidAttribute("delay", value, '"auto", "instant", or a duration like "300ms"');
}

// Parse the `lookahead` attribute: a duration, or zero when absent.
function parseLookahead(value: string | null): Duration {
	if (value === null) return Duration.ZERO;
	const parsed = parseDuration(value);
	if (parsed !== undefined) return parsed;
	throw invalidAttribute("lookahead", value, 'a duration like "30s"');
}

// Parse the `stretch` attribute: a duration, or the default when absent.
function parseStretch(value: string | null): Duration {
	if (value === null) return STRETCH;
	const parsed = parseDuration(value);
	if (parsed !== undefined) return parsed;
	throw invalidAttribute("stretch", value, 'a duration like "200ms", or "0" to turn it off');
}

// Parse the `echo` attribute: the viewer's feedback name, one visible path segment, or undefined when absent.
function parseEcho(value: string | null): string | undefined {
	if (value === null) return undefined;
	try {
		return checkName(value);
	} catch {
		throw invalidAttribute("echo", value, "one path segment not starting with `.`, any `\\` doubled");
	}
}

/** Parse the element's catalog-format attribute, refusing unknown formats. @internal Exported for its test. */
export function parseCatalogFormat(value: string | null): CatalogFormat | undefined {
	if (value === null) return undefined;
	const format = CATALOG_FORMATS.find((format) => format === value);
	if (format) return format;
	throw invalidAttribute("catalog-format", value, CATALOG_FORMATS.join(", "));
}

/**
 * Parse a boolean attribute: absent uses `defaultValue`, bare presence is true, and an explicit
 * `"false"`/`"0"` is false. Presence alone can't express false, and attributes that default to
 * true (`follow`) need to, so every boolean attribute accepts the explicit form.
 */
function parseBoolean(value: string | null, defaultValue: boolean): boolean {
	if (value === null) return defaultValue;
	const normalized = value.trim().toLowerCase();
	return normalized !== "false" && normalized !== "0";
}

/**
 * The element's `connection.enabled`, which the page may also write. The page's writes set what it
 * wants and the element sets whether it can run (connected to a document, every attribute valid); it
 * reads as on only while both hold. Kept apart, a page's disable survives the element suspending and
 * resuming, whenever the page writes it: an explicit page choice wins.
 */
class Enabled extends Signal<boolean> {
	#wanted = true;
	#running = false;

	constructor() {
		super(false);
	}

	override set(value: boolean, force?: true): void {
		this.#wanted = value;
		super.set(value && this.#running, force);
	}

	run(running: boolean): void {
		this.#running = running;
		super.set(this.#wanted && running);
	}
}

/** The `<moq-watch>` element: plays a broadcast into a nested <canvas>. */
export default class MoqWatch extends HTMLElement {
	/** The attributes the browser reports changes to. */
	static observedAttributes: typeof OBSERVED = OBSERVED;

	/**
	 * The relay connection, shared with every other element on the page pointing at the
	 * same URL. Its `origin` is where the broadcasts live.
	 */
	readonly connection: Moq.Connection;

	readonly #player: Player;

	/** The broadcast being watched. */
	readonly broadcast: Broadcast;

	/** Downloads and decodes the video track. `video.source` picks the rendition. */
	readonly video: Video.Decoder;

	/** Downloads and decodes the audio track. `audio.source` picks the rendition. */
	readonly audio: Audio.Decoder;

	/** Paints decoded frames to the nested <canvas>. */
	readonly renderer: Video.Renderer;

	/** Plays decoded samples through the speakers. */
	readonly emitter: Audio.Emitter;

	/** Selects the caption track. `text.out.available` lists the renditions for a picker. */
	readonly text: Text.Source;

	/** Renders the selected text cues into an overlay above the canvas. */
	readonly textRenderer: Text.Renderer;

	/** Keeps audio and video playing at the configured delay. */
	readonly sync: Sync;

	/**
	 * The mutable user controls. As the top of the tree, this element owns the
	 * writable Signals and wires read-only views into the pipeline. The UI and
	 * the attribute/property accessors read and write these directly.
	 */
	readonly controls = {
		paused: new Signal(false),
		// How far playback trails the live edge.
		delay: new Signal<Delay>("auto"),
		// Future-dated media held beyond the live edge before playback skips ahead.
		lookahead: new Signal<Duration>(Duration.ZERO),
		// How far audio may trail the clock before it skips onto it; zero turns the time stretch off.
		stretch: new Signal<Duration>(STRETCH),
		video: {
			// The desired video rendition (resolution/bitrate cap).
			target: new Signal<Video.Target | undefined>(undefined),
			// When video is downloaded relative to the canvas position. See {@link Video.Visible}.
			visible: new Signal<Video.Visible>("20%"),
			// Which graphics API paints the canvas. See {@link Video.Backend}.
			backend: new Signal<Video.Backend>("auto"),
			// Delivery priority of the video track against the connection's other subscriptions.
			priority: new Signal<number>(Catalog.PRIORITY.video),
		},
		audio: {
			// The desired audio rendition, or automatic selection when unset.
			target: new Signal<Audio.Target | undefined>(undefined),
			volume: new Signal(0.5),
			muted: new Signal(false),
			// Delivery priority of the audio track against the connection's other subscriptions.
			priority: new Signal<number>(Catalog.PRIORITY.audio),
		},
		viewer: {
			// The viewer ceiling in bits per second instead of the catalog's, or 0 to claim none.
			max: new Signal<number | undefined>(undefined),
		},
		text: {
			// The selected caption track name, or undefined for off (the default; captions are opt-in).
			target: new Signal<string | undefined>(undefined),
		},
	};

	// Broadcast configuration owned here and wired into `broadcast` as inputs.
	#name = new Signal<Moq.Path.Valid>(Moq.Path.empty());
	#follow = new Signal(true);
	#catalogFormat = new Signal<CatalogFormat | undefined>(undefined);
	#catalog = new Signal<Catalog.Root | undefined>(undefined);
	#echo = new Signal<string | undefined>(undefined);

	// The canvas element to render into.
	#canvas = new Signal<HTMLCanvasElement | undefined>(undefined);

	// The overlay element captions are drawn into, created lazily on connect (custom elements may not
	// touch children in their constructor). Positioned to fill the element, above the canvas.
	#captionsOverlay = new Signal<HTMLElement | undefined>(undefined);
	#captionsOverlayEl?: HTMLDivElement;

	// The enclosing `<moq-sync>`'s clock, while connected inside one.
	#shared = new Signal<Sync | undefined>(undefined);

	// Whether the element is connected to a document.
	#connected = false;
	// The attributes holding a refused value, which suspend the element until corrected.
	#invalid = new Signal<ReadonlySet<string>>(new Set());
	// Whether to connect and play: `#update` gates it on the element's state, and the page may turn it off.
	#enabled = new Enabled();
	#reflecting = false;

	/**
	 * Effects owned by this element; media resources are suspended while disconnected.
	 *
	 * Public because the element is the top of the tree: it's where an application hangs its own
	 * reactivity. The components underneath keep theirs private, so `close()` is the only handle.
	 */
	readonly signals = new Effect();

	constructor() {
		super();

		this.connection = new Moq.Connection({
			enabled: this.#enabled,
		});
		this.signals.cleanup(() => this.connection.close());

		this.#player = new Player({
			origin: this.connection.origin,
			enabled: this.#enabled,
			name: this.#name,
			follow: this.#follow,
			catalogFormat: this.#catalogFormat,
			catalog: this.#catalog,
			sync: this.#shared,
			...this.controls,
			video: {
				...this.controls.video,
				canvas: this.signals.computed((effect) =>
					effect.get(this.#enabled) ? effect.get(this.#canvas) : undefined,
				),
			},
			audio: {
				...this.controls.audio,
				// A zero level stops downloads without rewriting the user's mute control.
				muted: new Derived(
					[this.controls.audio.muted, this.controls.audio.volume],
					(muted, volume) => muted || volume === 0,
				),
			},
			viewer: { ...this.controls.viewer, viewers: this.connection.viewers },
			text: { ...this.controls.text, container: this.#captionsOverlay },
		});
		this.signals.cleanup(() => this.#player.close());

		// Owned here rather than by the player, which only reads its origin: feedback publishes into it.
		const echo = new Echo({
			broadcast: this.#player.broadcast,
			origin: this.connection.origin,
			enabled: this.#enabled,
			name: this.#echo,
			probe: this.connection.probe,
			sources: [this.#player.video, this.#player.audio],
		});
		this.signals.cleanup(() => echo.close());
		this.broadcast = this.#player.broadcast;
		this.video = this.#player.video;
		this.audio = this.#player.audio;
		this.renderer = this.#player.renderer;
		this.emitter = this.#player.emitter;
		this.text = this.#player.text;
		this.textRenderer = this.#player.textRenderer;
		this.sync = this.#player.sync;

		// Watch to see if the canvas element is added or removed.
		const setCanvas = () => {
			const canvas = this.querySelector("canvas") ?? undefined;

			// A <video> child used to render via MSE. Nothing renders it now, and audio still plays,
			// so the failure looks like a bug in the page instead of a removed feature.
			if (!canvas && this.querySelector("video")) {
				console.warn("moq-watch: rendering requires a <canvas> child; a <video> child does nothing.");
			}

			this.#canvas.set(canvas);
		};

		const observer = new MutationObserver(setCanvas);
		observer.observe(this, { childList: true, subtree: true });
		this.signals.cleanup(() => observer.disconnect());
		setCanvas();

		// A canvas that lost its GPU never hands out another context, so swap in a fresh copy. The
		// observer above picks it up, which clears the error and selects a renderer again.
		this.signals.run((effect) => {
			if (effect.get(this.renderer.out.error)?.name !== "InvalidStateError") return;
			// Peek: rerunning on the swap itself would replace the fresh canvas before the error clears.
			const canvas = this.#canvas.peek();
			canvas?.replaceWith(canvas.cloneNode());
		});

		// Reflect state without replaying its setters through attributeChangedCallback.
		this.signals.run((effect) => this.#reflect(effect, "url", effect.get(this.connection.url)?.toString()));
		this.signals.run((effect) =>
			this.#reflect(effect, "versions", effect.get(this.connection.versions)?.join(",")),
		);
		this.signals.run((effect) => this.#reflect(effect, "name", effect.get(this.#name).toString()));
		this.signals.run((effect) =>
			this.#reflect(effect, "muted", effect.get(this.controls.audio.muted) ? "" : undefined),
		);
		this.signals.run((effect) =>
			this.#reflect(effect, "paused", effect.get(this.controls.paused) ? "" : undefined),
		);
		this.signals.run((effect) =>
			this.#reflect(effect, "volume", effect.get(this.controls.audio.volume).toString()),
		);
		this.signals.run((effect) => this.#reflect(effect, "visible", effect.get(this.controls.video.visible)));
		this.signals.run((effect) => this.#reflect(effect, "backend", effect.get(this.controls.video.backend)));
		this.signals.run((effect) =>
			this.#reflect(effect, "video-priority", effect.get(this.controls.video.priority).toString()),
		);
		this.signals.run((effect) =>
			this.#reflect(effect, "audio-priority", effect.get(this.controls.audio.priority).toString()),
		);
		this.signals.run((effect) => this.#reflect(effect, "follow", effect.get(this.#follow) ? "" : "false"));
		this.signals.run((effect) => this.#reflect(effect, "catalog-format", effect.get(this.#catalogFormat)));
		this.signals.run((effect) => this.#reflect(effect, "captions", effect.get(this.controls.text.target)));
		this.signals.run((effect) => this.#reflect(effect, "echo", effect.get(this.#echo)));
		this.signals.run((effect) => {
			const delay = effect.get(this.controls.delay);
			this.#reflect(effect, "delay", Duration.is(delay) ? formatDuration(delay) : delay);
		});
		this.signals.run((effect) =>
			this.#reflect(effect, "lookahead", formatDuration(effect.get(this.controls.lookahead))),
		);
		this.signals.run((effect) =>
			this.#reflect(effect, "stretch", formatDuration(effect.get(this.controls.stretch))),
		);

		// Styleable state, not a setting: never observed, so it needs no reflection guard.
		this.signals.run((effect) => this.toggleAttribute("out-of-sync", effect.get(this.sync.out.outOfSync)));
		// A `<moq-sync>` refused this element's own delay or lookahead: it plays alone, and says why.
		this.signals.run((effect) => {
			const error = effect.get(this.sync.out.error);
			if (error) reportError(error);
		});

		// Track the element's rendered size and feed it into the rendition picker,
		// scaled by devicePixelRatio so high-DPI screens still get sharp renditions.
		const updateDimensions = (width: number, height: number) => {
			if (width <= 0 || height <= 0) return;
			const dpr = window.devicePixelRatio || 1;
			this.controls.video.target.update((prev) => ({
				...prev,
				width: Math.round(width * dpr),
				height: Math.round(height * dpr),
			}));
		};

		const resizeObserver = new ResizeObserver((entries) => {
			const entry = entries[0];
			if (!entry) return;
			updateDimensions(entry.contentRect.width, entry.contentRect.height);
		});
		resizeObserver.observe(this);
		this.signals.cleanup(() => resizeObserver.disconnect());

		// Seed with the current size in case the observer doesn't fire immediately
		// (e.g. the element is still 0x0 when we attach).
		const rect = this.getBoundingClientRect();
		updateDimensions(rect.width, rect.height);
	}

	// Annoyingly, we have to use these callbacks to figure out when the element is connected to the DOM.
	// This wouldn't be so bad if there was a destructor for web components to clean up our effects.
	/** Called by the browser when the element joins a document. */
	connectedCallback() {
		this.#connected = true;
		connectedWatches.add(this);
		const group = enclosingSync(this);
		this.#shared.set(group?.sync);
		this.#update();
		this.style.display = "block";
		this.style.position = "relative";

		// Create the caption overlay once, on first connect (the constructor may not add children).
		if (!this.#captionsOverlayEl) {
			const overlay = document.createElement("div");
			overlay.style.position = "absolute";
			overlay.style.inset = "0";
			overlay.style.pointerEvents = "none";
			// Above the canvas, which paints at the default stacking level.
			overlay.style.zIndex = "1";
			this.appendChild(overlay);
			this.#captionsOverlayEl = overlay;
			this.#captionsOverlay.set(overlay);
		}
	}

	/**
	 * Look for the enclosing `<moq-sync>` again, as when a component renders the slot this element is
	 * assigned to only after it connected.
	 * @internal
	 */
	relink(): void {
		if (this.#connected) this.#shared.set(enclosingSync(this)?.sync);
	}

	/** Called by the browser when the element leaves its document. */
	disconnectedCallback() {
		// Stop everything but don't actually cleanup just in case we get added back to the DOM.
		this.#connected = false;
		connectedWatches.delete(this);
		this.#shared.set(undefined);
		this.#update();
	}

	/** Called by the browser when an observed attribute changes. */
	attributeChangedCallback(name: (typeof OBSERVED)[number], oldValue: string | null, newValue: string | null) {
		if (this.#reflecting || oldValue === newValue) return;
		try {
			if (name === "url") this.url = parseUrl(newValue);
			else if (name === "versions") this.versions = parseVersions(newValue);
			else if (name === "name") this.name = newValue ?? "";
			else if (name === "paused") this.paused = parseBoolean(newValue, false);
			else if (name === "volume") this.volume = parseVolume(newValue);
			else if (name === "muted") this.muted = parseBoolean(newValue, false);
			else if (name === "visible") this.visible = parseVisible(newValue);
			else if (name === "backend") this.backend = parseBackend(newValue);
			else if (name === "video-priority") this.videoPriority = parsePriority("video", newValue);
			else if (name === "audio-priority") this.audioPriority = parsePriority("audio", newValue);
			else if (name === "follow") this.follow = parseBoolean(newValue, true);
			else if (name === "announced" && newValue !== null)
				throw new Error("moq-watch: `announced` was renamed to `follow`");
			else if (name === "announced") this.#accept("announced");
			else if (name === "buffer" && newValue !== null)
				throw new Error("moq-watch: `buffer` was renamed to `lookahead`");
			else if (name === "buffer") this.#accept("buffer");
			else if (name === "delay") this.delay = parseDelay(newValue);
			else if (name === "lookahead") this.lookahead = parseLookahead(newValue);
			else if (name === "stretch") this.stretch = parseStretch(newValue);
			else if (name === "catalog-format") this.catalogFormat = parseCatalogFormat(newValue);
			else if (name === "captions") this.captions = newValue || undefined;
			else if (name === "echo") this.echo = parseEcho(newValue);
			else {
				const exhaustive: never = name;
				throw new Error(`Invalid attribute: ${exhaustive}`);
			}
		} catch (error) {
			this.#invalid.update((previous) => new Set(previous).add(name));
			this.#update();
			throw error;
		}
	}

	#accept(name: string) {
		if (!this.#invalid.peek().has(name)) return;
		this.#invalid.update((previous) => {
			const next = new Set(previous);
			next.delete(name);
			return next;
		});
		this.#update();
	}

	#update() {
		this.#enabled.run(this.#connected && this.#invalid.peek().size === 0);
	}

	#reflect(effect: Effect, name: (typeof OBSERVED)[number], value: string | undefined) {
		// Keep refused markup observable until corrected. An echo must never reconfigure a File
		// source or another control whose serialized value omits some of its state.
		if (effect.get(this.#invalid).size) return;
		this.#reflecting = true;
		try {
			if (value === undefined) this.removeAttribute(name);
			else if (this.getAttribute(name) !== value) this.setAttribute(name, value);
		} finally {
			this.#reflecting = false;
		}
	}

	/** The relay URL, mirrored by the `url` attribute. */
	get url(): URL | undefined {
		return this.connection.url.peek();
	}

	set url(value: string | URL | undefined) {
		this.connection.url.set(parseUrl(value instanceof URL ? value.toString() : (value ?? null)));
		this.#accept("url");
	}

	/** The protocol versions to offer, most preferred first, mirrored by the `versions` attribute; undefined offers the defaults. */
	get versions(): readonly string[] | undefined {
		return this.connection.versions.peek();
	}

	set versions(value: readonly string[] | undefined) {
		this.connection.versions.set(value === undefined ? undefined : Moq.Connection.checkVersions(value));
		this.#accept("versions");
	}

	/** The broadcast name, mirrored by the `name` attribute. */
	get name(): Moq.Path.Valid {
		return this.#name.peek();
	}

	set name(value: string | Moq.Path.Valid) {
		this.#name.set(Moq.Path.from(value));
		this.#accept("name");
	}

	/** Whether playback is paused, mirrored by the `paused` attribute. */
	get paused(): boolean {
		return this.controls.paused.peek();
	}

	set paused(value: boolean) {
		this.controls.paused.set(value);
		this.#accept("paused");
	}

	/** The playback level from 0 to 1, preserved while muted and mirrored by the `volume` attribute. */
	get volume(): number {
		return this.controls.audio.volume.peek();
	}

	set volume(value: number) {
		if (!Number.isFinite(value) || value < 0 || value > 1)
			throw invalidAttribute("volume", value, "a number from 0 to 1");
		this.controls.audio.volume.set(value);
		this.#accept("volume");
	}

	/** Whether audio is muted independently of volume, mirrored by the `muted` attribute. */
	get muted(): boolean {
		return this.controls.audio.muted.peek();
	}

	set muted(value: boolean) {
		this.controls.audio.muted.set(value);
		this.#accept("muted");
	}

	/** When to download and render video, mirrored by the `visible` attribute. See {@link Video.Visible}. */
	get visible(): Video.Visible {
		return this.controls.video.visible.peek();
	}

	set visible(value: Video.Visible) {
		this.controls.video.visible.set(parseVisible(value));
		this.#accept("visible");
	}

	/** Which graphics API paints the canvas. See {@link Video.Backend}. */
	get backend(): Video.Backend {
		return this.controls.video.backend.peek();
	}

	set backend(value: Video.Backend) {
		this.controls.video.backend.set(parseBackend(value));
		this.#accept("backend");
	}

	/**
	 * Delivery priority of the video track, mirrored by the `video-priority` attribute: an integer in
	 * `-128..=127`, higher sent first, defaulting to `Catalog.PRIORITY.video`.
	 *
	 * Priority orders every subscription on a connection, so it ranks this video against the other
	 * elements sharing the relay URL as well as against this element's audio and captions.
	 */
	get videoPriority(): number {
		return this.controls.video.priority.peek();
	}

	set videoPriority(value: number) {
		this.controls.video.priority.set(parsePriority("video", String(value)));
		this.#accept("video-priority");
	}

	/**
	 * Delivery priority of the audio track, mirrored by the `audio-priority` attribute: an integer in
	 * `-128..=127`, higher sent first, defaulting to `Catalog.PRIORITY.audio`. It ranks as
	 * {@link videoPriority} does.
	 */
	get audioPriority(): number {
		return this.controls.audio.priority.peek();
	}

	set audioPriority(value: number) {
		this.controls.audio.priority.set(parsePriority("audio", String(value)));
		this.#accept("audio-priority");
	}

	/** Whether to follow the broadcast's announcements, waiting for one before subscribing, mirrored by the `follow` attribute. */
	get follow(): boolean {
		return this.#follow.peek();
	}

	set follow(value: boolean) {
		this.#follow.set(value);
		this.#accept("follow");
	}

	/**
	 * How far playback trails the live edge. See {@link Delay}.
	 *
	 * `"auto"` (the default) sizes the jitter buffer from how late frames arrive. `"instant"` drops the
	 * clock instead: video paints the moment it decodes and audio is disabled.
	 */
	get delay(): Delay {
		return this.controls.delay.peek();
	}

	set delay(value: Delay) {
		if (!Duration.is(value) && value !== "auto" && value !== "instant")
			throw invalidAttribute("delay", value, '"auto", "instant", or a Duration');
		this.controls.delay.set(parseDelay(Duration.is(value) ? formatDuration(value) : value));
		this.#accept("delay");
	}

	/**
	 * Future-dated media held beyond the live edge before playback skips ahead.
	 *
	 * Zero (the default) minimizes latency. A larger value enables buffered playback: build up
	 * future-dated frames (e.g. TTS written faster than real-time) and only skip ahead
	 * once they would sit further than `delay + lookahead` past the playhead. Audio that falls
	 * behind, as after a stall, catches up by playing faster, and skips onto the clock only past
	 * the larger of the lookahead and the {@link stretch}. Call `reset()` at each utterance boundary. Not a jitter buffer: live
	 * streams leave it at zero and tune `delay`.
	 */
	get lookahead(): Duration {
		return this.controls.lookahead.peek();
	}

	set lookahead(value: Duration) {
		if (!Duration.is(value)) throw invalidAttribute("lookahead", value, "a Duration");
		this.controls.lookahead.set(parseLookahead(formatDuration(value)));
		this.#accept("lookahead");
	}

	/**
	 * How far audio may trail the clock before it skips onto it (default: 200 ms), mirrored by the
	 * `stretch` attribute.
	 *
	 * Within it, audio behind the clock, as after a stall, speeds up until it is back on it; past it,
	 * audio skips onto the clock as video does. Zero turns the time stretch off: received audio plays
	 * unaltered and late audio is skipped.
	 */
	get stretch(): Duration {
		return this.controls.stretch.peek();
	}

	set stretch(value: Duration) {
		if (!Duration.is(value)) throw invalidAttribute("stretch", value, "a Duration");
		this.controls.stretch.set(parseStretch(formatDuration(value)));
		this.#accept("stretch");
	}

	/**
	 * Re-anchor playback at an utterance boundary in buffered mode: reset the sync reference
	 * and flush the audio buffer so the next utterance plays from its own first frame.
	 */
	reset(): void {
		this.#player.reset();
	}

	/** The catalog format to read, mirrored by the `catalog-format` attribute; undefined detects it. */
	get catalogFormat(): CatalogFormat | undefined {
		return this.#catalogFormat.peek();
	}

	set catalogFormat(value: CatalogFormat | undefined) {
		this.#catalogFormat.set(parseCatalogFormat(value ?? null));
		this.#accept("catalog-format");
	}

	/**
	 * The catalog to play when `catalogFormat` is `"manual"`, as assigned; other formats ignore it.
	 * The catalog actually played, fetched or manual and minus what this player cannot use, is
	 * `broadcast.out.catalog`.
	 */
	get catalog(): Catalog.Root | undefined {
		return this.#catalog.peek();
	}

	set catalog(value: Catalog.Root | undefined) {
		this.#catalog.set(value);
	}

	/**
	 * The selected caption track name, or `undefined` for off (the default). Captions are opt-in:
	 * assign a track name from `text.out.available` to turn them on. See the `text` source for the
	 * list of renditions the broadcast publishes.
	 */
	get captions(): string | undefined {
		return this.controls.text.target.peek();
	}

	set captions(value: string | undefined) {
		this.controls.text.target.set(value || undefined);
		this.#accept("captions");
	}

	/**
	 * The viewer's feedback name, mirrored by the `echo` attribute; undefined (the default) publishes
	 * no feedback. Once the watched catalog solicits feedback with an `echo` section, the element
	 * publishes `<name>.echo` under its path, reporting what each rendition received and played.
	 * Each element publishes its own: a second element on one connection that resolves the same
	 * feedback path publishes nothing and warns until the first one leaves, so give each its own
	 * name. One visible path segment: a `/` or a leading `.` is refused.
	 */
	get echo(): string | undefined {
		return this.#echo.peek();
	}

	set echo(value: string | undefined) {
		this.#echo.set(parseEcho(value ?? null));
		this.#accept("echo");
	}
}

/** The attributes `<moq-sync>` observes. */
const SYNC_OBSERVED = ["delay", "cap"] as const;

// Parse a `<moq-sync>` delay: as `<moq-watch>`'s, except "instant", which a shared timeline can't honor.
function parseGroupDelay(value: string | null): Exclude<Delay, "instant"> {
	if (value === null) return "auto";
	const trimmed = value.trim();
	if (trimmed === "auto") return trimmed;
	const parsed = parseDuration(trimmed);
	if (parsed !== undefined) return parsed;
	throw invalidAttribute("delay", value, '"auto" or a duration like "300ms"', "moq-sync");
}

// Parse the `cap` attribute: a duration, or the default when absent.
function parseCap(value: string | null): Duration {
	if (value === null) return DELAY_MAX;
	const parsed = parseDuration(value);
	if (parsed !== undefined) return parsed;
	throw invalidAttribute("cap", value, 'a duration like "10s"', "moq-sync");
}

// The `<moq-sync>` holding `element` in the flat tree, as rendered: through the slot a component
// assigns it to, and past the shadow root of any component in between, as a `<camera-tile>` that
// renders its `<moq-watch>` in its own shadow DOM.
function enclosingSync(element: Element): MoqSync | undefined {
	let node = element;
	for (;;) {
		const root = node.getRootNode();
		// A shadow root is never the node itself; a detached `<a href>` is its own root, with a string `host`.
		const shadow = root !== node && "host" in root ? (root as ShadowRoot) : undefined;
		// A child of an open shadow host that no slot takes isn't rendered, so no group holds it, as one
		// named for a slot a `<moq-sync>` doesn't have. A closed host can't be told apart, so its children
		// are walked through it.
		const inner = node.parentElement?.shadowRoot;
		if (!node.assignedSlot && inner) {
			// Its component may render a slot for it later, which only its own shadow root hears.
			hear(inner);
			return undefined;
		}
		const parent = node.assignedSlot ?? node.parentElement ?? shadow?.host ?? null;
		if (!parent) return undefined;
		if (parent instanceof MoqSync) return parent;
		node = parent;
	}
}

// Every connected `<moq-watch>`, which look for their group again whenever the flat tree may have
// moved them into or out of one without disconnecting them: a slot inside a `<moq-sync>` reassigned,
// or a `<moq-sync>` added or removed around them. Walking only a slot's assigned elements would miss
// a `<moq-watch>` in a slotted component's shadow root, and one whose slot left the group.
const connectedWatches = new Set<MoqWatch>();

function relinkAll(): void {
	for (const watch of connectedWatches) watch.relink();
}

// The shadow roots whose slot changes relink every watch: a `slotchange` stays in the tree it fires
// in, so a component inside a `<moq-sync>` that renders a slot for a waiting `<moq-watch>` only later
// tells no `<moq-sync>`. A listener lives as long as its root.
const heard = new WeakSet<ShadowRoot>();

function hear(root: ShadowRoot): void {
	if (heard.has(root)) return;
	heard.add(root);
	root.addEventListener("slotchange", relinkAll);
}

// `<moq-sync>`'s default style, one constructed sheet per document, which needs no inline-style
// permission under a strict CSP.
const syncStyles = new WeakMap<Document, CSSStyleSheet>();

/**
 * The `<moq-sync>` element: plays every `<moq-watch>` inside it in step, showing the same capture
 * instant, aligned through each broadcast's catalog `sync.clock`. A member that can't keep up
 * within the `cap` plays alone and carries an `out-of-sync` attribute until it fits again. Lays out
 * as its children alone (`display: contents`) by default, so it can wrap the cells of a CSS grid;
 * the page's own CSS overrides that, as to make it the grid.
 */
export class MoqSync extends HTMLElement {
	/** The attributes the browser reports changes to. */
	static observedAttributes: typeof SYNC_OBSERVED = SYNC_OBSERVED;

	/** The group's settings, which its members' own `delay` gives way to. */
	readonly controls = {
		delay: new Signal<Exclude<Delay, "instant">>("auto"),
		cap: new Signal<Duration>(DELAY_MAX),
	};

	#sync = this.#open();
	// Whether `close()` ended `#sync`, which a later connect then replaces.
	#closed = false;

	/** The shared clock every enclosed `<moq-watch>` joins: a fresh one once connected again after `close()`. */
	get sync(): Sync {
		return this.#sync;
	}

	#open(): Sync {
		return new Sync({ delay: this.controls.delay, cap: this.controls.cap });
	}

	// Reflects the controls back to their attributes, whoever writes them, from the first connect on.
	#signals?: Effect;

	constructor() {
		super();
		// Its children render through a slot in its own shadow root, whose `:host` default any rule the
		// page sets on `<moq-sync>` beats, whatever its specificity or cascade layer.
		const shadow = this.attachShadow({ mode: "open" });
		shadow.append(document.createElement("slot"));
		// A slot whose assignment changes inside this group, its own or a component's rendered within
		// it, as a component rendering after its children connected: every `<moq-watch>` looks for its
		// group again (see `connectedWatches`).
		this.addEventListener("slotchange", relinkAll);
		shadow.addEventListener("slotchange", relinkAll);
		const view = this.ownerDocument.defaultView as (Window & typeof globalThis) | null;
		if (!view) return;
		let sheet = syncStyles.get(this.ownerDocument);
		if (!sheet) {
			sheet = new view.CSSStyleSheet();
			sheet.replaceSync(":host { display: contents; }");
			syncStyles.set(this.ownerDocument, sheet);
		}
		shadow.adoptedStyleSheets = [sheet];
	}

	/** Called by the browser when the element joins a document. */
	connectedCallback() {
		// Mounted again after `close()`, as a framework's cleanup and remount: a closed clock syncs no one.
		if (this.#closed) {
			this.#closed = false;
			this.#sync = this.#open();
		}
		// A `<moq-sync>` rendered around players already connected, as a component's new template, and
		// the players of a group opened again.
		relinkAll();
		if (this.#signals) return;
		this.#signals = new Effect();
		this.#signals.run((effect) => {
			const delay = effect.get(this.controls.delay);
			this.#reflect(effect, "delay", Duration.is(delay) ? formatDuration(delay) : delay);
		});
		this.#signals.run((effect) => this.#reflect(effect, "cap", formatDuration(effect.get(this.controls.cap))));
	}

	/** Called by the browser when the element leaves its document: the players it held play alone. */
	disconnectedCallback() {
		relinkAll();
	}

	/**
	 * Release the group's clock and effects, as when a page discards a camera wall for good: its
	 * members then play alone. Removing the element alone keeps them, in case it is added back;
	 * connecting it again after `close()` opens a fresh group its players join.
	 */
	close(): void {
		this.#signals?.close();
		this.#signals = undefined;
		this.#sync.close();
		this.#closed = true;
	}

	/** Called by the browser when an observed attribute changes. */
	attributeChangedCallback(name: (typeof SYNC_OBSERVED)[number], oldValue: string | null, newValue: string | null) {
		if (this.#reflecting || oldValue === newValue) return;
		try {
			if (name === "delay") this.controls.delay.set(parseGroupDelay(newValue));
			else if (name === "cap") this.controls.cap.set(parseCap(newValue));
			else {
				const exhaustive: never = name;
				throw new Error(`Invalid attribute: ${exhaustive}`);
			}
			this.#accept(name, true);
		} catch (err) {
			// Keep the refused markup visible until it is corrected, as `<moq-watch>` does.
			this.#accept(name, false);
			throw err;
		}
	}

	/** How far the group trails its members' live edge: `"auto"` holds each member's own measured target. */
	get delay(): Exclude<Delay, "instant"> {
		return this.controls.delay.peek();
	}

	set delay(value: Exclude<Delay, "instant">) {
		if (!Duration.is(value) && typeof value !== "string")
			throw invalidAttribute("delay", value, '"auto" or a Duration', "moq-sync");
		this.controls.delay.set(parseGroupDelay(Duration.is(value) ? formatDuration(value) : value));
		// A valid value written as a property corrects a refused attribute too.
		this.#accept("delay", true);
	}

	/** The most a member may trail its own earliest arrival to stay in step (default: 10 s). */
	get cap(): Duration {
		return this.controls.cap.peek();
	}

	set cap(value: Duration) {
		if (!Duration.is(value)) throw invalidAttribute("cap", value, "a Duration", "moq-sync");
		this.controls.cap.set(value);
		this.#accept("cap", true);
	}

	// Write a property's value back to its attribute, so the markup never shows a stale value that
	// setting it again would then skip as unchanged.
	#reflecting = false;
	// The attributes holding a refused value, which reflection leaves alone until a valid value
	// replaces it, which then reflects at once, even when that value was already in force.
	#refused = new Signal<ReadonlySet<(typeof SYNC_OBSERVED)[number]>>(new Set());
	#accept(name: (typeof SYNC_OBSERVED)[number], valid: boolean): void {
		const refused = this.#refused.peek();
		if (refused.has(name) !== valid) return;
		const next = new Set(refused);
		if (valid) next.delete(name);
		else next.add(name);
		this.#refused.set(next);
	}
	#reflect(effect: Effect, name: (typeof SYNC_OBSERVED)[number], value: string): void {
		if (effect.get(this.#refused).has(name)) return;
		this.#reflecting = true;
		try {
			if (this.getAttribute(name) !== value) this.setAttribute(name, value);
		} finally {
			this.#reflecting = false;
		}
	}
}

// Defined first, so a `<moq-watch>` already inside one finds it upgraded.
customElements.define("moq-sync", MoqSync);
customElements.define("moq-watch", MoqWatch);

declare global {
	interface HTMLElementTagNameMap {
		"moq-sync": MoqSync;
		"moq-watch": MoqWatch;
	}
}
