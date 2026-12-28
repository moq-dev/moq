import * as DOM from "@moq/browser/ui/dom";
import type { Effect } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import {
	captions as captionsIcon,
	close,
	gauge,
	icon,
	settings as settingsIcon,
	speed as speedIcon,
	stats as statsIcon,
	video as videoIcon,
} from "../icons.ts";
import type { Tab, UiState } from "../state.ts";
import { statsTab } from "../stats.ts";
import { captionsTab } from "./captions.ts";
import { latencyTab } from "./latency.ts";
import { qualityTab } from "./quality.ts";
import { speedTab } from "./speed.ts";

const TABS: { id: Tab; label: string; svg: string }[] = [
	{ id: "quality", label: "Quality", svg: videoIcon },
	{ id: "captions", label: "Captions", svg: captionsIcon },
	{ id: "latency", label: "Latency", svg: gauge },
	{ id: "speed", label: "Speed", svg: speedIcon },
	{ id: "stats", label: "Stats", svg: statsIcon },
];

/** The slide-in settings sheet: tab strip + the active tab's content. */
export function settingsPanel(parent: Effect, watch: MoqWatch, state: UiState): HTMLElement {
	const panel = DOM.create("div", { className: "panel" });
	panel.setAttribute("role", "dialog");
	panel.setAttribute("aria-label", "Player settings");

	// Header.
	const header = DOM.create("div", { className: "panel-head" });
	const titleWrap = DOM.create("div", { className: "panel-head-title flex-align-center" });
	titleWrap.append(icon(settingsIcon), DOM.create("span", {}, "Settings"));
	const closeBtn = DOM.create("button", { className: "control flex-center", type: "button" });
	closeBtn.title = "Close";
	closeBtn.setAttribute("aria-label", "Close settings");
	closeBtn.appendChild(icon(close));
	parent.event(closeBtn, "click", () => state.panel.set(false));
	header.append(titleWrap, closeBtn);

	// Tab strip (ARIA tablist). IDs are scoped to this shadow root.
	const PANEL_ID = "panel-body";
	const strip = DOM.create("div", { className: "panel-tabs" });
	strip.setAttribute("role", "tablist");
	const tabButtons = TABS.map((tab) => {
		const btn = DOM.create("button", { className: "panel-tab", type: "button", id: `tab-${tab.id}` });
		btn.setAttribute("role", "tab");
		btn.setAttribute("aria-controls", PANEL_ID);
		btn.append(icon(tab.svg), DOM.create("span", {}, tab.label));
		parent.event(btn, "click", () => state.tab.set(tab.id));
		strip.appendChild(btn);
		return { tab, btn };
	});

	// Body: mount only the active tab while the panel is open so hidden tabs
	// stop polling and animating.
	const body = DOM.create("div", { className: "panel-body", id: PANEL_ID });
	body.setAttribute("role", "tabpanel");

	// Only DVR playback has a speed.
	parent.run((effect) => {
		const dvr = effect.get(watch.controls.mode) === "dvr";
		for (const { tab, btn } of tabButtons) if (tab.id === "speed") btn.style.display = dvr ? "" : "none";
		if (!dvr && effect.get(state.tab) === "speed") state.tab.set("quality");
	});
	parent.run((effect) => {
		const active = effect.get(state.tab);
		body.setAttribute("aria-labelledby", `tab-${active}`);
		for (const { tab, btn } of tabButtons) {
			const selected = tab.id === active;
			btn.classList.toggle("panel-tab--active", selected);
			btn.setAttribute("aria-selected", String(selected));
			btn.tabIndex = selected ? 0 : -1;
		}
	});
	parent.run((effect) => {
		const open = effect.get(state.panel);
		if (!open) return;
		const tab = effect.get(state.tab);
		const content =
			tab === "quality"
				? qualityTab(effect, watch)
				: tab === "captions"
					? captionsTab(effect, watch)
					: tab === "latency"
						? latencyTab(effect, watch)
						: tab === "speed"
							? speedTab(effect, watch)
							: statsTab(effect, watch);
		DOM.render(effect, body, content);
	});

	panel.append(header, strip, body);

	parent.run((effect) => {
		const open = effect.get(state.panel);
		panel.classList.toggle("panel--open", open);
		panel.setAttribute("aria-hidden", String(!open));
	});

	return panel;
}
