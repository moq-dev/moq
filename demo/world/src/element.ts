/**
 * The `<moq-world>` custom element: plays an interactive world model from a relay and steers it.
 *
 * Side-effectful: importing this registers the element.
 *
 * @module
 */

import * as Moq from "@moq/net";
import { mount } from "./view.ts";
import { World } from "./world.ts";

/** The attributes the element observes. */
const OBSERVED = ["url", "broadcast", "viewer-prefix", "single-viewer"] as const;
type Observed = (typeof OBSERVED)[number];

const DEFAULT_BROADCAST = Moq.Path.from("world.hang");
const DEFAULT_VIEWER_PREFIX = Moq.Path.from("viewer/world");

// Closes the connection of an element collected while still open. The held value
// must not reach the element, or the registry would keep it alive.
const cleanup = new FinalizationRegistry<Moq.Connection>((connection) => connection.close());

/**
 * `<moq-world>` web component: renders the world and its latency in a Shadow DOM.
 *
 * Attributes:
 *   - `url` - MoQ relay URL
 *   - `broadcast` - Path of the world's broadcast (default: "world.hang")
 *   - `viewer-prefix` - Path prefix for viewer broadcasts (default: "viewer/world")
 *   - `single-viewer` - Nobody else steers this world, so without a `frame-timing` track the latency
 *     may come from the sequence drawn into the picture. Off by default.
 *
 * While a viewer gives input, it publishes a control broadcast at `{viewer-prefix}/{id}`.
 */
export default class MoqWorld extends HTMLElement {
	/** The attributes the browser reports changes to. */
	static observedAttributes: typeof OBSERVED = OBSERVED;

	/** The relay connection, open while the element is in a document and its paths are valid. */
	readonly connection: Moq.Connection;

	readonly #enabled = new Moq.Signals.Signal(false);
	readonly #broadcast = new Moq.Signals.Signal<Moq.Path.Valid>(DEFAULT_BROADCAST);
	readonly #viewerPrefix = new Moq.Signals.Signal<Moq.Path.Valid>(DEFAULT_VIEWER_PREFIX);
	readonly #singleViewer = new Moq.Signals.Signal(false);
	// The path attributes holding an invalid path, which idle the element until each is fixed.
	readonly #refused = new Set<Observed>();
	#connected = false;
	#dispose?: () => void;

	constructor() {
		super();
		this.connection = new Moq.Connection({ enabled: this.#enabled });
		cleanup.register(this, this.connection);
	}

	/** Called by the browser when the element joins a document. */
	connectedCallback() {
		this.#connected = true;
		this.#update();

		// Render into a Shadow DOM, reusing the existing one on reconnect.
		const shadow = this.shadowRoot ?? this.attachShadow({ mode: "open" });
		this.#dispose = mount(shadow, this.connection, (canvas) => {
			return new World({
				connection: this.connection,
				broadcast: this.#broadcast,
				viewerPrefix: this.#viewerPrefix,
				singleViewer: this.#singleViewer,
				canvas,
			});
		});
	}

	/** Called by the browser when the element leaves its document. */
	disconnectedCallback() {
		this.#connected = false;
		// Before the connection, so the control broadcast ends rather than being cut off.
		this.#dispose?.();
		this.#dispose = undefined;
		this.#update();
	}

	/** Called by the browser when an observed attribute changes. */
	attributeChangedCallback(name: Observed, _oldValue: string | null, newValue: string | null) {
		if (name === "url") {
			this.url = newValue ?? undefined;
		} else if (name === "single-viewer") {
			this.#singleViewer.set(newValue !== null);
		} else {
			const [path, fallback] =
				name === "broadcast"
					? [this.#broadcast, DEFAULT_BROADCAST]
					: [this.#viewerPrefix, DEFAULT_VIEWER_PREFIX];
			this.#refused.add(name);
			try {
				path.set(newValue === null ? fallback : Moq.Path.from(newValue));
				this.#refused.delete(name);
			} finally {
				this.#update();
			}
		}
	}

	#update() {
		this.#enabled.set(this.#connected && this.#refused.size === 0);
	}

	/** The relay URL, mirrored by the `url` attribute. */
	get url(): URL | undefined {
		return this.connection.url.peek();
	}

	set url(value: string | URL | undefined) {
		this.connection.url.set(value ? new URL(value) : undefined);
	}
}

customElements.define("moq-world", MoqWorld);

declare global {
	interface HTMLElementTagNameMap {
		"moq-world": MoqWorld;
	}
}
