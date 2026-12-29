import * as DOM from "@moq/browser/ui/dom";
import type { Effect } from "@moq/signals";
import type MoqPublish from "../../element.ts";
import type { SourceType } from "../../element.ts";
import { camera, cameraOff, file, icon, screen } from "../icons.ts";

const OPTIONS: { id: SourceType; label: string; svg: string }[] = [
	{ id: "camera", label: "Camera", svg: camera },
	{ id: "screen", label: "Screen", svg: screen },
	{ id: "file", label: "File", svg: file },
];

/** Sources available when the picker opens. */
export function sourceOptions() {
	const canShare = typeof navigator !== "undefined" && typeof navigator.mediaDevices?.getDisplayMedia === "function";
	return OPTIONS.filter((option) => option.id !== "screen" || canShare);
}

function pick(publish: MoqPublish, source: SourceType) {
	publish.source = source;
	publish.visible = "always";
	// Screen capture rarely wants the microphone; the others do.
	publish.muted = source === "screen";
}

function sourcePicker(parent: Effect, publish: MoqPublish): HTMLElement {
	const picker = DOM.create("div", { className: "picker" });
	// Not `out.error`, which also reports failures that say nothing about the camera.
	const error = parent.get(publish.startupError);
	const title = error?.name === "NotFoundError" ? "No camera found" : "Camera unavailable";
	picker.appendChild(
		DOM.create(
			"div",
			{ className: "picker-title", role: error ? "alert" : undefined },
			error ? title : "Choose a source to go live",
		),
	);

	const options = DOM.create("div", { className: "picker-options" });
	for (const opt of sourceOptions()) {
		const button = DOM.create("button", { className: "picker-option", type: "button" });
		button.append(icon(opt.svg), DOM.create("span", {}, opt.label));
		parent.event(button, "click", () => pick(publish, opt.id));
		options.appendChild(button);
	}
	picker.appendChild(options);
	return picker;
}

function placeholder(): HTMLElement {
	const el = DOM.create("div", { className: "placeholder" });
	el.append(icon(cameraOff), DOM.create("span", {}, "Video off"));
	return el;
}

/** Center overlay: source picker when idle, "video off" notice when hidden. */
export function center(parent: Effect, publish: MoqPublish): HTMLElement {
	const container = DOM.create("div", { className: "center" });

	parent.run((effect) => {
		const source = effect.get(publish.controls.source);
		const hidden = effect.get(publish.controls.video.visible) === "never";

		if (source === undefined) {
			DOM.render(effect, container, sourcePicker(effect, publish));
		} else if (hidden) {
			DOM.render(effect, container, placeholder());
		}
	});

	return container;
}
