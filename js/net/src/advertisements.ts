import { coveringPrefixes } from "./internal.ts";
import * as Path from "./path.ts";
import { Sorted } from "./util/sorted.ts";
import type { Advertised, Advertisements } from "./wire.ts";

/** The latest change per path, shared by any number of independently paced senders. */
export class RouteTable extends Map<Path.Valid, readonly Advertised[]> {
	#last = new Map<Path.Valid, number>();
	readonly edits = new Sorted<number, { revision: number; path: Path.Valid }>(
		(edit) => edit.revision,
		(a, b) => a - b,
	);
	revision = 0;
	base = 0;

	write(path: Path.Valid, row: readonly Advertised[] | undefined) {
		if (row) this.set(path, row);
		else if (!this.delete(path)) return;
		const last = this.#last.get(path);
		if (last !== undefined) this.edits.delete(last);
		this.#last.set(path, ++this.revision);
		this.edits.insert({ revision: this.revision, path });
		// Bound withdrawn names even if a writer stalls indefinitely. A reader that
		// missed a discarded change will take a new snapshot on its next read.
		while (this.edits.size > 2 * this.size + 1) {
			const oldest = this.edits.first();
			if (!oldest) throw new Error("missing advertisement change");
			this.#last.delete(oldest.path);
			this.edits.delete(oldest.revision);
			this.base = oldest.revision;
		}
	}
}

/** Read synchronously before awaiting a write. Undefined means reconcile the whole view. */
export class RouteCursor {
	#table?: ReadonlyMap<Path.Valid, unknown>;
	#revision = 0;

	read(table: ReadonlyMap<Path.Valid, unknown> | undefined): Set<Path.Valid> | undefined {
		const previous = this.#table;
		this.#table = table;
		if (!(table instanceof RouteTable)) return table === previous ? new Set() : undefined;
		const from = this.#revision;
		this.#revision = table.revision;
		if (previous !== table || from < table.base) return undefined;
		const paths = new Set<Path.Valid>();
		for (const edit of table.edits.from(from + 1)) paths.add(edit.path);
		return paths;
	}

	/** A grant, token or prefix change can affect the entire view. */
	reset() {
		this.#table = undefined;
	}
}

/** Index the descendants of each prefix for incremental claim and grant updates. */
export class PathIndex {
	#below = new Map<Path.Valid, Set<Path.Valid>>();

	set(path: Path.Valid, present: boolean) {
		for (const prefix of coveringPrefixes(path)) {
			const paths = this.#below.get(prefix);
			if (present) {
				if (paths) paths.add(path);
				else this.#below.set(prefix, new Set([path]));
			} else {
				paths?.delete(path);
				if (!paths?.size) this.#below.delete(prefix);
			}
		}
	}

	*overlap(path: Path.Valid) {
		for (const prefix of coveringPrefixes(path)) {
			if (prefix !== path && this.#below.get(prefix)?.has(prefix)) yield prefix;
		}
		yield* this.#below.get(path) ?? [];
	}
}

/** Only the rows needed to re-rank the touched suffixes. All ancestors compete at the empty suffix. */
export function affected(table: Advertisements, prefix: Path.Valid, paths: Iterable<Path.Valid>) {
	const rows = new Map<Path.Valid, readonly Advertised[]>();
	const suffixes = new Set<Path.Valid>();
	for (const path of paths) {
		if (Path.hasPrefix(path, prefix)) {
			if (suffixes.has(Path.empty())) continue;
			suffixes.add(Path.empty());
			for (const ancestor of coveringPrefixes(prefix)) {
				const row = table.get(ancestor);
				if (row) rows.set(ancestor, row);
			}
		} else {
			const suffix = Path.stripPrefix(prefix, path);
			if (suffix === null) continue;
			suffixes.add(suffix);
			const row = table.get(path);
			if (row) rows.set(path, row);
		}
	}
	return { rows, suffixes };
}
