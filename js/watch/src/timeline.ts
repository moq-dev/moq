import { Duration } from "@moq/clock";
import { Container } from "@moq/hang";
import type * as Catalog from "@moq/hang/catalog";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Clock } from "./sync.ts";

/**
 * How far a timeline's members trail their live edge: `"auto"` holds each member's own measured
 * playout target behind its fastest arrival, a `Duration` holds that much instead.
 */
export type TimelineDelay = "auto" | Duration;

/** Signals a {@link Timeline} reads. */
export type TimelineInput = {
	/** How far its members trail their live edge, replacing each member's own delay (default: `"auto"`). */
	delay: Getter<TimelineDelay>;

	/**
	 * The most a member may trail its own fastest arrival to stay in step (default and most: 10 s).
	 * Members that can't fit within it play apart rather than slow the others down.
	 */
	cap: Getter<Duration>;
};

/** Constructor options for {@link Timeline}. */
export type TimelineProps = Inputs<TimelineInput>;

/**
 * Where a player's sync stands with the {@link Timeline} it is linked to, written by the timeline
 * alone. `none` is linked to no open timeline. `joined` plays at the timeline's delay: in step with
 * its playhead, or waiting for one, as before the first frame. `apart` plays alone at its own delay:
 * past the cap, playing media without a catalog `sync.clock`, or refused, which `error` explains.
 */
export type TimelineState =
	| {
			/** No open timeline is linked to this player. */
			kind: "none";
	  }
	| {
			/** The timeline controls playback, including while waiting for the first frame. */
			kind: "joined";
	  }
	| {
			/** The member plays independently at its own delay. */
			kind: "apart";
			/** Why the settings prevent joining, absent for a missing clock or a member outside the cap. */
			error?: Error;
	  };

/**
 * The timeline's call on one member, which pacing reads: `waiting` before the timeline has a
 * playhead or the member a clock, or arrivals on it, `joined` to play at the playhead, given as `lock` in the member's
 * own reference domain, `alone` when that is out of its reach, `apart` when it has no place on the
 * timeline at all (playing media without a clock, or refused), which owes nothing to come back.
 * @internal
 */
export type Verdict =
	| { kind: "none" }
	| { kind: "waiting" }
	| { kind: "joined"; lock: number }
	| { kind: "alone" }
	| { kind: "apart"; error?: Error };

/** The public face of a {@link Verdict}. @internal */
export function state(verdict: Verdict): TimelineState {
	switch (verdict.kind) {
		case "none":
			return { kind: "none" };
		case "waiting":
		case "joined":
			return { kind: "joined" };
		case "alone":
			return { kind: "apart" };
		case "apart":
			return verdict.error ? { kind: "apart", error: verdict.error } : { kind: "apart" };
	}
}

/** The PTS zero a catalog `sync.clock` puts on the wall, in milliseconds. @internal */
export function zeroOf(clock: Catalog.Clock | null | undefined): number | undefined {
	return clock ? (clock.wall * 1000) / clock.timescale : undefined;
}

// The most a cap may be: as long as an `"auto"` delay may grow, so a grouped member never holds more
// than a lone player could.
const CAP_MAX = Container.DELAY_MAX;

/**
 * Where a member stands with the timeline, decided by its pass alone. `placed` places the playhead
 * from its arrivals on the clock, timeline (`zero`, `era`) and kind of track (`holds`) it was placed
 * on, until that timeline ends, the tracks holding its anchor change, or its clock changes. Anything
 * else is `new`: it follows the playhead without moving it until its arrivals settle, so the backlog
 * a tile joins, returns or restarts on drags no one. `judged` is the era in which its arrivals were
 * found in step or not, after which they no longer read as a backlog.
 */
type Standing =
	{ kind: "new"; judged?: number } | { kind: "placed"; zero: number; era: number; holds: Holds; place: number };

/** The strongest kind of live track holding a member's anchor: video places before audio. */
type Holds = "video" | "audio";

