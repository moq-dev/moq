import { Signal } from "@moq/signals";
import type { Options, WireRoutes } from "./announced";
import type { WireRoute } from "./hop";
import type * as Path from "./path";

/** A closeable announcement snapshot for tests and benchmarks. @internal */
export async function announcedView(
	origin: { wireRoutes(prefix?: Path.Valid, options?: Options): WireRoutes },
	prefix?: Path.Valid,
	options?: Options,
) {
	const stream = origin.wireRoutes(prefix, options);
	const value = new Signal<ReadonlyMap<Path.Valid, WireRoute>>(new Map());
	const done = (async () => {
		for await (const event of stream)
			value.update((previous) => {
				const next = new Map(previous);
				if (event.kind === "end" || event.kind === "offline") next.delete(event.prefix);
				else next.set(event.prefix, event.route);
				return next;
			});
	})();
	await new Promise<void>((resolve) => setImmediate(resolve));
	return {
		peek: () => value.peek(),
		subscribe: value.subscribe.bind(value),
		close: async () => {
			stream.close();
			await done;
		},
	};
}
