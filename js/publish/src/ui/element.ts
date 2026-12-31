/**
 * The `<moq-publish-ui>` custom element: capture controls wrapped around a `<moq-publish>`.
 *
 * Side-effectful: importing this registers the element.
 *
 * @module
 */

import { HTMLElement as BrowserHTMLElement, stylesheet } from "@moq/browser";
import * as DOM from "@moq/browser/ui/dom";
import { Duration } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import type MoqPublish from "../element.ts";
import { center } from "./components/center.ts";
import { controlBar } from "./components/control-bar.ts";
import { settingsPanel } from "./components/settings-panel.ts";
import type { Tab, UiState } from "./state.ts";
import styles from "./styles/index.css?inline";

/** Importable without a DOM. Keep the native base in declarations. @internal */
const HTMLElement = globalThis.HTMLElement ?? BrowserHTMLElement;

// How long the chrome lingers after the pointer stops moving while previewing.
const HIDE = Duration.millis(2800);

/** The `<moq-publish-ui>` element: capture controls around the `<moq-publish>` it wraps. */
export default class MoqPublishUi extends HTMLElement {
	#signals?: Effect;
	#root: ShadowRoot;
	#publish = new Signal<MoqPublish | undefined>(undefined);
	#observer: MutationObserver;

	constructor() {
		super();
		this.#root = this.attachShadow({ mode: "open" });

		this.#observer = new MutationObserver(() => this.#updatePublish());
	}

	/** Called by the browser when the element joins a document. */
	connectedCallback() {
		const sheet = stylesheet(this.ownerDocument, styles);
		if (sheet) this.#root.adoptedStyleSheets = [sheet];

		this.#updatePublish();
		this.#observer.observe(this, { childList: true });

		const signals = new Effect();
		this.#signals = signals;
		signals.run(this.#render.bind(this));
	}

	/** Called by the browser when the element leaves its document. */
	disconnectedCallback() {
		this.#observer.disconnect();
		this.#signals?.close();
		this.#signals = undefined;
	}

	#updatePublish() {
		const publish = this.querySelector("moq-publish") as MoqPublish | null;
		this.#publish.set(publish ?? undefined);
	}

	#render(effect: Effect) {
		const publish = effect.get(this.#publish);
		if (!publish) return;

		const state: UiState = {
			chrome: new Signal(true),
			panel: new Signal(false),
			tab: new Signal<Tab>("source"),
		};

		const player = DOM.create("div", { className: "player" });
		player.appendChild(DOM.create("slot"));

		const scrimTop = DOM.create("div", { className: "scrim scrim--top" });

		const chrome = DOM.create("div", { className: "chrome" });
		chrome.append(
			DOM.create("div", { className: "scrim scrim--bottom" }),
			controlBar(effect, publish, state, player),
		);

		const panel = settingsPanel(effect, publish, state);

		player.append(scrimTop, center(effect, publish), chrome, panel);
		DOM.render(effect, this.#root, player);

		this.#fitPreview(effect, publish, player, chrome);
		this.#wireChrome(effect, publish, state, player);
	}

	// Capture can be live without a preview, so size the box by the preview's own rendering, not by the
	// capture. With nothing shown, reserve the last shown aspect ratio (initially 16:9) instead of snapping.
	#fitPreview(effect: Effect, publish: MoqPublish, player: HTMLElement, chrome: HTMLElement) {
		let lastAspect = 16 / 9;
		const reserve = () => {
			player.style.aspectRatio = String(lastAspect);
			player.classList.add("player--empty");
		};

		// The page may stretch <moq-publish> or its preview to the box (`height: 100%`), so a size taken
		// while the box is reserved can be the reservation itself. Always measure without it.
		let preview: HTMLElement | null | undefined;
		const measure = () => {
			player.classList.remove("player--empty");
			player.style.aspectRatio = "";
			// Layout sizes, since an ancestor's transform changes without another resize.
			const { offsetWidth: width, offsetHeight: height } = publish;
			if (preview?.offsetWidth && preview.offsetHeight && width && height) lastAspect = width / height;
			else reserve();
		};
		const resize = new ResizeObserver(measure);
		// A preview narrower than the player keeps its size as the player's width changes. The chrome spans
		// that width, and unlike <moq-publish> its height never follows the reservation.
		resize.observe(chrome);

		// A lost canvas is replaced with a copy, so follow whichever preview <moq-publish> holds now.
		const attach = () => {
			const next = publish.querySelector<HTMLElement>("video, canvas");
			if (next === preview) return;
			if (preview) resize.unobserve(preview);
			preview = next;
			// A hidden preview may never report a size. A visible one does before the next paint.
			reserve();
			if (preview) resize.observe(preview);
		};
		const children = new MutationObserver(attach);
		children.observe(publish, { childList: true, subtree: true });
		effect.cleanup(() => {
			children.disconnect();
			resize.disconnect();
		});

		attach();
	}

	// Show the chrome on activity, auto-hide while previewing once the pointer
	// settles. Stays pinned while idle (no source) or with the panel open.
	#wireChrome(effect: Effect, publish: MoqPublish, state: UiState, player: HTMLElement) {
		// Bump on any pointer/focus activity to re-arm the auto-hide.
		const activity = new Signal(0);
		const bump = () => activity.update((n) => n + 1);
		effect.event(this, "pointermove", bump);
		effect.event(this, "pointerdown", bump);
		effect.event(this, "focusin", bump);

		const pinned = () => state.panel.peek() || publish.controls.source.peek() === undefined;

		// Reveal on activity and reschedule the hide timer. Reruns when pinned
		// state changes too, so leaving pinned re-arms the auto-hide.
		// effect.timer auto-clears on rerun.
		effect.run((e) => {
			const isPinned = e.get(state.panel) || e.get(publish.controls.source) === undefined;
			e.get(activity);
			state.chrome.set(true);
			if (isPinned) return;
			e.timer(() => state.chrome.set(false), HIDE);
		});

		effect.event(this, "pointerleave", () => {
			if (pinned()) return;
			state.chrome.set(false);
		});

		effect.run((e) => {
			player.classList.toggle("player--chrome", e.get(state.chrome));
		});
	}
}

if (typeof customElements !== "undefined" && !customElements.get("moq-publish-ui")) {
	customElements.define("moq-publish-ui", MoqPublishUi);
}

declare global {
	interface HTMLElementTagNameMap {
		"moq-publish-ui": MoqPublishUi;
	}
}