/**
 * A member of the timeline. The timeline reads the member's own clock first hand, every input in the
 * one pass that places the playhead, so no value it reads lags another it pairs it with.
 */
type Member = {
	clock: Clock;
	standing: Standing;
	// Whether it held the playhead the last pass placed: only such a member counts as already in step
	// on a tie, not one that merely followed it, as a hidden tile does.
	holding: boolean;
	// The PTS zero its current timeline is read on, kept while its catalog is gone for now.
	zero?: number;
	// The error its last refusal reported, kept while the reason holds so its verdict doesn't change.
	error?: Error;
};

/**
 * The group's playhead offset: the latest each member wants to trail is `place + cap`, the
 * earliest `place + target`. Picks the offset inside the most members' spans, so one member whose
 * clock is far off is the one left out rather than everyone else. On a tie, the spans holding the
 * most members already in step win, so one coming back can't push out those it would have to fit
 * with; then those holding the member that linked first: which of two clocks is wrong can't be
 * told, but the page can put the one it trusts first. Between the same holders, the earlier offset
 * wins, which costs the least delay.
 */
function playhead(spans: Reach[]): { at: number; holds: Set<number> } | undefined {
	let best: { at: number; holds: Set<number>; rank: number[] } | undefined;
	for (const [by, { lo: at }] of spans.entries()) {
		const holds = holders(spans, at, by);
		let joined = 0;
		let first = spans.length;
		for (const index of holds) {
			if (spans[index].joined) joined++;
			first = Math.min(first, index);
		}
		// Higher ranks first, entry by entry: most holders, most in step, first linked, earliest.
		const rank = [holds.size, joined, -first, -at];
		const previous = best?.rank;
		const i = previous ? rank.findIndex((value, j) => value !== previous[j]) : -1;
		if (!previous || (i >= 0 && rank[i] > previous[i])) best = { at, holds, rank };
	}
	return best && { at: best.at, holds: best.holds };
}

/**
 * One placing member's span on the group's timeline: the earliest playhead it can hold, `lo`, the
 * latest within the cap, `hi`, and the latest with a tenth of its slack to spare, `tight`.
 * `returning` when it was out of step at the last call.
 */
type Reach = { lo: number; hi: number; tight: number; joined: boolean; returning: boolean };

// The spans that hold a playhead at `at`, the earliest of span `by`. One coming back counts only
// where it keeps a tenth of its slack under the cap; and where it would move the others, as at its
// own earliest playhead, only where every holder keeps that much: otherwise a slow member hovering
// at the cap would drag the others' delay to the cap and let go of it with every small change.
// Reads no verdict but the last, so a pass that places the playhead from it settles at once.
function holders(spans: Reach[], at: number, by: number): Set<number> {
	const holds = new Set<number>();
	for (const [index, span] of spans.entries()) {
		if (span.lo <= at && at <= (span.returning ? span.tight : span.hi)) holds.add(index);
	}
	if (spans[by].returning && ![...holds].every((index) => at <= spans[index].tight)) {
		for (const index of holds) if (spans[index].returning) holds.delete(index);
	}
	return holds;
}

/**
 * One wall-clock timeline that several players share, as a camera wall: every player linked to it
 * (`PlayerInput.timeline`) shows the same capture instant, placed through each broadcast's catalog
 * `sync.clock`, and reads where it stands in `sync.out.timeline`. A member that can't stay in step
 * within the cap, or plays media without a clock, plays alone. `<moq-sync>` holds one for every
 * `<moq-watch>` inside it.
 */
export class Timeline {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<TimelineInput>;

	// Its members, in the order they linked.
	#members = new Signal<Member[]>([]);
	#closed = false;
	#signals = new Effect();

	constructor(props?: TimelineProps) {
		this.in = {
			delay: getter(props?.delay ?? ("auto" as TimelineDelay)),
			cap: getter(props?.cap ?? CAP_MAX),
		};
		this.#signals.run(this.#runPlayhead.bind(this));
	}

