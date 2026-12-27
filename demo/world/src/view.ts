/**
 * The viewer's UI: the canvas, its input listeners, and the latency panel.
 *
 * @module
 */

import * as Moq from "@moq/net";
import { residual } from "./latency.ts";
import style from "./style.css?inline";
import template from "./view.html?raw";
import type { World } from "./world.ts";

/**
 * Render into `root` the world `open` starts on the canvas, until the returned function is called.
 */
export function mount(
	root: ShadowRoot,
	connection: Moq.Connection,
	open: (canvas: HTMLCanvasElement) => World,
): () => void {
	root.innerHTML = `<style>${style}</style>${template}`;

	/** Required template nodes fail at startup instead of silently losing a control. */
	function required<T extends HTMLElement = HTMLElement>(id: string): T {
		const element = root.querySelector<T>(`#${id}`);
		if (!element) throw new Error(`Missing UI element: #${id}`);
		return element;
	}
	const show = (id: string, ms: number | null | undefined) => {
		required(id).textContent = ms == null ? "-" : `${ms.toFixed(1)} ms`;
	};

	const canvas = required<HTMLCanvasElement>("view");
	const world = open(canvas);
	const signals = new Moq.Signals.Effect();
	signals.cleanup(() => world.close());
	listen(signals, canvas, world);

	const status = required("status");
	signals.run((effect) => {
		status.textContent = world.status(effect);
	});

	const info = required("video-info");
	signals.run((effect) => {
		const video = effect.get(world.video);
		info.hidden = !video;
		if (!video) return;
		const parts = [`${video.width} × ${video.height}`, `${video.targetFps} fps target`];
		if (video.generatedFps != null) parts.push(`${video.generatedFps.toFixed(1)} fps generated`);
		info.textContent = parts.join(" · ");
	});

	const latency = required<HTMLOutputElement>("latency");
	signals.run((effect) => {
		const browserRttMs = effect.get(connection.probe)?.rtt?.asMillis();
		show("browser-rtt", browserRttMs);
		const sample = effect.get(world.sample);
		show("latency", sample?.totalMs);
		latency.dataset.sequence = String(sample?.sequence ?? "");
		show("frame-wait", sample?.producer?.waitMs);
		show("scene-time", sample?.producer?.sceneMs);
		show("encode-time", sample?.producer?.encodeMs);
		show("producer-rtt", sample?.producer?.producerRttMs);
		// The browser times every frame itself, even when nothing says which input it shows.
		const paint = sample ?? effect.get(world.paint);
		show("decode-time", paint?.decodeMs);
		show("render-time", paint?.renderMs);
		show("residual", sample && residual(sample, browserRttMs));
	});

	return () => signals.close();
}

function listen(signals: Moq.Signals.Effect, canvas: HTMLCanvasElement, { controls }: World): void {
	signals.event(canvas, "focus", () => controls.start());
	signals.event(canvas, "blur", () => controls.releaseAll());
	signals.event(canvas, "keydown", (event) => {
		// Leave the browser its shortcuts.
		if (event.ctrlKey || event.metaKey || event.altKey) return;
		if (controls.press(event.code, event.timeStamp)) event.preventDefault();
	});
	signals.event(canvas, "keyup", (event) => controls.release(event.code));
	signals.event(canvas, "pointerdown", (event) => {
		canvas.focus();
		canvas.setPointerCapture(event.pointerId);
		controls.start();
	});
	signals.event(canvas, "pointermove", (event) => {
		if (event.buttons !== 1 || !canvas.hasPointerCapture(event.pointerId)) return;
		controls.drag(event.movementX, event.movementY, event.timeStamp);
	});
}
