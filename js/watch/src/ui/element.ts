/**
 * The `<moq-watch-ui>` custom element: playback controls wrapped around a `<moq-watch>`.
 *
 * Side-effectful: importing this registers the element.
 *
 * @module
 */

import { Duration } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import * as DOM from "@moq/ui/dom";
import type MoqWatch from "../element.ts";
import { bufferingIndicator } from "./components/buffering-indicator.ts";
import { centerPlay } from "./components/center-play.ts";
import { controlBar } from "./components/control-bar.ts";
import { hiddenIndicator } from "./components/hidden-indicator.ts";
import { offlineIndicator } from "./components/offline-indicator.ts";
import { refusedIndicator } from "./components/refused-indicator.ts";
import { settingsPanel } from "./components/settings-panel.ts";
import { unsupportedIndicator } from "./components/unsupported-indicator.ts";
import { observeIndicators } from "./indicators.ts";
import type { Tab, UiState } from "./state.ts";
import styles from "./styles/index.css?inline";

// How long the chrome lingers after the pointer stops moving (while playing).
const HIDE = Duration.millis(2800);

// Whether `el` is the element the browser has actually put fullscreen. Unlike
// `document.fullscreenElement`, this is not retargeted to the shadow host. `matches` throws on a
// pseudo-class the engine can't parse, so each is tried separately.
function matchesFullscreen(el: HTMLElement): boolean {
	for (const selector of [":fullscreen", ":-webkit-full-screen"]) {
		try {
			if (el.matches(selector)) return true;
		} catch {
			// Unsupported selector on this engine.
		}
	}
	return false;
}

/** The `<moq-watch-ui>` element: playback controls around the `<moq-watch>` it wraps. */
export default class MoqWatchUi extends HTMLElement {
	#signals?: Effect;
	#root: ShadowRoot;
	#watch = new Signal<MoqWatch | undefined>(undefined);
	#observer: MutationObserver;

	constructor() {
		super();
		this.#root = this.attachShadow({ mode: "open" });

		const style = document.createElement("style");
		style.textContent = styles;
		this.#root.appendChild(style);

		this.#observer = new MutationObserver(() => this.#updateWatch());
	}

	/** Called by the browser when the element joins a document. */
	connectedCallback() {
		this.#updateWatch();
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

	#updateWatch() {
		const watch = this.querySelector("moq-watch") as MoqWatch | null;
		this.#watch.set(watch ?? undefined);
	}

	#render(effect: Effect) {
		const watch = effect.get(this.#watch);
		if (!watch) return;

		const state: UiState = {
			indicators: observeIndicators(effect, watch, watch.connection, watch.controls),
			chrome: new Signal(true),
			panel: new Signal(false),
			tab: new Signal<Tab>("quality"),
		};

		const player = DOM.create("div", { className: "player" });

		// The slotted <moq-watch> (canvas/video) sits at the base of the stack.
		player.appendChild(DOM.create("slot"));

		// Center affordances: play prompt + buffering spinner + offline / refused / unsupported / hidden notices.
		const center = DOM.create("div", { className: "center" });
		center.append(
			centerPlay(effect, watch),
			bufferingIndicator(effect, state.indicators),
			offlineIndicator(effect, state.indicators),
			refusedIndicator(effect, state.indicators),
			unsupportedIndicator(effect, state.indicators),
			hiddenIndicator(effect, watch),
		);

		// Top scrim keeps the bottom bar legible and hosts ambient gradient.
		const scrimTop = DOM.create("div", { className: "scrim scrim--top" });

		// Bottom chrome: gradient scrim + the control bar.
		const chrome = DOM.create("div", { className: "chrome" });
		chrome.append(
			DOM.create("div", { className: "scrim scrim--bottom" }),
			controlBar(effect, watch, state, player),
		);

		const panel = settingsPanel(effect, watch, state);

		player.append(scrimTop, center, chrome, panel);
		DOM.render(effect, this.#root, player);

		this.#fitMedia(effect, watch, player);
		this.#wireChrome(effect, watch, state, player, chrome, panel);
	}

	#fullscreen(player: HTMLElement): boolean {
		const doc = document as Document & { webkitFullscreenElement?: Element | null };
		// Firefox reports shadow fullscreen on the shadow root.
		const root = this.#root as ShadowRoot & { fullscreenElement?: Element | null };
		return (
			root.fullscreenElement === player ||
			document.fullscreenElement === player ||
			doc.webkitFullscreenElement === player ||
			// Safari exposes neither: `document.fullscreenElement` is retargeted to the shadow host, and
			// `ShadowRoot.fullscreenElement` is absent. `:fullscreen` still matches the real fullscreen
			// element inside the shadow tree. `matches` throws on a pseudo-class the engine can't parse.
			matchesFullscreen(player) ||
			player.classList.contains("player--pseudo-fullscreen")
		);
	}