	/**
	 * Whether `value` is a timeline from this copy of the package: another copy's, as a second
	 * bundle's, shares none of this copy's state.
	 * @internal
	 */
	static is(value: unknown): value is Timeline {
		return typeof value === "object" && value !== null && #members in value;
	}

	/**
	 * Link a player's clock as a member, until the returned function unlinks it. The timeline then
	 * writes the clock's verdict, and alone does: `none` once unlinked or closed.
	 * @internal
	 */
	join(clock: Clock): () => void {
		if (this.#closed) return () => {};
		const member: Member = { clock, standing: { kind: "new" }, holding: false };
		// Before the pass runs: refused at once, else the timeline's delay applies from the start, so the
		// member's first subscription joins the live edge as far behind as it will play.
		const reason = this.#refused((signal) => signal.peek(), clock);
		clock.verdict.set(reason === undefined ? { kind: "waiting" } : this.#apart(member, reason));
		this.#members.update((members) => [...members, member]);
		return () => {
			if (!this.#members.peek().includes(member)) return;
			this.#members.update((members) => members.filter((other) => other !== member));
			clock.verdict.set({ kind: "none" });
		};
	}

	/** Stop placing the playhead: every member plays alone, as if unlinked. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#signals.close();
		const members = this.#members.peek();
		this.#members.set([]);
		for (const member of members) member.clock.verdict.set({ kind: "none" });
	}

	// The `apart` verdict for a refusal, keeping the error it last reported while the reason holds.
	#apart(member: Member, reason: string): Verdict {
		if (member.error?.message !== reason) member.error = new Error(reason);
		return { kind: "apart", error: member.error };
	}

	// Why the timeline won't take `clock`, read through `read`: a member holding nothing or a
	// lookahead can't follow a shared playhead, and a delay past the cap fits no one.
	#refused(read: <T>(signal: Getter<T>) => T, clock: Clock): string | undefined {
		const cap = read(this.in.cap);
		if (cap.isZero() || cap.gt(CAP_MAX)) return `Watch.Timeline: its cap must be above zero and at most ${CAP_MAX}`;
		const delay = read(this.in.delay);
		if (Duration.is(delay) && delay.gt(cap)) return "Watch.Timeline: its delay can't exceed its cap";
		if (read(clock.in.mode) === "dvr") return "Watch.Timeline: a member must play live";
		if (read(clock.in.delay) === "instant") return 'Watch.Timeline: a member can\'t use delay "instant"';
		if (!read(clock.in.lookahead).isZero()) return "Watch.Timeline: a member can't hold a lookahead";
		return undefined;
	}

	// Read `member` first hand and move its standing on, all but its promotion, which depends on the
	// others. PTS zero on the group's timeline: only differences between members matter, so the
	// viewer's own wall clock never enters, and a step in it moves nothing. A catalog known to carry no
	// clock, or a refusal, puts the member apart; so does media playing with no clock known, unless it
	// was placed on one whose catalog is only gone for now. A placed member whose timeline ends (even
	// when its next frame lands in the same turn) or whose reference passes to a later anchor, whose
	// anchor's tracks change, or whose clock changes starts over. `fresh` is where its own arrivals put
	// it now.
	#seat(effect: Effect, member: Member) {
		const source = member.clock;
		const reason = this.#refused((signal) => effect.get(signal), source);
		const refused = reason !== undefined;
		const clock = effect.get(source.in.clock);
		const reference = effect.get(source.out.reference);
		const settled = effect.get(source.settled);
		// Its timeline as the group judges it: a new one, or its reference handed to a later anchor.
		const era = effect.get(source.era);
		const holds = effect.get(source.holds);
		// The zero its reference was read on: another than its clock's, as when a replacement catalog
		// lands before the old track resets, places nothing on this clock.
		const read = effect.get(source.zero);
		let zero = refused ? undefined : zeroOf(clock);

		let standing = member.standing;
		if (standing.kind === "placed") {
			const moved = zero !== undefined && zero !== standing.zero;
			if (refused || clock === null || moved || holds !== standing.holds || era !== standing.era) {
				standing = { kind: "new" };
			}
		}
		// Its catalog gone for now while its timeline plays on, as before its tracks end: still on the
		// clock it was read on, placed or not. A catalog that says it carries no clock drops it.
		if (zero !== undefined) member.zero = zero;
		else if (clock === null) member.zero = undefined;
		else if (clock === undefined && !refused && reference !== undefined) zero = member.zero;
		if (reference === undefined && clock === undefined) member.zero = undefined;
		// A member whose tracks all finished holds a reference no live track arrives on: it follows. One
		// whose reference was read on another clock has no place or settled arrivals on this one until
		// an arrival anchors it again: it waits.
		const matched = read === undefined || read === zero;
		const fresh =
			zero === undefined || reference === undefined || holds === undefined || !matched
				? undefined
				: reference - zero;
		if (standing.kind === "placed" && fresh !== undefined && zero !== undefined && holds !== undefined) {
			standing = { kind: "placed", zero, era, holds, place: fresh };
		}
		member.standing = standing;

		return {
			reason,
			apart: refused || clock === null || (zero === undefined && reference !== undefined),
			stale: !matched && reference !== undefined,
			zero,
			fresh,
			era,
			settled: settled && matched,
			holds,
		};
	}

	// Place the playhead where the most members can play in step, and in the same pass tell every
	// member whether it does, from the very places and targets the playhead came from.
	#runPlayhead(effect: Effect): void {
		const cap = effect.get(this.in.cap).asMillis();
		// The delay a member needs held behind its earliest arrival: its own measured target in "auto",
		// or the group's fixed delay, which replaces it as it would for a sync playing alone.
		const mode = effect.get(this.in.delay);
		const members = effect.get(this.#members).map((member) => {
			const seat = this.#seat(effect, member);
			const target = member.clock.target(effect, mode, true).delay.asMillis();
			// Out of step at the last call, a member comes back only with a tenth of its slack under
			// the cap to spare, so one hovering at the cap doesn't flip in and out with every small
			// change, while one whose target nears the cap still has room. Never past the cap. Peeked:
			// the verdict is this pass's output.
			const last = member.clock.verdict.peek().kind;
			const tight = Math.min(cap, cap - (cap - target) / 10);
			const returning = last === "alone";
			// Only a member with a clock and arrivals that can hold some delay within its reach can place
			// the playhead: one whose own target is past it plays alone, and leaves it to the others.
			const able =
				!seat.apart &&
				seat.zero !== undefined &&
				seat.fresh !== undefined &&
				seat.holds !== undefined &&
				target <= (returning ? tight : cap);
			return {
				member,
				...seat,
				target,
				tight,
				returning,
				able,
				joined: last === "joined" && member.holding,
			};
		});

		// Members whose video holds their anchor place the playhead; where none can, members whose audio
		// does. A new member of that kind places from its arrivals once they settle, or at once while no
		// member has settled arrivals, as when a wall starts. Any member with settled arrivals counts, so
		// one tile's backlog drags neither a wall already playing nor, on a tab's return, a tile whose
		// audio played on. Read before any promotion, so the order of the members changes nothing.
		const anchored = members.some((m) => m.able && m.settled);
		// Video places only through a member that does or may now: a replacement tile still settling
		// leaves audio to place meanwhile.
		const top = members.some(
			(m) => m.able && m.holds === "video" && (m.member.standing.kind === "placed" || m.settled || !anchored),
		)
			? "video"
			: "audio";
		for (const m of members) {
			if (m.member.standing.kind !== "new" || !m.able || m.holds !== top) continue;
			if (m.zero === undefined || m.fresh === undefined || m.holds === undefined) continue;
			if (m.settled || !anchored) {
				m.member.standing = { kind: "placed", zero: m.zero, era: m.era, holds: m.holds, place: m.fresh };
			}
		}

		// A new member that fits places from then on, which may move the playhead: place it again until
		// no standing moves. Standings only move from new to placed here, so this ends within a round
		// per member.
		for (let round = 0; ; round++) {
			const { at, held, placers } = this.#place(members, cap);
			let moved = false;
			const verdicts = members.map((m): Verdict => {
				const { member, reason, apart, zero, fresh, era, settled, target, tight, returning, holds, able } = m;
				const reach = returning ? tight : cap;
				const standing = member.standing;
				if (reason !== undefined) return this.#apart(member, reason);
				if (apart) return { kind: "apart" };
				// No clock yet, as before its catalog arrives, or arrivals read on another clock, as a restarting
				// publisher's old track: nowhere to place it, nothing to flag, until an arrival on this one.
				if (zero === undefined || m.stale) return { kind: "waiting" };
				// Its own target is past its reach: nowhere within the cap, whatever the others do, frames
				// received or not.
				if (target > reach) return { kind: "alone" };
				if (at === undefined) return { kind: "waiting" };
				// A member placing the playhead is in step exactly when it holds it. Any other is judged on
				// its own arrivals, and one that has received nothing, as a hidden tile or captions alone,
				// follows it. Arrivals that may still be a backlog (a new member's not yet judged in this
				// era, unsettled, and later than the playhead allows; a backlog only ever reads later)
				// don't flag it: it follows the playhead, its backlog presenting late as it lands, until
				// they settle. The lock is the playhead in its own reference domain, from the very zero its
				// place was read with.
				const fits = placers.has(member)
					? held.has(member)
					: fresh === undefined || (fresh + target <= at && at <= fresh + reach);
				const backlog =
					!settled &&
					fresh !== undefined &&
					fresh + target > at &&
					standing.kind === "new" &&
					standing.judged !== era;
				// A new member judged on its arrivals is past its backlog in this era, so the call doesn't
				// depend on when the pass runs. One of the placing kind that fits places from then on: its
				// arrivals sit at or under the playhead, so they move no one.
				if (standing.kind === "new" && fresh !== undefined && !(backlog && !fits)) {
					if (fits && able && holds === top) {
						member.standing = { kind: "placed", zero, era, holds, place: fresh };
						moved = true;
					} else member.standing = { kind: "new", judged: era };
				}
				return fits || backlog ? { kind: "joined", lock: at + zero } : { kind: "alone" };
			});
			if (moved && round < members.length) continue;
			for (const [index, m] of members.entries()) {
				m.member.holding = held.has(m.member);
				m.member.clock.verdict.set(verdicts[index]);
			}
			return;
		}
	}

	// Where the playhead goes, from `members` as this pass read them, and who holds it. Placed members
	// whose video holds their anchor place it; the rest only follow it. Where none does, placed members
	// whose audio holds it place it, as an audio-only wall does.
	#place(
		members: {
			member: Member;
			able: boolean;
			target: number;
			tight: number;
			joined: boolean;
			returning: boolean;
		}[],
		cap: number,
	): { at?: number; held: Set<Member>; placers: Set<Member> } {
		const placed = members.flatMap((m) => {
			const standing = m.member.standing;
			return m.able && standing.kind === "placed" ? [{ ...m, place: standing.place, holds: standing.holds }] : [];
		});
		const shown = placed.filter((m) => m.holds === "video");
		const placing = shown.length ? shown : placed;
		const chosen = playhead(
			placing.map((m) => ({
				lo: m.place + m.target,
				hi: m.place + cap,
				tight: m.place + m.tight,
				joined: m.joined,
				returning: m.returning,
			})),
		);
		return {
			at: chosen?.at,
			held: new Set(placing.flatMap((m, index) => (chosen?.holds.has(index) ? [m.member] : []))),
			placers: new Set(placing.map((m) => m.member)),
		};
	}
}
