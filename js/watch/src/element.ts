/**
 * The `<moq-watch>` custom element: a broadcast player driven by HTML attributes, and
 * `<moq-sync>`, which plays every `<moq-watch>` inside it in step.
 *
 * Side-effectful: importing this registers both elements.
 *
 * @module
 */

import { HTMLElement as BrowserHTMLElement, Enabled, follow, stylesheet } from "@moq/browser";
import { replaceCanvas } from "@moq/browser/video";
import { Duration, Wall } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Moq from "@moq/net";
import { Derived, Effect, type Getter, Signal } from "@moq/signals";
import type * as Audio from "./audio/index.ts";
import { type Broadcast, type BroadcastReader, CATALOG_FORMATS, type CatalogFormat } from "./broadcast.ts";
import { formatDuration, parseDuration } from "./duration.ts";
import { checkName, Echo } from "./echo.ts";
import { Player, type PlayerState } from "./player.ts";
import type { PlayerQuality } from "./quality.ts";
import { DELAY_MAX, type Delay, isAutoDelay, type Mode, STRETCH, type Sync, validateDelay } from "./sync.ts";
import type * as Text from "./text/index.ts";
import { Timeline, type TimelineDelay } from "./timeline.ts";
import type * as Video from "./video/index.ts";

export type { PlayerSecondaryError, PlayerState } from "./player.ts";

/** Importable without a DOM. Keep the native base in declarations. @internal */
const HTMLElement = globalThis.HTMLElement ?? BrowserHTMLElement;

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

function parseSpeed(value: string | null): number {
	if (value === null) return 1;
	const speed = Number(value.trim());
	if (value.trim() && Number.isFinite(speed) && speed > 0) return speed;
	throw invalidAttribute("speed", value, "a positive finite number");
}

/** The attributes the element observes. */
const OBSERVED = [
	"url",
	"versions",
	"name",
	"archive",
	"mode",
	"speed",
	"paused",
	"volume",
	"muted",
	"visible",
	"backend",
	"video-priority",
	"audio-priority",
	"follow",
	"delay",
	"delay-min",
	"delay-max",
	"lookahead",
	"stretch",
	"catalog-format",
	"captions",
	"echo",
] as const;

type Attribute = (typeof OBSERVED)[number];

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

