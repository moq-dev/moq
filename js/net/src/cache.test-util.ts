// A bun test preload: each test's cache pools stop sweeping when it ends. A pool sweeps for as long as a
// track holds something that may expire, closed or not, so a test that leaves one behind would
// otherwise have its sweep read the clock of whichever test runs next.
import { afterEach } from "bun:test";
import { type Entry, Pool, type Track } from "./cache.ts";

const registered = new Set<Track<Entry>>();

const register = Pool.prototype.register;
Pool.prototype.register = function (track) {
	registered.add(track);
	register.call(this, track);
};

afterEach(() => {
	for (const track of registered) track.pool.unregister(track);
	registered.clear();
});
