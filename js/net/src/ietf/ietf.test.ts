// moq-transport is a low-effort compatibility layer: this round trips every message on every draft,
// `registry.test.ts` pins the code points both languages share, and `just test interop` and
// `just test js-peers` cover sessions against Rust.
import { expect, test } from "bun:test";
import { useManualClock } from "../clock.test-util.ts";
import { toHop } from "../hop.ts";
import * as Path from "../path.ts";
import { Reader, Writer } from "../stream.ts";
import { Timescale } from "../time.ts";
import { ObjectDatagram } from "./datagram.ts";
import { Fetch, FetchHeader, FetchOk } from "./fetch.ts";
import { type Fill, type Filter, isDraft20 } from "./filter.ts";
import { GoAway } from "./goaway.ts";
import type { Encode } from "./message.ts";
import { Frame, Group, type GroupFlags } from "./object.ts";
import { Publish, PublishDone } from "./publish.ts";
import { PublishNamespace, PublishNamespaceUpdate } from "./publish_namespace.ts";
import { RequestError, RequestOk } from "./request.ts";
import { Setup } from "./setup.ts";
import { SetupOption, SetupOptions } from "./setup_options.ts";
import { Subscribe, SubscribeOk, SubscribeUpdate } from "./subscribe.ts";
import { SubscribeNamespace, SubscribeNamespaceEntry, SubscribeNamespaceEntryDone } from "./subscribe_namespace.ts";
import { tokenFromSetup, tokenIntoSetup } from "./token.ts";
import { TrackStatusOk, TrackStatusRequest } from "./track.ts";
import { type IetfVersion, isDraft23, Version, versionName } from "./version.ts";

useManualClock();

type Decode<T> = (r: Reader, version: IetfVersion) => Promise<T>;

// Past one varint byte, and past what a number holds exactly.
const requestId = 300n;
const largest = { groupId: 2n ** 53n + 1n, objectId: 5n };
const name = { trackNamespace: Path.from("live/room"), trackName: "video" };
const advert = { hops: [toHop(300n), toHop(7n)], cost: 5n };
const properties = { timescale: Timescale.MILLI, priority: 7, groupOrder: 0x02, maxCacheDuration: 1000n };

/** Decode what `message` encodes, checking that nothing is left over. */
async function trip<T extends Encode>(message: T, decode: Decode<T>, version: IetfVersion): Promise<T> {
	const bytes = await Writer.collect(version, (w) => message.encode(w, version));
	const reader = new Reader(undefined, bytes, version);
	const decoded = await decode(reader, version);
	expect(await reader.done()).toBe(true);
	return decoded;
}

