import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Effect, Signal } from "@moq/signals";
import type { PlayerQuality } from "../quality.ts";
import { statsTab } from "./stats.ts";

class Node {
	readonly children: Node[] = [];
	readonly style: Record<string, unknown> = {};
	readonly dataset: Record<string, string> = {};
	readonly classList = { add: (...names: string[]) => (this.className += ` ${names.join(" ")}`) };
	className = "";
	textContent = "";
	width = 0;
	height = 0;

	readonly tagName: string;

	constructor(tagName: string) {
		this.tagName = tagName;
	}

	append(...children: Node[]): void {
		this.children.push(...children);
	}

	appendChild(child: Node): Node {
		this.children.push(child);
		return child;
	}

	setAttribute(): void {}

	getBoundingClientRect(): { width: number; height: number } {
		return { width: 100, height: 20 };
	}

	getContext(): Record<string, unknown> | null {
		if (this.tagName !== "canvas") return null;
		const gradient = { addColorStop() {} };
		return {
			fillStyle: "#ffffff",
			setTransform() {},
			clearRect() {},
			beginPath() {},
			moveTo() {},
			lineTo() {},
			createLinearGradient: () => gradient,
			save() {},
			closePath() {},
			fill() {},
			restore() {},
			stroke() {},
		};
	}
}

type Tree = { children: ArrayLike<Tree> & Iterable<Tree>; className: string; textContent: string };

function findValues(root: Tree): Map<string, string> {
	const values = new Map<string, string>();
	const text = (node: Tree): string => node.textContent || [...node.children].map(text).join("");
	for (const child of root.children) {
		if (child.className === "stat-line" && child.children.length >= 2) {
			values.set(text(child.children[0]), text(child.children[1]));
		}
		for (const [key, value] of findValues(child)) values.set(key, value);
	}
	return values;
}

// `toString` is a legal rendition ID that an evidence record inherits.
test.each(["video", "toString"])(
	"Stats renders quality health for a rendition named %s, catalog resolution, evidence and blocked audio",
	async (rendition) => {
		const globals = stubGlobals({
			document: {
				createElement: (tag: string) => new Node(tag),
				createTextNode: (text: string) => Object.assign(new Node("text"), { textContent: text }),
			},
			window: { devicePixelRatio: 1 },
		});
		const effect = new Effect();
		const quality = new Signal<PlayerQuality>({
			delayMs: 400,
			video: {
				rendition,
				codec: "vp8",
				bufferedMs: 0,
				frames: 1,
				bytes: 1,
				late: 0,
				errors: 0,
				stalls: 0,
				stalledMs: 0,
			},
			audio: {
				rendition,
				codec: "opus",
				bufferedMs: 0,
				frames: 1,
				bytes: 1,
				late: 0,
				errors: 0,
				stalls: 0,
				stalledMs: 0,
				underruns: 2,
				skips: 0,
				trimmedMs: 0,
				acceleratedMs: 0,
			},
			verdict: "unhealthy",
			evidence: { transport: [], renditions: {} },
		});
		const watch: Parameters<typeof statsTab>[1] = Object.assign(Object.create(null), {
			out: { quality },
			video: {
				source: {
					out: { catalog: new Signal({ renditions: { video: {} }, display: { width: 1920, height: 1080 } }) },
				},
			},
			audio: {
				source: { out: { catalog: new Signal({ renditions: { audio: {} } }) } },
				out: { blocked: new Signal(true), stalled: new Signal(false) },
			},
			controls: { paused: new Signal(false), audio: { muted: new Signal(false) } },
		});
		try {
			const root = statsTab(effect, watch);
			await yieldNow();
			const values = findValues(root);
			expect(values.get("Resolution")).toBe("1920×1080");
			expect(values.get("Rendition health")).toBe("unknown");
			expect(values.get("Rendition evidence")).toBe("-");
			expect(values.get("Viewer health")).toBe("unhealthy");
			expect(values.get("Transport evidence")).toBe("-");
			expect(values.get("Underruns")).toBe("2 (blocked)");
		} finally {
			effect.close();
			globals[Symbol.dispose]();
		}
	},
);
