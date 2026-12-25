import { expect, test } from "bun:test";
import { explore } from "../../common/bfs.ts";
import { afterDial, target } from "../../net/src/connection/goaway.ts";
import { RefusedRedirect } from "../../net/src/error.ts";
import { status } from "./flow.ts";

type Relay = 1 | 2;
type State = {
	up: number;
	on: Relay | null;
	pin: Relay | null;
	loop: "serving" | "migrating" | "waiting" | "dialing" | "stopped";
	path: boolean;
	heard: boolean;
	handle: boolean;
	playing: boolean;
};
const initial: State = {
	up: 3,
	on: 1,
	pin: null,
	loop: "serving",
	path: true,
	heard: true,
	handle: true,
	playing: true,
};
const lost = { handle: false, playing: false };
const leave = { ...lost, on: null, heard: false };
const endpoint = (r: Relay) => new URL(`https://relay${r}.example.org`);

function* next(s: State): Generator<[string, State]> {
	if (s.loop === "serving" && s.on) {
		const up = s.up & ~s.on;
		const other = s.on === 1 ? 2 : 1;
		const current = endpoint(s.on);
		const uri = endpoint(other).href;
		expect(target("same-host", "", current, false)).toBeUndefined();
		yield ["GOAWAY restart", { ...s, up, loop: "migrating", pin: s.pin }];
		expect(target("follow", uri, current, false)?.href).toBe(uri);
		yield ["GOAWAY redirect", { ...s, up, loop: "migrating", pin: other }];
		expect(() => target("same-host", uri, current, false)).toThrow(RefusedRedirect);
		yield ["GOAWAY refused", { ...s, ...leave, up, loop: "stopped" }];
	}
	if (s.loop === "migrating") yield ["handover ends", { ...s, ...leave, loop: "dialing" }];
	if (s.loop === "waiting") yield ["backoff ends", { ...s, loop: "dialing" }];
	const targets = s.pin ? s.pin & s.up : s.up;
	for (const r of [1, 2] as const) {
		if (s.up & r) {
			const crash = s.on === r && s.loop === "serving" ? { ...leave, loop: "waiting" as const } : {};
			yield [`crash ${r}`, { ...s, ...crash, up: s.up & ~r }];
		} else if (r !== s.on) yield [`recover ${r}`, { ...s, up: s.up | r }];
		if ((s.loop === "migrating" || s.loop === "dialing") && targets & r)
			yield [`replacement ${r}`, { ...s, on: r, loop: "serving" }];
	}
	if (s.loop === "dialing" && !targets) {
		const action = afterDial(true, !!s.pin, new Error("dial failed"));
		yield [
			"dial fails",
			{ ...s, loop: action === "stop" ? "stopped" : "waiting", pin: action === "fallback" ? null : s.pin },
		];
	}
	if (s.on && !s.heard) yield ["initial", { ...s, heard: true, handle: s.path }];
	if (s.handle) yield [s.playing ? "reroute" : "frames", { ...s, playing: !s.playing }];
	if (s.path) yield ["path lost", { ...s, ...lost, path: false }];
	else yield ["path back", { ...s, path: true, handle: s.heard && !!s.on }];
}

test("two relays, drain, crash, redirect fallback and route changes", () => {
	let refused = false;
	explore({
		initial: [initial],
		next,
		check(s, prev, action) {
			const shown = status(s.handle ? "live" : "absent", !s.on || !s.heard, false, false);
			if (shown === "offline" && s.path && s.up) throw new Error("OfflineOnlyWhenUnreachable");
			if (prev?.loop === "dialing" && s.loop === "waiting" && s.pin) throw new Error("RedialsALiveRelay");
			if (s.loop === "stopped") {
				// The known exception to KeepsReconnecting is a policy refusal.
				if (prev?.loop !== "stopped" && action !== "GOAWAY refused") throw new Error("KeepsReconnecting");
				if (!s.on && s.up) refused = true;
			}
			if (s.playing && !s.handle) throw new Error("playing without a handle");
			if (prev?.loop === "migrating" && s.loop === "serving" && s.playing !== prev.playing)
				throw new Error("handover interrupted media");
		},
	});
	expect(refused).toBe(true);
});
