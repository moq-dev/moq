import { expect, test } from "bun:test";
import { Duration, Instant } from "@moq/clock";
import { explore } from "../../common/bfs.ts";
import { type Alias, aliases, confirm, expired, primary, publishScreen, reconcile } from "./flow.ts";

// Keep the publisher and announcement stream independent. A leave can still be
// in transit when the same identity returns. The alias model below covers reconnects.
type State = {
	joined: boolean;
	sharing: boolean;
	published: number;
	seen: number;
	remotes: number;
	local: number;
};
test("room membership, two participants with camera and screen, and delayed announcements", () => {
	explore<State>({
		initial: [{ joined: false, sharing: false, published: 0, seen: 0, remotes: 0, local: 0 }],
		*next(s) {
			yield ["join/leave", { ...s, joined: !s.joined }];
			yield ["share/stop", { ...s, sharing: !s.sharing }];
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
				if ((s.published ^ s.seen) & slot) yield [`see start/end ${slot}`, update(s.seen ^ slot, s.local)];
			}
		},
		check(s) {
			if (publishScreen(s.joined, () => s.sharing) !== (s.joined && s.sharing))
				throw new Error("LeavingStopsPublishing");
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

test("WatchingLiveAliases keeps the first path until that exact alias is withdrawn, across reconnects", () => {
	const paths = ["camera", "camera.hang", "screen", "screen.hang"] as const;
	type Kind = "camera" | "screen";
	// `listed`: the paths the listing reports present. A disconnect owes a retraction of each,
	// delivered before that path can be reported again, and the listing syncs once nothing is
	// owed and the connection has reported everything published.
	type State = {
		published: number;
		listed: number;
		owed: number;
		connected: boolean;
		synced: boolean;
		camera: Alias<string>[];
		screen: Alias<string>[];
	};
	const kindOf = (path: string): Kind => (path.startsWith("camera") ? "camera" : "screen");
	const bitOf = (path: string) => 1 << (paths as readonly string[]).indexOf(path);
	explore<State>({
		initial: [{ published: 0, listed: 0, owed: 0, connected: false, synced: false, camera: [], screen: [] }],
		*next(s) {
			if (s.connected) yield ["disconnect", { ...s, connected: false, synced: false, owed: s.listed }];
			else yield ["reconnect", { ...s, connected: true }];
			if (s.connected && !s.synced && !s.owed && s.listed === s.published)
				yield ["sync", { ...s, synced: true, camera: confirm(s.camera), screen: confirm(s.screen) }];
			for (const path of paths) {
				const bit = bitOf(path);
				const kind = kindOf(path);
				yield [`start/end ${path}`, { ...s, published: s.published ^ bit }];
				const owed = !!(s.owed & bit);
				if (!owed && !(s.connected && (s.published ^ s.listed) & bit)) continue;
				const present = !owed && !(s.listed & bit);
				yield [
					`announce ${path}`,
					{
						...s,
						listed: s.listed ^ bit,
						owed: s.owed & ~bit,
						[kind]: aliases(s[kind], path, present, s.synced),
					},
				];
			}
		},
		check(s, previous, action) {
			for (const kind of ["camera", "screen"] as const) {
				const before = previous?.[kind] ?? [];
				const current = s[kind].map((a) => a.path);
				const watching = current[0];
				if (s.synced) {
					const listed = paths.filter((p) => kindOf(p) === kind && s.listed & bitOf(p));
					expect(new Set(current)).toEqual(new Set(listed));
					for (const alias of s[kind]) expect(alias.state).toBe("live");
				} else {
					// Unsynced, an alias known before the listing lost sync stays, and one discovered
					// since stays only while listed, so a churning peer retains nothing extra.
					const known = before.filter((a) => a.state !== "fresh").map((a) => a.path);
					for (const path of known) expect(current).toContain(path);
					for (const alias of s[kind]) {
						if (alias.state === "fresh") expect(s.listed & bitOf(alias.path)).not.toBe(0);
						else expect(known).toContain(alias.path);
					}
				}
				if (current.length) expect(current).toContain(watching);
				if (current.includes(before[0]?.path)) expect(watching).toBe(before[0]?.path);
				// An alias still published when the reconnect syncs keeps playing.
				if (action === "sync" && before.length && s.published & bitOf(before[0].path))
					expect(watching).toBe(before[0].path);
			}
		},
	});
});
