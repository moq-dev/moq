// Models use finite trees of plain data. Reject lossy JSON conversions: merging two
// different states can turn a reachable failure into an apparent proof.
function key(value: unknown): string {
	if (value === null || typeof value === "string" || typeof value === "boolean") return JSON.stringify(value);
	if (typeof value === "number" && Number.isFinite(value)) return Object.is(value, -0) ? "-0" : String(value);
	if (Array.isArray(value)) return `[${Array.from(value, key).join(",")}]`;
	if (typeof value === "object" && Object.getPrototypeOf(value) === Object.prototype) {
		return (
			"{" +
			Object.entries(value)
				.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
				.map(([k, v]) => `${JSON.stringify(k)}:${key(v)}`)
				.join(",") +
			"}"
		);
	}
	throw new TypeError("model state must be plain finite data");
}

type Node<S> = { state: S; action: string; parent?: Node<S> };

/** Exhaust a finite graph, checking even edges back to previously visited states. */
export function explore<S>(model: {
	initial: S[];
	next: (state: S) => Iterable<readonly [string, S]>;
	check: (state: S, previous?: S, action?: string) => void;
	terminal?: (state: S) => boolean;
}): number {
	const queue: Node<S>[] = [];
	const visited = new Set<string>();
	function fail(node: Node<S>, cause: unknown): never {
		const trace: string[] = [];
		for (let n: Node<S> | undefined = node; n; n = n.parent) trace.push(`${n.action} ${key(n.state)}`);
		throw new Error(`${String(cause)}\n${trace.reverse().join("\n")}`, { cause });
	}
	function visit(node: Node<S>) {
		try {
			model.check(node.state, node.parent?.state, node.action);
		} catch (error) {
			fail(node, error);
		}
		const id = key(node.state);
		if (visited.has(id)) return;
		visited.add(id);
		queue.push(node);
	}
	if (!model.initial.length) throw new Error("empty initial state set");
	for (const state of model.initial) visit({ state, action: "initial" });
	for (const node of queue) {
		let enabled = false;
		const terminal = model.terminal?.(node.state) ?? false;
		const edges = model.next(node.state)[Symbol.iterator]();
		for (;;) {
			let edge: IteratorResult<readonly [string, S]>;
			try {
				edge = edges.next();
			} catch (error) {
				fail(node, error);
			}
			if (edge.done) break;
			if (terminal) fail(node, "terminal state has successors");
			enabled = true;
			const [action, state] = edge.value;
			visit({ action, state, parent: node });
		}
		if (!terminal && !enabled) fail(node, "deadlock");
	}
	return visited.size;
}