for (const version of Object.values(Version)) {
	test(`${versionName(version)}: every message round trips`, async () => {
		const same = async <T extends Encode>(message: T, decode: Decode<T>) =>
			expect(await trip(message, decode, version)).toEqual(message);

		const filter: Filter = { kind: "absolute", startGroup: 3n, startObject: 1n };
		const fill: Fill = { filter: { kind: "relative", groups: 1n }, rangeFilters: false };
		await same(
			new Subscribe({
				requestId,
				...name,
				subscriberPriority: 9,
				groupOrder: "ascending",
				filter,
				fill: isDraft20(version) ? fill : undefined,
				propertiesWanted: !isDraft20(version),
				forward: false,
			}),
			Subscribe.decode,
		);
		await same(new SubscribeOk({ trackAlias: 42n, largest, properties }), SubscribeOk.decode);
		const update = await trip(new SubscribeUpdate({ requestId }), SubscribeUpdate.decode, version);
		expect(update.requestId).toBe(requestId);

		await same(
			new Fetch({
				requestId,
				type: isDraft20(version)
					? { kind: "filtered", ...name, filter }
					: { kind: "standalone", ...name, start: { group: 3n, object: 1n }, end: { group: 9n, object: 0n } },
				subscriberPriority: 9,
				groupOrder: "ascending",
			}),
			Fetch.decode,
		);
		const end = { group: 9n, object: 2n };
		const fetched = await trip(
			new FetchOk({ endOfTrack: true, endLocation: end, largest: end, properties }),
			FetchOk.decode,
			version,
		);
		expect(isDraft23(version) ? fetched.largest : fetched.endLocation).toEqual(end);
		expect(fetched.properties).toEqual(properties);
		await same(new TrackStatusRequest({ requestId, ...name }), TrackStatusRequest.decode);
		await same(new TrackStatusOk({ largest, properties }), TrackStatusOk.decode);

		const publish = await trip(
			new Publish({
				requestId,
				...name,
				trackAlias: 42n,
				groupOrder: 2,
				priority: 7,
				contentExists: true,
				largest,
				forward: true,
			}),
			Publish.decode,
			version,
		);
		expect(publish).toMatchObject({ requestId, ...name, trackAlias: 42n, groupOrder: 2, priority: 7, largest });
		await same(new PublishDone({ statusCode: 2, reasonPhrase: "ended" }), PublishDone.decode);

		const namespace = await trip(
			new PublishNamespace({ requestId, trackNamespace: name.trackNamespace, params: { cluster: advert } }),
			(r, v) => PublishNamespace.decode(r, v, { cluster: true }),
			version,
		);
		expect(namespace.trackNamespace).toBe(name.trackNamespace);
		expect(namespace.params.cluster).toEqual(advert);
		// A cost of zero is sent, since an omitted one keeps its value.
		await same(new PublishNamespaceUpdate({ requestId, update: { cost: 0n } }), PublishNamespaceUpdate.decode);
		await same(
			new SubscribeNamespace({ requestId, namespace: name.trackNamespace, hidden: true }),
			SubscribeNamespace.decode,
		);
		const entry = await trip(
			new SubscribeNamespaceEntry({ suffix: name.trackNamespace }),
			SubscribeNamespaceEntry.decode,
			version,
		);
		expect(entry.suffix).toBe(name.trackNamespace);
		await same(
			new SubscribeNamespaceEntryDone({ suffix: name.trackNamespace }),
			SubscribeNamespaceEntryDone.decode,
		);

		const ok = await trip(new RequestOk(), RequestOk.decode, version);
		expect(ok.parameters.largest).toBeUndefined();
		await same(
			new RequestError({ errorCode: 0x10, reasonPhrase: "no", retryInterval: 1234n }),
			RequestError.decode,
		);
		await same(
			new GoAway({
				newSessionUri: "moqt://relay.example/",
				timeout: 5000n,
				requestId: version === Version.DRAFT_18 ? requestId : undefined,
			}),
			GoAway.decode,
		);

		const token = { kind: 300n, value: new Uint8Array([0x00, 0xff]) };
		const parameters = new SetupOptions();
		tokenIntoSetup(parameters, token);
		// The same bytes `rs/moq-net/src/ietf/token/tests.rs` asserts.
		expect(parameters.getBytes(SetupOption.AuthorizationToken)).toEqual(
			Uint8Array.of(0x03, 0x81, 0x2c, 0x00, 0xff),
		);
		const setup = await trip(new Setup({ parameters }), Setup.decode, version);
		expect(tokenFromSetup(setup.parameters)).toEqual(token);
	});

	test(`${versionName(version)}: every data header and object round trips`, async () => {
		const flags: GroupFlags = {
			hasExtensions: true,
			hasSubgroup: false,
			hasSubgroupObject: false,
			hasEnd: true,
			hasPriority: true,
			firstObject: true,
		};
		const group = new Group({
			trackAlias: 42n,
			groupId: 2n ** 53n + 1n,
			subGroupId: 0n,
			publisherPriority: 7,
			flags,
		});
		const frames = [
			new Frame({ payload: new Uint8Array([1]), groupGap: 300n }),
			new Frame({ payload: new Uint8Array(300).fill(2) }),
		];
		const bytes = await Writer.collect(version, async (w) => {
			await group.encode(w, version);
			for (const frame of frames) await frame.encode(w, flags, version);
		});
		const reader = new Reader(undefined, bytes, version);
		expect(await Group.decode(reader, version)).toEqual(group);
		for (const { payload, groupGap } of frames)
			expect(await reader.decode((c) => Frame.decode(c, flags))).toMatchObject({ payload, groupGap });
		expect(await reader.done()).toBe(true);

		const header = await Writer.collect(version, (w) => new FetchHeader({ requestId }).encode(w, version));
		const fetch = new Reader(undefined, header, version);
		expect(await fetch.u53()).toBe(FetchHeader.type);
		expect((await FetchHeader.decode(fetch, version)).requestId).toBe(requestId);

		const datagram = new ObjectDatagram({
			trackAlias: 3n,
			groupId: 42n,
			publisherPriority: 7,
			endOfGroup: true,
			body: { payload: new Uint8Array([1, 2]) },
		});
		expect(await ObjectDatagram.decode(datagram.encode(version), version)).toEqual(datagram);
	});
}