function parseDelayBound(name: "delay-min" | "delay-max", value: string | null): Duration | undefined {
	if (value === null) return undefined;
	const parsed = parseDuration(value);
	if (parsed !== undefined) return parsed;
	throw invalidAttribute(name, value, 'a duration like "300ms"');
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

/** Parse the playback mode, defaulting to live when omitted. @internal */
export function parseMode(value: string | null): Mode {
	if (value === null) return "live";
	if (value === "live" || value === "dvr") return value;
	throw invalidAttribute("mode", value, '"live" or "dvr"');
}

/** Parse the element's catalog-format attribute, refusing unknown formats. @internal Exported for its test. */
export function parseCatalogFormat(value: string | null): CatalogFormat | undefined {
	if (value === null) return undefined;
	const format = CATALOG_FORMATS.find((format) => format === value);
	if (format) return format;
	throw invalidAttribute("catalog-format", value, CATALOG_FORMATS.join(", "));
}

/**
 * Parse a boolean attribute: absent uses `defaultValue`, and only the attribute name, bare
 * presence, or an explicit true/false form is accepted.
 */
function parseBoolean(name: string, value: string | null, defaultValue: boolean): boolean {
	if (value === null) return defaultValue;
	const normalized = value.trim().toLowerCase();
	if (normalized === "" || normalized === name || normalized === "true" || normalized === "1") return true;
	if (normalized === "false" || normalized === "0") return false;
	throw invalidAttribute(name, value, '"" (present), "true", "false", "1", or "0"');
}

// Rules on the shadow host lose to any page CSS, layered or not, unlike an inline style. They also beat
// the browser's own `[hidden]`, so restore it; "until-found" hides without `display`.
const STYLES = `
:host { display: block; position: relative; }
:host([hidden]:not([hidden="until-found" i])) { display: none; }
`;

/** The `<moq-watch>` element: plays a broadcast into a nested <canvas>. */
export default class MoqWatch extends HTMLElement {
	/** The attributes the browser reports changes to. */
	static observedAttributes: typeof OBSERVED = OBSERVED;

	// The element's own connection, shared with every other element on the page pointing at the same URL.
	readonly #internal: Moq.Connection;
	// Holds only the default styles; the canvas and captions stay in the page's tree, slotted through.
	readonly #root: ShadowRoot;
	// A page-owned connection lent via `connection`, which suspends the internal one.
	readonly #borrowed = new Signal<Moq.Connection | undefined>(undefined);
	/** Read-only signals from the element. */
	readonly out: {
		/** The connection in use, including any connection lent by the page. */
		readonly connection: Getter<Moq.Connection>;
		/** The broadcast being played: `broadcast`, or the {@link archive} once `mode="dvr"` reads it. */
		readonly broadcast: Getter<BroadcastReader>;
		/** What the player is doing, as one plain value. `<moq-watch-ui>` draws its whole status from it. */
		readonly state: Getter<PlayerState>;
		/** A demand-driven, plain snapshot of playback quality and viewer health. */
		readonly quality: Getter<PlayerQuality>;
	};

	readonly #player: Player;
	readonly #archive = new Signal<Moq.Path.Valid | undefined>(undefined);

	/** The live broadcast being watched. DVR playback may read the archive instead; see `out.broadcast`. */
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
	 * The user controls, writable Signals the element's player shares. The UI and the
	 * attribute/property accessors read and write these directly.
	 */
	readonly controls = {
		/** Whether playback is paused, which also stops the download. */
		paused: new Signal(false),
		/** Whether to join live or play from the oldest retained media on timed tracks. */
		mode: new Signal<Mode>("live"),
		/** How fast DVR playback moves, positive and finite. Audio plays only at 1. */
		speed: new Signal(1),
		/** How far playback trails the live edge. */
		delay: new Signal<Delay>("auto"),
		/** Future-dated media held beyond the live edge before playback skips ahead. */
		lookahead: new Signal<Duration>(Duration.ZERO),
		/** How far audio may trail the clock before it skips onto it; zero turns the time stretch off. */
		stretch: new Signal<Duration>(STRETCH),
		/** Video controls. */
		video: {
			/**
			 * The desired video rendition: a rendition ID, or size and bitrate budgets to select by.
			 * Selection also fits the element's rendered size, unless `width` or `height` is set here.
			 */
			target: new Signal<Video.Target | undefined>(undefined),
			/** When video is downloaded relative to the canvas position. See {@link Video.Visible}. */
			visible: new Signal<Video.Visible>("20%"),
			/** Which graphics API paints the canvas. See {@link Video.Backend}. */
			backend: new Signal<Video.Backend>("auto"),
			/** Delivery priority of the video track against the connection's other subscriptions. */
			priority: new Signal<number>(Catalog.PRIORITY.video),
		},
		/** Audio controls. */
		audio: {
			/** The desired audio rendition, or automatic selection when unset. */
			target: new Signal<Audio.Target | undefined>(undefined),
			/** The playback volume, from 0 to 1. */
			volume: new Signal(0.5),
			/** Whether to silence the audio, which also stops its download. */
			muted: new Signal(false),
			/** Stereo position from `-1` (left) to `1` (right); undefined plays the source's own channels. */
			pan: new Signal<number | undefined>(undefined),
			/** Delivery priority of the audio track against the connection's other subscriptions. */
			priority: new Signal<number>(Catalog.PRIORITY.audio),
		},
		/** The viewer's bandwidth controls. */
		viewer: {
			/** The viewer ceiling in bits per second instead of the catalog's, or 0 to claim none. */
			max: new Signal<number | undefined>(undefined),
		},
		/** Caption controls. */
		text: {
			/** The selected caption rendition ID, or undefined for off (the default; captions are opt-in). */
			target: new Signal<string | undefined>(undefined),
		},
	};

	// The rest of the player's settings, each behind a property of its own.
	#name = new Signal<Moq.Path.Valid>(Moq.Path.empty());
	#follow = new Signal(true);
	#catalogFormat = new Signal<CatalogFormat | undefined>(undefined);
	#catalog = new Signal<Catalog.Root | undefined>(undefined);
	#echo = new Signal<string | undefined>(undefined);

	// The canvas element to render into.
	#canvas = new Signal<HTMLCanvasElement | undefined>(undefined);

	// The element's rendered size in device pixels, or undefined while unmounted or not yet laid out.
	#size = new Signal<{ width: number; height: number } | undefined>(undefined);

	// The overlay element captions are drawn into, created lazily on connect (custom elements may not
	// touch children in their constructor). Positioned to fill the element, above the canvas.
	#captionsOverlay = new Signal<HTMLElement | undefined>(undefined);
	#captionsOverlayEl?: HTMLDivElement;

	// Controls the element narrows by its own state before the player reads them.
	#target = new Signal<Video.Target | undefined>(undefined);
	#muted = new Signal(false);
	#surface = new Signal<Video.Canvas | undefined>(undefined);
	// The enclosing `<moq-sync>`'s timeline, while connected inside one.
	#timeline = new Signal<Timeline | undefined>(undefined);

	// Whether the element is connected to a document.
	#connected = false;
	// The attributes holding a refused value, which suspend the element until corrected.
	#invalid = new Signal<ReadonlySet<string>>(new Set());
	// Whether to connect and play: `#update` gates it on the element's state, and the page may turn it off.
	#gate = new Enabled();
	// Whether to connect and play, whichever connection is active.
	#enabled = this.#gate.live;

	/**
	 * Use this effect for subscriptions that should survive removing and reattaching the element.
	 * The connection and media handles keep their identity across mounts. When discarding the
	 * element permanently, call {@link close} to release its resources.
	 */
	readonly signals = new Effect();
	#unmount?: () => void;
	#closed = false;
	// Each mirrored attribute's value as the property currently formats it.
	#mirrors = new Map<Attribute, () => string | undefined>();
	// Values written by the element for delay bounds. A matching callback is reflection; a different
	// callback is page-authored and must participate in delay conflict validation.
	#reflectedDelayBounds = new Map<"delay-min" | "delay-max", string | null>();

	constructor() {
		super();

		this.#root = this.attachShadow({ mode: "open" });
		this.#root.appendChild(document.createElement("slot"));

		this.#internal = new Moq.Connection({
			enabled: this.#gate,
		});
		// Only the internal connection: a lent one belongs to the page.
		this.signals.cleanup(() => this.#internal.close());
		this.signals.cleanup(() => this.#gate.close());

		const active = new Derived([this.#borrowed], (borrowed) => borrowed ?? this.#internal);

		// Registered before the player's own effects, so it never acts on a control before these narrow it.
		this.signals.run((effect) => {
			const target = effect.get(this.controls.video.target);
			const size = effect.get(this.#size);
			// An explicit width or height replaces the rendered size whole: mixing them would skew the box.
			const fits = size && target?.width === undefined && target?.height === undefined;
			// Forced, as the page may have changed the same object in place.
			this.#target.set(fits ? { ...target, ...size } : target, true);
		});
		this.signals.run((effect) => {
			// A zero level stops downloads without rewriting the user's mute control.
			this.#muted.set(effect.get(this.controls.audio.muted) || effect.get(this.controls.audio.volume) === 0);
		});
		this.signals.run((effect) => {
			this.#surface.set(effect.get(this.#enabled) ? effect.get(this.#canvas) : undefined);
		});

		this.#player = new Player({
			connection: active,
			enabled: this.#enabled,
			name: this.#name,
			follow: this.#follow,
			catalogFormat: this.#catalogFormat,
			catalog: this.#catalog,
			archive: this.#archive,
			timeline: this.#timeline,
			...this.controls,
			video: { ...this.controls.video, target: this.#target, canvas: this.#surface },
			audio: { ...this.controls.audio, muted: this.#muted },
			text: { ...this.controls.text, container: this.#captionsOverlay },
		});
		this.signals.cleanup(() => this.#player.close());
		this.out = {
			connection: active,
			broadcast: this.#player.out.broadcast,
			state: this.#player.out.state,
			quality: this.#player.out.quality,
		};

		// Owned here rather than by the player, which only reads its origin: feedback publishes into it.
		const echo = new Echo({
			broadcast: this.#player.broadcast,
			origin: follow(new Derived([active], (connection) => connection.origin)),
			enabled: this.#enabled,
			name: this.#echo,
			probe: follow(new Derived([active], (connection) => connection.probe)),
			sample: follow(new Derived([active], (connection) => connection.sample)),
			transport: follow(new Derived([active], (connection) => connection.transport)),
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

		this.signals.cleanup(() => this.#mirrors.clear());
		this.signals.cleanup(() => connectedWatches.delete(this));
		this.#mirror("url", this.#internal.url, (value) => value?.toString());
		this.#mirror("versions", this.#internal.versions, (value) => value?.join(","));
		this.#mirror("name", this.#name, (value) => value.toString());
		this.#mirror("archive", this.#archive, (value) => value);
		this.#mirror("mode", this.controls.mode, (value) => (value === "live" ? undefined : value));
		this.#mirror("muted", this.controls.audio.muted, (value) => (value ? "" : undefined));
		this.#mirror("paused", this.controls.paused, (value) => (value ? "" : undefined));
		this.#mirror("volume", this.controls.audio.volume, (value) => value.toString());
		this.#mirror("speed", this.controls.speed, (value) => value.toString());
		this.#mirror("visible", this.controls.video.visible, (value) => value);
		this.#mirror("backend", this.controls.video.backend, (value) => value);
		this.#mirror("video-priority", this.controls.video.priority, (value) => value.toString());
		this.#mirror("audio-priority", this.controls.audio.priority, (value) => value.toString());
		this.#mirror("follow", this.#follow, (value) => (value ? "" : "false"));
		this.#mirror("catalog-format", this.#catalogFormat, (value) => value);
		this.#mirror("captions", this.controls.text.target, (value) => value);
		this.#mirror("echo", this.#echo, (value) => value);
		this.#mirror("delay", this.controls.delay, (value) => {
			if (Duration.is(value)) return formatDuration(value);
			return isAutoDelay(value) ? "auto" : value;
		});
		this.#mirror("delay-min", this.controls.delay, (value) =>
			isAutoDelay(value) && value !== "auto" && value.min !== undefined ? formatDuration(value.min) : undefined,
		);
		this.#mirror("delay-max", this.controls.delay, (value) =>
			isAutoDelay(value) && value !== "auto" && value.max !== undefined ? formatDuration(value.max) : undefined,
		);
		this.#mirror("lookahead", this.controls.lookahead, (value) => formatDuration(value));
		this.#mirror("stretch", this.controls.stretch, (value) => formatDuration(value));

		// Styleable state, not a setting: never observed, so it needs no reflection guard. A `<moq-sync>`
		// that refused this element's own delay or lookahead says why.
		this.signals.run((effect) => {
			const timeline = effect.get(this.sync.out.timeline);
			this.toggleAttribute("out-of-sync", timeline.kind === "apart");
			if (timeline.kind === "apart" && timeline.error) reportError(timeline.error);
		});
	}

	#mount(scope: Effect) {
		for (const name of this.#mirrors.keys()) this.#reconcile(name);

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
		scope.cleanup(() => observer.disconnect());
		setCanvas();
		scope.cleanup(() => this.#canvas.set(undefined));

		// A canvas that lost its GPU never hands out another context, so swap in a fresh copy. The
		// observer above picks it up, which clears the error and selects a renderer again.
		scope.run((effect) => {
			if (effect.get(this.renderer.out.error)?.name !== "InvalidStateError") return;
			// Peek: rerunning on the swap itself would replace the fresh canvas before the error clears.
			const canvas = this.#canvas.peek();
			if (canvas) replaceCanvas(canvas);
		});

		// Track the element's rendered size for the rendition picker, scaled by devicePixelRatio so
		// high-DPI screens still get sharp renditions.
		const updateDimensions = (width: number, height: number) => {
			if (width <= 0 || height <= 0) return;
			const dpr = window.devicePixelRatio || 1;
			this.#size.set({ width: Math.round(width * dpr), height: Math.round(height * dpr) });
		};

		const resizeObserver = new ResizeObserver((entries) => {
			const entry = entries[0];
			if (!entry) return;
			updateDimensions(entry.contentRect.width, entry.contentRect.height);
		});
		resizeObserver.observe(this);
		scope.cleanup(() => resizeObserver.disconnect());
		scope.cleanup(() => this.#size.set(undefined));

		// Seed with the current size in case the observer doesn't fire immediately
		// (e.g. the element is still 0x0 when we attach).
		const rect = this.getBoundingClientRect();
		updateDimensions(rect.width, rect.height);
	}

	// Annoyingly, we have to use these callbacks to figure out when the element is connected to the DOM.
	// This wouldn't be so bad if there was a destructor for web components to clean up our effects.
	/** Called by the browser when the element joins a document. */
	connectedCallback() {
		// A closed element has nothing left to mount.
		if (this.#closed) return;
		this.#unmount = this.signals.run((scope) => this.#mount(scope));
		this.#connected = true;
		connectedWatches.add(this);
		this.#timeline.set(enclosingSync(this)?.timeline);
		this.#update();
		// Constructed, since a strict CSP refuses a <style>. Reuse it across mounts in one document.
		const sheet = stylesheet(this.ownerDocument, STYLES);
		if (sheet) this.#root.adoptedStyleSheets = [sheet];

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
		if (this.#connected) this.#timeline.set(enclosingSync(this)?.timeline);
	}

	/** Called by the browser when the element leaves its document. */
	disconnectedCallback() {
		this.#unmount?.();
		this.#unmount = undefined;
		this.#connected = false;
		connectedWatches.delete(this);
		this.#timeline.set(undefined);
		this.#update();
	}

	/** Called by the browser when an observed attribute changes. */
	attributeChangedCallback(name: (typeof OBSERVED)[number], oldValue: string | null, newValue: string | null) {
		if (oldValue === newValue) return;
		if (name === "delay-min" || name === "delay-max") {
			if (this.#reflectedDelayBounds.get(name) !== newValue) this.#reflectedDelayBounds.delete(name);
		}
		// Our own reflection, or a value the property already holds. Reflecting drains the element's
		// queued callbacks (such as other attributes during upgrade), so this compares values rather
		// than skipping every callback while a reflection runs.
		const current = this.#mirrors.get(name);
		const delayAttribute = name === "delay" || name === "delay-min" || name === "delay-max";
		const delayInvalid =
			delayAttribute && ["delay", "delay-min", "delay-max"].some((name) => this.#invalid.peek().has(name));
		if (current && (current() ?? null) === newValue && !delayInvalid) {
			this.#accept(name);
			return;
		}
		try {
			if (name === "url") this.url = parseUrl(newValue);
			else if (name === "versions") this.versions = parseVersions(newValue);
			else if (name === "name") this.name = newValue ?? "";
			else if (name === "paused") this.paused = parseBoolean(name, newValue, false);
			else if (name === "volume") this.volume = parseVolume(newValue);
			else if (name === "speed") this.speed = parseSpeed(newValue);
			else if (name === "muted") this.muted = parseBoolean(name, newValue, false);
			else if (name === "visible") this.visible = parseVisible(newValue);
			else if (name === "backend") this.backend = parseBackend(newValue);
			else if (name === "video-priority") this.videoPriority = parsePriority("video", newValue);
			else if (name === "audio-priority") this.audioPriority = parsePriority("audio", newValue);
			else if (name === "follow") this.follow = parseBoolean(name, newValue, true);
			else if (name === "mode") this.mode = parseMode(newValue);
			else if (name === "archive") this.archive = newValue || undefined;
			else if (name === "delay" || name === "delay-min" || name === "delay-max") this.#setDelayAttributes(name);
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

	#accept(name: Attribute) {
		if (this.#invalid.peek().has(name)) {
			this.#invalid.update((previous) => {
				const next = new Set(previous);
				next.delete(name);
				return next;
			});
			this.#update();
		}
		this.#reconcile(name);
		// A later write in this task can cancel the change, and the signal then notifies nobody.
		queueMicrotask(() => this.#reconcile(name));
	}

	#reconcile(name: Attribute) {
		const current = this.#mirrors.get(name);
		if (current) this.#reflect(name, current());
	}

	#update() {
		this.#gate.run(this.#connected && this.#invalid.peek().size === 0);
	}

	#mirror<T>(name: Attribute, signal: Getter<T>, format: (value: T) => string | undefined) {
		// Subscribe only to changes. Writing defaults here would mutate a custom element during construction.
		this.#mirrors.set(name, () => format(signal.peek()));
		this.signals.cleanup(signal.subscribe(() => this.#reconcile(name)));
	}

	#reflect(name: Attribute, value: string | undefined) {
		if (this.#invalid.peek().has(name)) return;
		if (name === "delay-min" || name === "delay-max") {
			const current = this.getAttribute(name);
			const next = value ?? null;
			const canonicalizesAuthorValue =
				current !== null &&
				value !== undefined &&
				!this.#reflectedDelayBounds.has(name) &&
				parseDuration(current)?.asMillis() === parseDuration(value)?.asMillis();
			if (current !== next && !canonicalizesAuthorValue) this.#reflectedDelayBounds.set(name, next);
		}
		if (value === undefined) this.removeAttribute(name);
		else if (this.getAttribute(name) !== value) this.setAttribute(name, value);
	}

	/**
	 * The relay connection: the element's own, shared with every other element on the page pointing
	 * at the same URL, or a page-owned one assigned here. Its `origin` is where the broadcasts live.
	 *
	 * Assigning a connection suspends the element's own and plays over the assigned one, which the
	 * element never dials, configures, or closes; assigning undefined resumes the element's own.
	 */
	get connection(): Moq.Connection {
		return this.out.connection.peek();
	}

	set connection(value: Moq.Connection | undefined) {
		// A closed element runs nothing, so it never observes a lent connection again.
		if (this.#closed) return;
		const borrowed = value === this.#internal ? undefined : value;
		this.#borrowed.set(borrowed);
		this.#gate.borrow(borrowed?.enabled);
	}

	/** The `url` attribute configures only the element's own connection. Invalid markup still suspends the element. */
	get url(): URL | undefined {
		return this.#internal.url.peek();
	}

	set url(value: string | URL | undefined) {
		this.#internal.url.set(parseUrl(value instanceof URL ? value.toString() : (value ?? null)));
		this.#accept("url");
	}

	/** Versions for the element's own connection, most preferred first. Undefined offers the defaults. Invalid markup still suspends the element. */
	get versions(): readonly string[] | undefined {
		return this.#internal.versions.peek();
	}

	set versions(value: readonly string[] | undefined) {
		this.#internal.versions.set(value === undefined ? undefined : Moq.Connection.checkVersions(value));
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

	/** Join live (default) or play from the oldest retained media on timed tracks, mirrored by the `mode` attribute. */
	get mode(): Mode {
		return this.controls.mode.peek();
	}

	set mode(value: Mode) {
		this.controls.mode.set(parseMode(value));
		this.#accept("mode");
	}

	/**
	 * The name of a broadcast holding this one's history past the live broadcast's max age, mirrored by
	 * the `archive` attribute. {@link seek} plays from it once the live broadcast let go of the time.
	 */
	get archive(): Moq.Path.Valid | undefined {
		return this.#archive.peek();
	}

	set archive(value: string | Moq.Path.Valid | undefined) {
		this.#archive.set(value === undefined ? undefined : Moq.Path.from(value));
		this.#accept("archive");
	}

	/** Whether playback is paused, mirrored by the `paused` attribute. */
	get paused(): boolean {
		return this.controls.paused.peek();
	}

	set paused(value: boolean) {
		this.controls.paused.set(value);
		this.#accept("paused");
	}

	/**
	 * How fast DVR playback moves, mirrored by the `speed` attribute: `1` (the default) is normal, and
	 * the only speed with audio. A fast playhead continues at normal speed once it reaches the live edge.
	 */
	get speed(): number {
		return this.controls.speed.peek();
	}

	set speed(value: number) {
		if (!Number.isFinite(value) || value <= 0) throw invalidAttribute("speed", value, "a positive finite number");
		this.controls.speed.set(value);
		this.#accept("speed");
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
	 * `"auto"` (the default) sizes the jitter buffer from how late frames arrive. An object with
	 * optional `min` and `max` bounds keeps that automatic delay within those bounds. `"instant"` drops
	 * the clock instead: video paints the moment it decodes and audio is disabled. The object form is
	 * reflected as `delay="auto"` with optional `delay-min` and `delay-max` attributes.
	 */
	get delay(): Delay {
		return this.controls.delay.peek();
	}

	set delay(value: Delay) {
		try {
			validateDelay(value);
			// Plain automatic mode keeps any bounds already assigned through the object form or attributes.
			if (value === "auto") {
				const min = parseDelayBound("delay-min", this.getAttribute("delay-min"));
				const max = parseDelayBound("delay-max", this.getAttribute("delay-max"));
				if (min !== undefined || max !== undefined) {
					value = { ...(min === undefined ? {} : { min }), ...(max === undefined ? {} : { max }) };
				} else {
					const current = this.controls.delay.peek();
					value = isAutoDelay(current) && current !== "auto" ? current : value;
				}
			}
			validateDelay(value);
		} catch (error) {
			throw invalidAttribute("delay", value, error instanceof Error ? error.message : "a valid delay");
		}
		this.controls.delay.set(value);
		this.#acceptDelay();
	}

	#setDelayAttributes(name: "delay" | "delay-min" | "delay-max"): void {
		try {
			const delay = parseDelay(this.getAttribute("delay"));
			const min = parseDelayBound("delay-min", this.getAttribute("delay-min"));
			const max = parseDelayBound("delay-max", this.getAttribute("delay-max"));
			const reflectedMin = this.#reflectedDelayBounds.get("delay-min");
			const reflectedMax = this.#reflectedDelayBounds.get("delay-max");
			const hasAuthorBound =
				(min !== undefined && reflectedMin !== this.getAttribute("delay-min")) ||
				(max !== undefined && reflectedMax !== this.getAttribute("delay-max"));
			if (
				!isAutoDelay(delay) &&
				(hasAuthorBound || ((name === "delay-min" || name === "delay-max") && this.getAttribute(name) !== null))
			) {
				throw new Error('only when delay is "auto"');
			}
			const next =
				isAutoDelay(delay) && (min !== undefined || max !== undefined)
					? { ...(min === undefined ? {} : { min }), ...(max === undefined ? {} : { max }) }
					: delay;
			validateDelay(next);
			this.controls.delay.set(next);
			this.#acceptDelay();
		} catch (error) {
			throw invalidAttribute(
				name,
				this.getAttribute(name),
				error instanceof Error ? error.message : "a valid delay",
			);
		}
	}

	#acceptDelay() {
		const invalid = this.#invalid.peek();
		if (invalid.has("delay") || invalid.has("delay-min") || invalid.has("delay-max")) {
			this.#invalid.update((previous) => {
				const next = new Set(previous);
				next.delete("delay");
				next.delete("delay-min");
				next.delete("delay-max");
				return next;
			});
			this.#update();
		}
		for (const name of ["delay", "delay-min", "delay-max"] as const) {
			this.#reconcile(name);
			queueMicrotask(() => this.#reconcile(name));
		}
	}

	/**
	 * Future-dated media held beyond the live edge before playback skips ahead.
	 *
	 * Zero (the default) minimizes latency. A larger value enables buffered playback: build up
	 * future-dated frames (e.g. TTS written faster than real-time) and only skip ahead
	 * once they would sit further than `delay + lookahead` past the playhead. Audio that falls
	 * behind, as after a stall, catches up by playing faster, and skips onto the clock only past
	 * the larger of the lookahead and the {@link stretch}. Call {@link reset} only to interrupt: utterances that should all play need none. Not a jitter buffer: live
	 * streams leave it at zero and tune `delay`. With lookahead, audio and video start
	 * `delay + lookahead` behind the newest frame, so a reply written in one burst plays from its
	 * opening. Buffered video switches seek to the playhead on timed tracks. Groups are requested oldest first, but
	 * a relay also serving live viewers at the same priority forwards newest first.
	 */
	get lookahead(): Duration {
		return this.controls.lookahead.peek();
	}

	set lookahead(value: Duration) {
		if (!Duration.is(value)) throw invalidAttribute("lookahead", value, "a Duration");
		this.controls.lookahead.set(value);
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
		this.controls.stretch.set(value);
		this.#accept("stretch");
	}

	/**
	 * Interrupt playback, as on a user barge-in: re-anchor the clock and, in live mode, drop all audio
	 * already received, so the next utterance plays from its own first frame. Utterances that should all
	 * play need no reset between them. In DVR mode only the decoded audio is flushed, and history reads on.
	 */
	reset(): void {
		this.#player.reset();
	}

	/**
	 * Play from `timestamp`, a media time or a wall-clock one, in `mode="dvr"`; throws in live mode. A
	 * `timestamp` in a gap or before the oldest retained media plays from the next group, and one past the
	 * broadcast's max age plays from the {@link archive}. See `Player.seek`.
	 */
	seek(timestamp: Duration | Wall): void {
		if (!Duration.is(timestamp) && !Wall.is(timestamp))
			throw new TypeError(`seek expects a Duration or a Wall, got ${String(timestamp)}`);
		this.#player.seek(timestamp);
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
		// A parsed catalog can differ only in skipped entries, which Signal equality cannot see.
		this.#catalog.set(value, true);
	}

	/**
	 * The selected caption rendition ID, or `undefined` for off (the default). Captions are opt-in:
	 * assign a rendition ID from the keys of `text.out.available` to turn them on. See the `text` source for the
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
	 *
	 * @deprecated 0.23.0 replaces `.echo` broadcasts with `feedback` over `LISTEN`/`PUBLISH`.
	 */
	get echo(): string | undefined {
		return this.#echo.peek();
	}

	/** @deprecated 0.23.0 replaces `.echo` broadcasts with `feedback` over `LISTEN`/`PUBLISH`. */
	set echo(value: string | undefined) {
		this.#echo.set(parseEcho(value ?? null));
		this.#accept("echo");
	}

	/** Release the connection, decoders, and feedback for good; the element plays nothing afterward. */
	close(): void {
		this.#closed = true;
		this.signals.close();
	}
}

/** The attributes `<moq-sync>` observes. */
const SYNC_OBSERVED = ["delay", "cap"] as const;

// Parse a `<moq-sync>` delay: as `<moq-watch>`'s, except "instant", which a shared timeline can't honor.
function parseGroupDelay(value: string | null): TimelineDelay {
	if (value === null) return "auto";
	const trimmed = value.trim();
	if (trimmed === "auto") return trimmed;
	const parsed = parseDuration(trimmed);
	if (parsed !== undefined) return parsed;
	throw invalidAttribute("delay", value, '"auto" or a duration like "300ms"', "moq-sync");
}

// Parse the `cap` attribute: a duration above zero and at most 10 s, or the default when absent.
function parseCap(value: string | null): Duration {
	if (value === null) return DELAY_MAX;
	const parsed = parseDuration(value);
	if (parsed !== undefined) return checkCap(parsed, value);
	throw invalidAttribute("cap", value, CAP_EXPECTED, "moq-sync");
}

const CAP_EXPECTED = `a duration above zero and at most ${formatDuration(DELAY_MAX)}, like "5s"`;

// A cap past the longest delay a lone player holds would have members hold more than one could.
function checkCap(cap: Duration, value: unknown): Duration {
	if (cap.isZero() || cap.gt(DELAY_MAX)) throw invalidAttribute("cap", value, CAP_EXPECTED, "moq-sync");
	return cap;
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

const SYNC_STYLES = ":host { display: contents; }";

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
		/** The shared automatic or fixed delay. */
		delay: new Signal<TimelineDelay>("auto"),
		/** Maximum delay behind each member's fastest arrival. */
		cap: new Signal<Duration>(DELAY_MAX),
	};

	#timeline = this.#open();
	// Whether `close()` ended `#timeline`, which a later connect then replaces.
	#closed = false;

	/**
	 * The timeline every enclosed `<moq-watch>` joins: a fresh one once connected again after
	 * `close()`, so a script holding one re-reads it then.
	 */
	get timeline(): Timeline {
		return this.#timeline;
	}

	#open(): Timeline {
		return new Timeline({ delay: this.controls.delay, cap: this.controls.cap });
	}

	// Reflects the controls back to their attributes, whoever writes them, from the first connect on.
	#signals?: Effect;

	constructor() {
		super();
		// Its children render through a slot in its own shadow root, whose `:host` default any rule the
		// page sets on `<moq-sync>` beats, whatever its specificity or cascade layer.
		const shadow = this.attachShadow({ mode: "open" });
		shadow.appendChild(this.ownerDocument.createElement("slot"));
		// A slot whose assignment changes inside this group, its own or a component's rendered within
		// it, as a component rendering after its children connected: every `<moq-watch>` looks for its
		// group again (see `connectedWatches`).
		this.addEventListener("slotchange", relinkAll);
		shadow.addEventListener("slotchange", relinkAll);
		const sheet = stylesheet(this.ownerDocument, SYNC_STYLES);
		if (sheet) shadow.adoptedStyleSheets = [sheet];
	}

	/** Called by the browser when the element joins a document. */
	connectedCallback() {
		// Mounted again after `close()`, as a framework's cleanup and remount: a closed clock syncs no one.
		if (this.#closed) {
			this.#closed = false;
			this.#timeline = this.#open();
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
		this.#timeline.close();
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
	get delay(): TimelineDelay {
		return this.controls.delay.peek();
	}

	set delay(value: TimelineDelay) {
		if (!Duration.is(value) && typeof value !== "string")
			throw invalidAttribute("delay", value, '"auto" or a Duration', "moq-sync");
		this.controls.delay.set(parseGroupDelay(Duration.is(value) ? formatDuration(value) : value));
		// A valid value written as a property corrects a refused attribute too.
		this.#accept("delay", true);
	}

	/** The most a member may trail its own earliest arrival to stay in step (default and most: 10 s). */
	get cap(): Duration {
		return this.controls.cap.peek();
	}

	set cap(value: Duration) {
		if (!Duration.is(value)) throw invalidAttribute("cap", value, "a Duration", "moq-sync");
		this.controls.cap.set(checkCap(value, formatDuration(value)));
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
if (typeof customElements !== "undefined") {
	if (!customElements.get("moq-sync")) customElements.define("moq-sync", MoqSync);
	if (!customElements.get("moq-watch")) customElements.define("moq-watch", MoqWatch);
}

declare global {
	interface HTMLElementTagNameMap {
		"moq-sync": MoqSync;
		"moq-watch": MoqWatch;
	}
}
