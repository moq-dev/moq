/**
 * The `<moq-publish>` custom element: a broadcast publisher driven by HTML attributes.
 *
 * Side-effectful: importing this registers the element.
 *
 * @module
 */
import { HTMLElement as BrowserHTMLElement, Enabled, stylesheet } from "@moq/browser";
import * as Moq from "@moq/net";
import { Derived, Effect, type Getter, readonlys, Signal } from "@moq/signals";
import * as Announce from "./announce.ts";
import * as Audio from "./audio/index.ts";
import { Broadcast } from "./broadcast.ts";
import * as Preview from "./preview.ts";
import * as Source from "./source/index.ts";
import { clearSourceState } from "./source-state.ts";
import * as Video from "./video/index.ts";
import { normalizeSource } from "./video/types.ts";

/** Importable without a DOM. Keep the native base in declarations. @internal */
const HTMLElement = globalThis.HTMLElement ?? BrowserHTMLElement;

function invalidAttribute(name: string, value: unknown, expected: string): Error {
	return new Error(`moq-publish: invalid ${name}="${value}", expected ${expected}`);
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

/** The attributes the element observes. */
const OBSERVED = [
	"url",
	"versions",
	"name",
	"muted",
	"visible",
	// Replaced by `visible="never"`, observed only to refuse it: ignoring it would publish video.
	// TODO: delete after 0.22.
	"invisible",
	"source",
	"preview",
	"backend",
	"announce",
	"stats",
	"echo-path",
	"idle",
] as const;

/** The built-in capture sources selectable via the `source` attribute. */
export type SourceType = "camera" | "microphone" | "screen" | "file";

/**
 * When to announce the broadcast. Nobody can see or subscribe to it until it is announced.
 *
 * `source` waits until media is actually being captured. A camera source waits for every enabled track, so a refused microphone
 * cannot advertise a partial broadcast. `source` also waits until every captured track's config
 * resolves or fails, so a subscriber's first catalog lists every rendition. Defaults to `source`.
 * To keep a broadcast out of discovery, give it a hidden name with a `.`-prefixed path segment
 * instead; it is still subscribable by name.
 */
export type AnnounceMode = "source";

/**
 * Whether to publish video: `always` (the default) or `never`. Shares `<moq-watch visible>`'s
 * keywords; a publisher has no viewport to measure, so it takes no CSS length.
 */
export type Visible = "always" | "never";

/**
 * What a muted or hidden (idle) track does with its capture.
 *
 * `hold` keeps the device open, so resuming is instant but the browser's capture indicator stays lit.
 * `release` closes it, so the indicator goes dark and resuming reopens it; the track reads as disabled
 * in the catalog until it has. A screen share or file stops only once both tracks are off. Defaults to `hold`.
 */
export type IdleMode = "hold" | "release";

/** Parse a boolean attribute, matching `<moq-watch>` and refusing invalid spellings. */
function parseBoolean(name: string, value: string | null): boolean {
	if (value === null) return false;
	const normalized = value.trim().toLowerCase();
	if (normalized === "" || normalized === name || normalized === "true" || normalized === "1") return true;
	if (normalized === "false" || normalized === "0") return false;
	throw invalidAttribute(name, value, '"" (present), "true", "false", "1", or "0"');
}

function parseSource(value: string | null): SourceType | undefined {
	if (value === null) return undefined;
	if (value === "camera" || value === "microphone" || value === "screen" || value === "file") return value;
	throw invalidAttribute("source", value, '"camera", "microphone", "screen", or "file"');
}

function parseAnnounce(value: string | null): AnnounceMode {
	if (value === null) return "source";
	if (value === "source") return value;
	throw invalidAttribute("announce", value, '"source"');
}

function parseVisible(value: string | null): Visible {
	if (value === null) return "always";
	const trimmed = value.trim();
	if (trimmed === "always" || trimmed === "never") return trimmed;
	throw invalidAttribute("visible", value, '"always" or "never"');
}

function parseIdle(value: string | null): IdleMode {
	if (value === null) return "hold";
	if (value === "hold" || value === "release") return value;
	throw invalidAttribute("idle", value, '"hold" or "release"');
}

function parsePreview(value: string | null): Preview.Mode {
	if (value === null) return "source";
	if (value === "source" || value === "none") return value;
	throw invalidAttribute("preview", value, '"source" or "none"');
}

// Parse the `echo-path` attribute: a path relative to the broadcast, or undefined when absent.
function parseEchoPath(value: string | null): Moq.Path.Relative | undefined {
	return value === null ? undefined : Moq.Path.normalizeRelative(value);
}

function parseBackend(value: string | null): Preview.Backend {
	if (value === null) return "auto";
	const trimmed = value.trim();
	if (trimmed === "auto" || trimmed === "webgpu" || trimmed === "2d") return trimmed;
	throw invalidAttribute("backend", value, '"auto", "webgpu", or "2d"');
}

/** The `<moq-publish>` element: captures a source and publishes it as a broadcast. */
export default class MoqPublish extends HTMLElement {
	/** The attributes the browser reports changes to. */
	static observedAttributes: typeof OBSERVED = OBSERVED;

	/**
	 * The mutable user controls, nested by role as `<moq-watch>`'s are. As the top of the tree, this
	 * element owns the writable Signals and wires read-only views into the pipeline. The UI and the
	 * attribute/property accessors read and write these directly (e.g. effect.get(el.controls.source)).
	 */
	readonly controls = {
		/** The input to publish: a camera, microphone, screen, file, or undefined for none. */
		source: new Signal<SourceType | File | undefined>(undefined),
		/** When to advertise the broadcast: once a source is live. */
		announce: new Signal<AnnounceMode>("source"),
		/** Whether to publish a stats track named in the catalog. */
		stats: new Signal(false),
		/**
		 * Where viewers may publish feedback, relative to the broadcast, or undefined to solicit none.
		 *
		 * @deprecated 0.23.0 replaces `.echo` broadcasts with `feedbackPath` over `LISTEN`/`PUBLISH`.
		 */
		echoPath: new Signal<Moq.Path.Relative | undefined>(undefined),
		/** Whether a muted or hidden track keeps its capture open. */
		idle: new Signal<IdleMode>("hold"),
		/** Video controls. */
		video: {
			/** Whether to publish video. See {@link Visible}. */
			visible: new Signal<Visible>("always"),
			/** Whether to preview the captured video. */
			preview: new Signal<Preview.Mode>("source"),
			/** Which graphics API draws a <canvas> preview. */
			backend: new Signal<Preview.Backend>("auto"),
		},
		/** Audio controls. */
		audio: {
			/** Whether to send no audio, keeping the rendition and its subscribers. */
			muted: new Signal(false),
		},
	};

	// The element's own connection, shared with every other element on the page pointing at the same URL.
	readonly #internal: Moq.Connection;
	// A page-owned connection lent via `connection`, which suspends the internal one.
	readonly #borrowed = new Signal<Moq.Connection | undefined>(undefined);
	/** Read-only signals from the element. */
	readonly out: {
		/** The connection in use, including any connection lent by the page. */
		readonly connection: Getter<Moq.Connection>;
		/**
		 * Why capture or publishing failed: the selected source's error, then the broadcast's first failed
		 * rendition. A camera that fails before going live is deselected, and its error stays until the next
		 * selection. A refused permission is the user's choice rather than an error, reported by the
		 * source's `out.state`, and `connection` reports its own `error`.
		 */
		readonly error: Getter<Error | undefined>;
	};
	#capture: Video.Capture;
	/** The broadcast being published. */
	readonly broadcast: Broadcast;

	/**
	 * The single video encoder, tuned via `video.config`. For multiple renditions (e.g. simulcast), drop
	 * the element and register your own encoders on a Broadcast via the JS API.
	 */
	readonly video: Video.Encoder;
	/** The single audio encoder, tuned via `audio.config` (`codec`, `join`) and its `volume`. */
	readonly audio: Audio.Encoder;

	// The selected input sources: the Camera/Screen, Microphone/Screen, and File holders driving capture.
	// Read by the UI (device pickers) and written by #runSource.
	readonly #sources = {
		/** The camera or screen supplying video. */
		video: new Signal<Source.Camera | Source.Screen | undefined>(undefined),
		/** The microphone or screen supplying audio. */
		audio: new Signal<Source.Microphone | Source.Screen | undefined>(undefined),
		/** The file supplying media. */
		file: new Signal<Source.File | undefined>(undefined),
	};
	/** The selected input sources driving capture, read-only. */
	readonly sources = readonlys(this.#sources);

	/** The failure that deselected the camera, shown in the source picker until the next selection. @internal */
	readonly startupError = new Signal<Error | undefined>(undefined);

	// The captured media tracks, written by #runSource. Fed to the video and audio captures, so
	// consumers read them back via `video.capture` / `audio.capture` rather than here.
	#videoSource = new Signal<Video.Source | undefined>(undefined);
	#audioSource = new Signal<Audio.Source | undefined>(undefined);

	// The broadcast name, wired into the broadcast's `name` input.
	#name = new Signal<Moq.Path.Valid>(Moq.Path.empty());

	// Whether to flip the video horizontally on playback. No attribute yet.
	#flip = new Signal(false);
	// The camera's screen orientation, which the capture turns into a rotation for landscape frames.
	#orientation = new Signal(0);

	// The preview element, either a <video> (raw source via srcObject) or a <canvas> (rendered frames).
	#preview = new Signal<HTMLVideoElement | HTMLCanvasElement | undefined>(undefined);

	// Whether each track publishes: connected and allowed by `muted` and `visible`. Video encodes only
	// while it does; muted audio stays served and sends nothing, so an unmute with its capture held needs
	// no catalog update.
	#videoEnabled = new Signal(false);
	#audioEnabled = new Signal(false);

	// Whether to capture each track: connected, and with `idle="release"` also allowed by `muted`
	// and `visible`. A screen share or file carries both tracks, so it captures while either does.
	#videoCapture = new Signal(false);
	#audioCapture = new Signal(false);
	#eitherCapture = new Signal(false);

	// The document the element is connected to, if any.
	#root = new Signal<Document | ShadowRoot | undefined>(undefined);
	// The attributes holding a refused value, which suspend the element until corrected.
	#invalid = new Signal<ReadonlySet<string>>(new Set());
	// Whether to connect and capture: `#update` gates it on the element's state, and the page may turn it off.
	#gate = new Enabled();
	// Whether to connect and capture, whichever connection is active.
	#enabled = this.#gate.live;

	// Whether to advertise the broadcast, driven by the `announce` mode.
	#announcing = new Signal(false);

	/**
	 * Use this effect for subscriptions that should survive removing and reattaching the element.
	 * The connection and media handles keep their identity across mounts. When discarding the
	 * element permanently, call {@link close} to release its resources.
	 */
	readonly signals = new Effect();
	#unmount?: () => void;
	#closed = false;
	// Each mirrored attribute's value as the property currently formats it.
	#mirrors = new Map<(typeof OBSERVED)[number], () => string | undefined>();

	constructor() {
		super();

		this.#internal = new Moq.Connection({
			enabled: this.#gate,
		});
		// Only the internal connection: a lent one belongs to the page.
		this.signals.cleanup(() => this.#internal.close());
		this.signals.cleanup(() => this.#gate.close());

		const active = new Derived([this.#borrowed], (borrowed) => borrowed ?? this.#internal);
		this.out = {
			connection: active,
			error: this.signals.computed((effect) => {
				const startup = effect.get(this.startupError);
				if (startup) return startup;
				const holders = [
					effect.get(this.#sources.video),
					effect.get(this.#sources.audio),
					effect.get(this.#sources.file),
				];
				for (const holder of holders) {
					const error = holder && effect.get(holder.out.error);
					if (error) return error;
				}
				return effect.get(this.broadcast.out.error);
			}),
		};

		this.signals.run((effect) => {
			const enabled = effect.get(this.#enabled);
			this.#videoEnabled.set(enabled && effect.get(this.controls.video.visible) === "always");
			this.#audioEnabled.set(enabled && !effect.get(this.controls.audio.muted));
		});

		this.signals.run((effect) => {
			const enabled = effect.get(this.#enabled);
			const hold = effect.get(this.controls.idle) === "hold";
			const video = enabled && (hold || effect.get(this.controls.video.visible) === "always");
			const audio = enabled && (hold || !effect.get(this.controls.audio.muted));
			this.#videoCapture.set(video);
			this.#audioCapture.set(audio);
			this.#eitherCapture.set(video || audio);
		});

		this.#capture = new Video.Capture({ source: this.#videoSource, orientation: this.#orientation });
		this.signals.cleanup(() => this.#capture.close());

		// Reached as `audio.capture` rather than a field of its own, so audio and video read alike.
		const audioCapture = new Audio.Capture({
			source: this.#audioSource,
			enabled: this.#audioCapture,
		});
		this.signals.cleanup(() => audioCapture.close());

		this.broadcast = new Broadcast({
			connection: active,
			enabled: this.#enabled,
			announce: this.#announcing,
			name: this.#name,
			display: this.#capture.out.display,
			flip: this.#flip,
			rotation: this.#capture.out.rotation,
			stats: this.controls.stats,
			echoPath: this.controls.echoPath,
		});
		this.signals.cleanup(() => this.broadcast.close());

		this.video = new Video.Encoder("video", {
			broadcast: this.broadcast,
			capture: this.#capture,
			enabled: this.#videoEnabled,
		});
		this.signals.cleanup(() => this.video.close());

		this.audio = new Audio.Encoder("audio", {
			broadcast: this.broadcast,
			enabled: this.#enabled,
			muted: this.controls.audio.muted,
			capture: audioCapture,
		});
		this.signals.cleanup(() => this.audio.close());

		// A swapped connection reaches a different audience, so drop audio captured for the previous
		// one. Not on an origin change alone: a re-enabled connection may get a new origin, same audience.
		let connected = active.peek();
		this.signals.run((effect) => {
			const connection = effect.get(active);
			if (connection === connected) return;
			connected = connection;
			this.audio.discard();
		});

		Announce.run(this.signals, this.#announcing, {
			mode: this.controls.announce,
			camera: this.signals.computed((effect) => {
				const video = effect.get(this.sources.video);
				return video instanceof Source.Camera ? effect.get(video.out.state) : undefined;
			}),
			onStartupError: (error) => {
				if (this.source !== "camera") return;
				this.startupError.set(error);
				// Changing selection closes both devices, including any pending microphone request.
				this.source = undefined;
			},
			source: this.signals.computed((effect) =>
				effect.get(this.#enabled) ? effect.get(this.controls.source) : undefined,
			),
			video: { enabled: this.#videoEnabled, source: this.#videoSource, settled: this.video.settled },
			audio: { enabled: this.#audioEnabled, source: this.#audioSource, settled: this.audio.settled },
		});
		this.signals.run(this.#runSource.bind(this));

		this.signals.cleanup(() => this.#mirrors.clear());
		this.#mirror("url", this.#internal.url, (value) => value?.toString());
		this.#mirror("versions", this.#internal.versions, (value) => value?.join(","));
		this.#mirror("name", this.#name, (value) => value.toString());
		this.#mirror("muted", this.controls.audio.muted, (value) => (value ? "" : undefined));
		this.#mirror("visible", this.controls.video.visible, (value) => value);
		this.#mirror("source", this.controls.source, (value) => (value instanceof File ? "file" : value));
		this.#mirror("preview", this.controls.video.preview, (value) => value);
		this.#mirror("backend", this.controls.video.backend, (value) => value);
		this.#mirror("announce", this.controls.announce, (value) => value);
		this.#mirror("stats", this.controls.stats, (value) => (value ? "" : undefined));
		this.#mirror("echo-path", this.controls.echoPath, (value) => value);
		this.#mirror("idle", this.controls.idle, (value) => value);
	}

	#mount(scope: Effect) {
		for (const name of this.#mirrors.keys()) this.#reconcile(name);

		// Watch to see if the preview element is added or removed.
		const setPreview = () => {
			this.#preview.set(this.querySelector<HTMLVideoElement | HTMLCanvasElement>("video, canvas") ?? undefined);
		};
		const observer = new MutationObserver(setPreview);
		observer.observe(this, { childList: true, subtree: true });
		scope.cleanup(() => observer.disconnect());
		setPreview();
		scope.cleanup(() => this.#preview.set(undefined));

		scope.run((effect) => {
			const preview = effect.get(this.#preview);
			if (!preview) return;
			// A <canvas> draws captured frames. A <video> shows the source via srcObject.
			if (preview instanceof HTMLCanvasElement) {
				// Own only the empty-state rule, leaving the page's inline and stylesheet display intact.
				const hidden = "moq-publish-preview-hidden";
				effect.cleanup(() => {
					preview.classList.remove(hidden);
				});
				effect.run((inner) => {
					const root = inner.get(this.#root);
					if (!root) return;
					// CSSOM styles need no inline-style permission. Reattach in the current root on reconnect.
					const sheet = stylesheet(this.ownerDocument, `canvas.${hidden} { display: none !important; }`);
					if (sheet) root.adoptedStyleSheets = [...root.adoptedStyleSheets, sheet];
					inner.cleanup(() => {
						if (!sheet) return;
						const adopted = [...root.adoptedStyleSheets];
						const index = adopted.indexOf(sheet);
						if (index < 0) return;
						adopted.splice(index, 1);
						root.adoptedStyleSheets = adopted;
					});
				});
				effect.run((inner) => {
					const source = inner.get(this.#videoEnabled) ? inner.get(this.#videoSource) : undefined;
					const display = inner.get(this.#capture.out.display);
					preview.classList.toggle(
						hidden,
						!source || !display || inner.get(this.controls.video.preview) === "none",
					);
				});

				// Keep the renderer while hidden, but release it when the publisher disconnects.
				effect.run((active) => {
					if (!active.get(this.#enabled)) return;
					const renderer = new Preview.Renderer({
						canvas: preview,
						frames: this.#capture.out.frames,
						display: this.#capture.out.display,
						flip: this.#flip,
						rotation: this.#capture.out.rotation,
						mode: this.controls.video.preview,
						enabled: this.#videoEnabled,
						backend: this.controls.video.backend,
					});
					active.cleanup(() => renderer.close());

					// A canvas that lost its GPU never hands out another context, so swap in a fresh copy.
					// The observer above picks it up and this effect builds a renderer for it.
					active.run((inner) => {
						if (inner.get(renderer.out.error)?.name === "InvalidStateError")
							preview.replaceWith(preview.cloneNode());
					});
				});
				return;
			}

			preview.style.display = "none";
			if (!effect.get(this.#enabled)) return;
			effect.cleanup(() => {
				preview.style.display = "none";
			});

			// preview="none" disables the preview entirely.
			if (effect.get(this.controls.video.preview) === "none") {
				preview.style.display = "none";
				return;
			}

			// A hidden camera may stay open, so blank the preview to match what viewers get.
			const source = effect.get(this.#videoEnabled) ? effect.get(this.#videoSource) : undefined;
			if (!source) {
				preview.style.display = "none";
				return;
			}

			// srcObject only takes a MediaStream, so a source that hands us frames directly (a
			// decoded file, an image) has nothing to show here. A <canvas> renders those.
			if ("frames" in source) {
				preview.style.display = "none";
				console.warn("moq-publish: this source needs a <canvas> preview; a <video> can't show it.");
				return;
			}

			// Keep the pre-metadata placeholder out of the UI's retained aspect ratio.
			let ready = false;
			const resize = () => {
				if (ready || preview.videoWidth === 0) return;
				// Later media resizes must preserve the page's display choice.
				ready = true;
				preview.style.display = "block";
			};
			effect.event(preview, "loadedmetadata", resize);
			effect.event(preview, "resize", resize);
			preview.srcObject = new MediaStream([normalizeSource(source).track]);

			effect.cleanup(() => {
				preview.srcObject = null;
			});
		});
	}

	/** Called by the browser when the element joins a document. */
	connectedCallback() {
		// A closed element has nothing left to mount.
		if (this.#closed) return;
		this.#unmount = this.signals.run((scope) => this.#mount(scope));
		this.#root.set(this.getRootNode() as Document | ShadowRoot);
		this.#update();
	}

	/** Called by the browser when the element leaves its document. */
	disconnectedCallback() {
		this.#unmount?.();
		this.#unmount = undefined;
		this.#root.set(undefined);
		this.#update();
	}

	/** Called by the browser when an observed attribute changes. */
	attributeChangedCallback(name: (typeof OBSERVED)[number], oldValue: string | null, newValue: string | null) {
		if (oldValue === newValue) return;
		// Our own reflection, or a value the property already holds. Reflecting drains the element's
		// queued callbacks (such as other attributes during upgrade), so this compares values rather
		// than skipping every callback while a reflection runs.
		const current = this.#mirrors.get(name);
		if (current && (current() ?? null) === newValue) {
			this.#accept(name);
			return;
		}
		try {
			if (name === "url") this.url = parseUrl(newValue);
			else if (name === "versions") this.versions = parseVersions(newValue);
			else if (name === "name") this.name = newValue ?? "";
			else if (name === "source") this.source = parseSource(newValue);
			else if (name === "announce") this.announce = parseAnnounce(newValue);
			else if (name === "muted") this.muted = parseBoolean(name, newValue);
			else if (name === "visible") this.visible = parseVisible(newValue);
			else if (name === "invisible" && newValue !== null)
				throw new Error('moq-publish: `invisible` was replaced by `visible="never"`');
			else if (name === "invisible") this.#accept("invisible");
			else if (name === "preview") this.preview = parsePreview(newValue);
			else if (name === "backend") this.backend = parseBackend(newValue);
			else if (name === "stats") this.stats = parseBoolean(name, newValue);
			else if (name === "echo-path") this.echoPath = parseEchoPath(newValue);
			else if (name === "idle") this.idle = parseIdle(newValue);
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

	#accept(name: (typeof OBSERVED)[number]) {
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

	#reconcile(name: (typeof OBSERVED)[number]) {
		const current = this.#mirrors.get(name);
		if (current) this.#reflect(name, current());
	}

	#update() {
		this.#gate.run(this.#root.peek() !== undefined && this.#invalid.peek().size === 0);
	}

	#mirror<T>(name: (typeof OBSERVED)[number], signal: Getter<T>, format: (value: T) => string | undefined) {
		// Subscribe only to changes. Writing defaults here would mutate a custom element during construction.
		this.#mirrors.set(name, () => format(signal.peek()));
		this.signals.cleanup(signal.subscribe(() => this.#reconcile(name)));
	}

	#reflect(name: (typeof OBSERVED)[number], value: string | undefined) {
		if (this.#invalid.peek().has(name)) return;
		if (value === undefined) this.removeAttribute(name);
		else if (this.getAttribute(name) !== value) this.setAttribute(name, value);
	}

	#runSource(effect: Effect) {
		const source = effect.get(this.controls.source);

		// Every selection owns the complete source state. Explicitly clear every inactive slot so a
		// switch cannot leave a holder or captured track from the previous selection observable.
		clearSourceState(effect, {
			holders: this.#sources,
			video: this.#videoSource,
			audio: this.#audioSource,
		});
		effect.set(this.#orientation, 0, 0);

		// Sources stay alive while disconnected so device and file selections survive a reconnect;
		// the connection gate releases their capture and device discovery. `muted` and `visible`
		// release a device only with `idle="release"`.
		if (!source) return;
		this.startupError.set(undefined);

		if (source === "camera") {
			const video = new Source.Camera({ enabled: this.#videoCapture, device: { enabled: this.#enabled } });
			const audio = new Source.Microphone({ enabled: this.#audioCapture, device: { enabled: this.#enabled } });

			effect.set(this.#sources.video, video);
			effect.set(this.#sources.audio, audio);
			effect.run((nested) => {
				nested.set(this.#videoSource, nested.get(video.out.source)?.video);
				nested.set(this.#audioSource, nested.get(audio.out.source)?.audio);
				nested.set(this.#orientation, nested.get(video.out.orientation), 0);
			});

			effect.cleanup(() => {
				video.close();
				audio.close();
			});

			return;
		}

		if (source === "microphone") {
			const audio = new Source.Microphone({ enabled: this.#audioCapture, device: { enabled: this.#enabled } });

			effect.set(this.#sources.audio, audio);
			effect.run((nested) => {
				nested.set(this.#audioSource, nested.get(audio.out.source)?.audio);
			});

			effect.cleanup(() => {
				audio.close();
			});

			return;
		}

		if (source === "screen") {
			const screen = new Source.Screen({
				enabled: this.#eitherCapture,
			});

			effect.run((nested) => {
				const media = nested.get(screen.out.source);
				nested.set(this.#videoSource, media?.video);
				nested.set(this.#audioSource, media?.audio);
			});

			effect.set(this.#sources.video, screen);
			effect.set(this.#sources.audio, screen);

			effect.cleanup(() => {
				screen.close();
			});

			return;
		}

		if (source === "file" || source instanceof File) {
			const fileSource = new Source.File({
				// If a File is provided, use it directly.
				file: source instanceof File ? source : undefined,
				enabled: this.#eitherCapture,
			});

			// Otherwise prompt the user to pick one. The selection click is still the
			// active user gesture (effects run a microtask later, which preserves it).
			if (!(source instanceof File)) {
				fileSource.prompt();
			}

			effect.set(this.#sources.file, fileSource);

			effect.run((nested) => {
				const media = nested.get(fileSource.out.source);
				nested.set(this.#videoSource, media?.video);
				nested.set(this.#audioSource, media?.audio);
			});

			effect.cleanup(() => {
				fileSource.close();
			});

			return;
		}

		const exhaustive: never = source;
		throw new Error(`Invalid source: ${exhaustive}`);
	}

	/**
	 * The relay connection: the element's own, shared with every other element on the page pointing
	 * at the same URL, or a page-owned one assigned here. The broadcast publishes into its `origin`,
	 * so a `<moq-watch>` on the same connection resolves it locally with no round trip.
	 *
	 * Assigning a connection suspends the element's own and publishes over the assigned one, which
	 * the element never dials, configures, or closes; assigning undefined resumes the element's own.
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

	/** What to capture: a built-in source, a file, or nothing. Mirrored by the `source` attribute. */
	get source(): SourceType | File | undefined {
		return this.controls.source.peek();
	}

	set source(value: SourceType | File | undefined) {
		this.controls.source.set(value instanceof File ? value : parseSource(value ?? null));
		this.#accept("source");
	}

	/**
	 * Whether audio is muted, mirrored by the `muted` attribute. Muting sends nothing while keeping the
	 * rendition live, so unmuting reaches every listener at once; `idle` decides whether the
	 * microphone stays open.
	 */
	get muted(): boolean {
		return this.controls.audio.muted.peek();
	}

	set muted(value: boolean) {
		this.controls.audio.muted.set(value);
		this.#accept("muted");
	}

	/**
	 * Whether to publish video, mirrored by the `visible` attribute. `never` stops encoding and the
	 * preview; `idle` decides whether the camera stays open. See {@link Visible}.
	 */
	get visible(): Visible {
		return this.controls.video.visible.peek();
	}

	set visible(value: Visible) {
		this.controls.video.visible.set(parseVisible(value));
		this.#accept("visible");
	}

	/** @internal Replaced by {@link visible}; throws so a plain-JS caller can't publish video by mistake. TODO: delete after 0.22. */
	set invisible(value: unknown) {
		// Fail closed: hide the video the caller asked to hide before reporting the rename.
		if (value) this.visible = "never";
		throw new Error('moq-publish: `invisible` was replaced by `visible = "never"`');
	}

	/** What a muted or hidden track does with its capture, mirrored by the `idle` attribute. */
	get idle(): IdleMode {
		return this.controls.idle.peek();
	}

	set idle(value: IdleMode) {
		this.controls.idle.set(parseIdle(value));
		this.#accept("idle");
	}

	/** Whether to preview the captured video, mirrored by the `preview` attribute. */
	get preview(): Preview.Mode {
		return this.controls.video.preview.peek();
	}

	set preview(value: Preview.Mode) {
		this.controls.video.preview.set(parsePreview(value));
		this.#accept("preview");
	}

	/** Which graphics API draws a <canvas> preview, mirrored by the `backend` attribute. */
	get backend(): Preview.Backend {
		return this.controls.video.backend.peek();
	}

	set backend(value: Preview.Backend) {
		this.controls.video.backend.set(parseBackend(value));
		this.#accept("backend");
	}

	/** When to announce the broadcast, mirrored by the `announce` attribute. */
	get announce(): AnnounceMode {
		return this.controls.announce.peek();
	}

	set announce(value: AnnounceMode) {
		this.controls.announce.set(parseAnnounce(value));
		this.#accept("announce");
	}

	/**
	 * Whether to publish a stats track, mirrored by the `stats` attribute. The catalog names it in its
	 * `stats` section, and it reports what each rendition has sent, PROBE RTT, and available transport
	 * counters, about once a second while someone subscribes.
	 */
	get stats(): boolean {
		return this.controls.stats.peek();
	}

	set stats(value: boolean) {
		this.controls.stats.set(value);
		this.#accept("stats");
	}

	/**
	 * Where viewers may publish feedback, relative to the broadcast as a rendition reference is (from
	 * `room/live`, `viewers` is `room/viewers`), mirrored by the `echo-path` attribute. Sets the
	 * catalog's `echo` section, so a `<moq-watch echo>` publishes its feedback there. Undefined solicits none.
	 *
	 * @deprecated 0.23.0 replaces `.echo` broadcasts with `feedbackPath` over `LISTEN`/`PUBLISH` (attribute `feedback-path`).
	 */
	get echoPath(): Moq.Path.Relative | undefined {
		return this.controls.echoPath.peek();
	}

	/** @deprecated 0.23.0 replaces `.echo` broadcasts with `feedbackPath` over `LISTEN`/`PUBLISH` (attribute `feedback-path`). */
	set echoPath(value: string | undefined) {
		this.controls.echoPath.set(parseEchoPath(value ?? null));
		this.#accept("echo-path");
	}

	/** Release the connection, capture, and broadcast for good; the element publishes nothing afterward. */
	close(): void {
		this.#closed = true;
		this.signals.close();
	}
}

if (typeof customElements !== "undefined" && !customElements.get("moq-publish")) {
	customElements.define("moq-publish", MoqPublish);
}

declare global {
	interface HTMLElementTagNameMap {
		"moq-publish": MoqPublish;
	}
}
