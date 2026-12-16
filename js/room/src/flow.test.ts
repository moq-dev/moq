import { expect, test } from "bun:test";
import { Duration, Instant } from "@moq/clock";
import { explore } from "../../common/bfs.ts";
import { aliases, expired, primary, publishScreen, reconcile } from "./flow.ts";

// Keep the publisher and announcement stream independent. A leave can still be
// in transit when the same identity returns, or when the connection disappears.
type State = {
	joined: boolean;
	sharing: boolean;
	connected: boolean;
	published: number;
	seen: number;
	remotes: number;
	local: number;
};
test("room membership, two participants with camera and screen, and delayed announcements", () => {
	explore<State>({
		initial: [{ joined: false, sharing: false, connected: true, published: 0, seen: 0, remotes: 0, local: 0 }],
		*next(s) {
			yield ["join/leave", { ...s, joined: !s.joined }];
			yield ["share/stop", { ...s, sharing: !s.sharing }];
			yield ["disconnect/reconnect", { ...s, connected: !s.connected, seen: 0, remotes: 0 }];
			function update(seen: number, local: number) {
				let remotes = s.remotes;
				for (const id of [1, 2]) {
					const slots = id === 1 ? 3 : 12;
					const action = reconcile(!!(seen & slots), local === id, !!(remotes & id));
					if (action === "create") remotes |= id;
					if (action === "remove") remotes &= ~id;
				}
				return { ...s, seen, remotes, local };
			}
			for (const local of [0, 1, 2]) if (s.local !== local) yield [`identity ${local}`, update(s.seen, local)];
			for (const slot of [1, 2, 4, 8]) {
				yield [`start/end ${slot}`, { ...s, published: s.published ^ slot }];
				if (s.connected && (s.published ^ s.seen) & slot)
					yield [`see start/end ${slot}`, update(s.seen ^ slot, s.local)];
			}
		},
		check(s) {
			if (publishScreen(s.joined, () => s.sharing) !== (s.joined && s.sharing))
				throw new Error("LeavingStopsPublishing");
			if (!s.connected && (s.remotes || s.seen)) throw new Error("disconnect leaked subscriptions");
			const expected = (s.seen & 3 ? 1 : 0) | (s.seen & 12 ? 2 : 0);
			if (s.remotes !== (expected & ~s.local)) throw new Error("ghost or missing remote");
		},
	});
});

test("camera metadata takes priority and each chat window expires independently", () => {
	type Member = { name: string; messages: number };
	type View = { camera: Member | null; screen: Member | null };
	const empty = { camera: null, screen: null };
	const start = Instant.ZERO;
	explore<View>({
		initial: [empty],
		*next(s) {
			yield ["drop", empty];
			for (const kind of ["camera", "screen"] as const) {
				const m = s[kind];
				yield [`start/restart ${kind}`, { ...s, [kind]: { name: "", messages: 0 } }];
				if (!m) continue;
				yield [`end ${kind}`, { ...s, [kind]: null }];
				yield [`metadata ${kind}`, { ...s, [kind]: { ...m, name: kind } }];
				if (m.messages < 2) yield [`chat ${kind}`, { ...s, [kind]: { ...m, messages: m.messages + 1 } }];
				const times = Array.from({ length: m.messages }, (_, i) => start.saturatingAdd(Duration.millis(i)));
				yield [`expire ${kind}`, { ...s, [kind]: { ...m, messages: m.messages - expired(times, start) } }];
			}
		},
		check(s, prev, action) {
			const selected = primary(s.camera ?? undefined, () => s.screen ?? undefined);
			expect(selected).toBe(s.camera ?? s.screen ?? undefined);
			for (const kind of ["camera", "screen"] as const) {
				if (action === `expire ${kind}`)
					expect(s[kind]?.messages).toBe(Math.max(0, (prev?.[kind]?.messages ?? 0) - 1));
			}
		},
	});
});

test("WatchingLiveAliases keeps the first path until that exact alias is withdrawn", () => {
	const paths = ["camera", "camera.hang", "screen", "screen.hang"] as const;
	type State = { published: number; connected: boolean; camera: string[]; screen: string[] };
	explore<State>({
		initial: [{ published: 0, connected: true, camera: [], screen: [] }],
		*next(s) {
			yield ["disconnect/reconnect", { ...s, connected: !s.connected, camera: [], screen: [] }];
			for (const [i, path] of paths.entries()) {
				const bit = 1 << i;
				yield [`start/end ${path}`, { ...s, published: s.published ^ bit }];
				const kind = path.startsWith("camera") ? "camera" : "screen";
				const present = !!(s.published & bit);
				if (!s.connected || s[kind].includes(path) === present) continue;
				yield [`announce ${path}`, { ...s, [kind]: aliases(s[kind], path, present) }];
			}
		},
		check(s, previous, action) {
			for (const kind of ["camera", "screen"] as const) {
				const before = previous?.[kind] ?? [];
				const watching = s[kind][0];
				if (!s.connected) {
					expect(s[kind]).toEqual([]);
					continue;
				}
				const expected = new Set(before);
				for (const path of paths) {
					if (action !== `announce ${path}` || !path.startsWith(kind)) continue;
					if (expected.has(path)) expected.delete(path);
					else expected.add(path);
				}
				expect(s[kind]).toEqual([...expected]);
				if (expected.size) expect(expected.has(watching)).toBe(true);
				if (expected.has(before[0])) expect(watching).toBe(before[0]);
			}
		},
	});
});
