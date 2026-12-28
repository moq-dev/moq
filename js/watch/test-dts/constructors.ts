import type * as Moq from "@moq/net";
import { Signal } from "@moq/signals";
import { Broadcast, type BroadcastReader, Player } from "../dist/index.js";

declare const connection: Moq.Connection;
declare const origin: Moq.Origin.Reader;
declare const consumer: Moq.Broadcast.Consumer;
declare const Reader: typeof BroadcastReader;

// One source: a connection, an origin, or a broadcast the caller holds. Each may be undefined for now.
new Player({ connection });
new Player({ connection: new Signal<Moq.Connection | undefined>(undefined) });
new Player({ origin, viewers: connection.viewers });
new Player({ broadcast: consumer, viewers: connection.viewers });
new Player({ origin: undefined });
new Broadcast({ connection });
new Broadcast({ origin });
new Broadcast({ broadcast: consumer });

// @ts-expect-error A player reads from somewhere.
new Player({});
// @ts-expect-error A connection supplies its own origin.
new Player({ connection, origin });
// @ts-expect-error A connection supplies its own viewers.
new Player({ connection, viewers: connection.viewers });
// @ts-expect-error A held broadcast is already resolved.
new Player({ broadcast: consumer, name: "live" as Moq.Path.Valid });
// @ts-expect-error A held broadcast is already resolved.
new Broadcast({ broadcast: consumer, follow: false });
// @ts-expect-error A setting takes a value or a writable Signal.
new Player({ connection, paused: connection.enabled as Moq.Signals.Getter<boolean> });
// @ts-expect-error Only a Broadcast is opened by its caller.
new Reader();