	#fitMedia(effect: Effect, watch: MoqWatch, player: HTMLElement) {
		const apply = () => {
			const media = watch.querySelector("canvas, video") as HTMLElement | null;
			if (!media) return;
			const fullscreen = this.#fullscreen(player);

			watch.style.width = "100%";
			watch.style.height = fullscreen ? "100%" : "";

			media.style.width = "100%";
			media.style.height = fullscreen ? "100%" : "auto";
			media.style.maxWidth = "100%";
			media.style.maxHeight = "100%";
			media.style.objectFit = "contain";
		};

		const observer = new MutationObserver(apply);
		observer.observe(watch, { childList: true, subtree: true });

		const playerObserver = new MutationObserver(apply);
		playerObserver.observe(player, { attributes: true, attributeFilter: ["class"] });

		effect.cleanup(() => observer.disconnect());
		effect.cleanup(() => playerObserver.disconnect());

		effect.event(document, "fullscreenchange", apply);
		effect.event(document, "webkitfullscreenchange", apply);
		effect.event(this.#root, "fullscreenchange", apply);
		apply();
	}

	// Show the chrome on activity, auto-hide while playing once the pointer
	// settles. Stays pinned while paused or when the settings panel is open.
	#wireChrome(
		effect: Effect,
		watch: MoqWatch,
		state: UiState,
		player: HTMLElement,
		chrome: HTMLElement,
		panel: HTMLElement,
	) {
		// Mobile devices don't support hover, so the controls remain visible in non-fullscreen mode.
		// In fullscreen mode, tap the video to toggle the controls.
		const touchUi = window.matchMedia("(pointer: coarse)").matches || window.matchMedia("(hover: none)").matches;
		if (touchUi) {
			this.#wireTouchChrome(effect, state, player, chrome, panel);
			return;
		}

		// Bump on any pointer/focus activity to re-arm the auto-hide.
		const activity = new Signal(0);
		const bump = () => activity.update((n) => n + 1);
		effect.event(this, "pointermove", bump);
		effect.event(this, "pointerdown", bump);
		effect.event(this, "focusin", bump);

		const pinned = () => watch.controls.paused.peek() || state.panel.peek();

		// Reveal on activity and reschedule the hide timer. Reruns when pinned
		// state changes too, so leaving pinned (e.g. closing settings while
		// playing) re-arms the auto-hide. effect.timer auto-clears on rerun.
		effect.run((e) => {
			const isPinned = e.get(watch.controls.paused) || e.get(state.panel);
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

	#wireTouchChrome(effect: Effect, state: UiState, player: HTMLElement, chrome: HTMLElement, panel: HTMLElement) {
		state.chrome.set(true);

		const interactive = (event: Event) =>
			event.composedPath().some((target) => target === chrome || target === panel);

		effect.event(player, "pointerdown", (event) => {
			if (interactive(event)) return;
			if (this.#fullscreen(player)) {
				state.chrome.update((shown) => !shown);
			} else {
				state.chrome.set(true);
			}
		});

		const showChrome = () => state.chrome.set(true);
		effect.event(document, "fullscreenchange", showChrome);
		effect.event(document, "webkitfullscreenchange", showChrome);
		effect.event(this.#root, "fullscreenchange", showChrome);

		effect.run((e) => {
			player.classList.toggle("player--chrome", e.get(state.chrome));
		});
	}
}

customElements.define("moq-watch-ui", MoqWatchUi);

declare global {
	interface HTMLElementTagNameMap {
		"moq-watch-ui": MoqWatchUi;
	}
}
