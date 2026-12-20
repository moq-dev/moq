import { expect } from "bun:test";
import type { Message, State } from "./render.ts";

// Load the real processor with only the browser registration boundary replaced. Each identity
// gets its own port, and the globals are restored before any other test can use them.
class Processor {
	readonly sent: State[] = [];
	readonly port = {
		onmessage: null as ((event: MessageEvent<Message>) => void) | null,
		postMessage: (state: State) => this.sent.push(state),
	};
}
interface Renderer extends Processor {
	process(inputs: Float32Array[][], outputs: Float32Array[][], parameters: Record<string, Float32Array>): boolean;
}
/** The registered processor, driven one quantum at a time. */
export let Render: new () => Renderer;
const globals = ["AudioWorkletProcessor", "registerProcessor"] as const;
const previous = globals.map((name) => Object.getOwnPropertyDescriptor(globalThis, name));
try {
	Object.defineProperties(globalThis, {
		AudioWorkletProcessor: { configurable: true, value: Processor },
		registerProcessor: {
			configurable: true,
			value: (name: string, processor: new () => Renderer) => {
				expect(name).toBe("render");
				Render = processor;
			},
		},
	});
	await import("./render-worklet.ts");
} finally {
	for (const [i, name] of globals.entries()) {
		const descriptor = previous[i];
		if (descriptor) Object.defineProperty(globalThis, name, descriptor);
		else Reflect.deleteProperty(globalThis, name);
	}
}
