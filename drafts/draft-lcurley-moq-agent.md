---
title: "Media over QUIC - Conversational Agents"
abbrev: "moq-agent"
category: info
docname: draft-lcurley-moq-agent-latest
submissiontype: IETF
v: 3
area: wit
workgroup: moq

author:
 -
    fullname: Luke Curley
    email: kixelated@gmail.com

normative:
  hang: I-D.lcurley-moq-hang
  moql: I-D.lcurley-moq-lite
  moqflate:
    title: "DEFLATE Compressed Tracks for MoQ"
    target: https://datatracker.ietf.org/doc/draft-lcurley-moq-flate/
    author:
      -
        ins: L. Curley
        name: Luke Curley
    date: false

--- abstract

Conversational agents and participants publish Hang broadcasts over Media over QUIC.
Media uses the ordinary Hang renditions. The agent catalog extension advertises bounded windows for conversation events and optional latency measurements.

--- middle

# Conventions and Definitions
{::boilerplate bcp14-tagged}

Paths, broadcasts, tracks, groups, and frames follow {{moql}}. The catalog and media follow {{hang}}.
Window payloads are UTF-8 JSON {{!RFC8259}}. Receivers MUST refuse repeated object member names in those payloads.
Integers in the schemas below range from 0 through 2^53-1. A question mark marks a member a publisher can omit.

# Catalog

An agent-aware publisher adds the `agent` section to its Hang `catalog.json`.
A receiver that supports Hang media alone can ignore the extension.

~~~
agent = {
  "version": 1,
  "role": "agent" | "participant",
  "events": string,
  "timeline"?: string,
  "tools": boolean
}
~~~

`events` and `timeline` are distinct track names in the catalog's broadcast. Each uses the window encoding in {{window}}.
`tools` indicates support for client-side tool execution. Media and timed transcripts remain standard Hang renditions.
Agent-aware receivers MUST ignore the agent section if they do not support its version.
The recommended suffix for agent output broadcasts is `.agent.hang`. Discovery MUST confirm the role in the catalog.

# Window Encoding {#window}

Events and measurements use the `moq-json` window convention. Publishers SHOULD compress each track ({{moqflate}}).
Each item is a conversation record ({{events}}) or a latency measurement ({{timeline}}), according to the advertised track.
Frame zero of each group is a snapshot of a retained suffix:

~~~
{ "offset": integer, "start"?: integer, "records": [Item, ...] }
~~~

`offset` is the index of the oldest retained record, starting at zero. `start` is the index of the first record present in the snapshot and defaults to `offset`. It MUST be at least `offset`.
The group's next record index is `start + len(records)`. Subsequent frames contain one of:

~~~
{ "push": Item }
{ "pop": integer }
~~~

`push` appends at the next index and increments it. `pop` removes that many records from the oldest retained index and MUST NOT advance past the next index.
A new group can restate retained indices with the same records. Receivers MUST deduplicate restated indices and treat a jump over unseen indices as a gap.
Indices and all index arithmetic MUST stay in the integer range.

# Conversation Events {#events}

Each record carries a publisher's `epoch` string, its `seq` integer, and an `event`:

~~~
Record = { "epoch": string, "seq": integer, "event": Event }
~~~

Deployments agree on a common conversation root. A `Peer.path` names a broadcast relative to that root. Each peer MUST map the publication paths visible through its local Origin onto that root before addressing or comparing peers, including when a local Origin strips a prefix.

One publisher writes each events track. It uses a fresh epoch for a new logical session or after losing its sequence and receipt state. A transport reconnect preserves that state and the epoch.
Start `seq` at zero and increment it for each new event. A receiver keys logical events by the publisher's broadcast path, epoch, and sequence.
Numbers in the window framing are transport-independent positions. The application sequence identifies an event even when a checkpoint restates it.

Each event contains the fields in the following table along with its `kind`. A receiver MUST refuse an unrecognized kind in this version.

| kind | Fields | Meaning |
|------|--------|---------|
| `checkpoint` | `pending`: array of Pending, `receipts`: array of Receipt, `turn`?: Turn | Rejoin state through the checkpoint. |
| `request` | `request`: Request | Reliable input addressed to a peer. |
| `ack` | `receipt`: Receipt | Requests accepted from a peer. |
| `textDelta` | `turn`, `text`: strings | Append to a streaming agent reply. |
| `textFinal` | `turn`, `text`: strings | Complete reply, superseding deltas. |
| `turn` | `turn`: Turn | Agent's active turn and phase. |
| `interrupt` | `agent`: Peer, `turn`: string | The writer reports a barge-in for a turn. |
| `sessionEnd` | | The writer cleanly ends its conversation. |

~~~
Turn = { "id": string, "phase": "listening" | "thinking" | "speaking" }
Pending = { "seq": integer, "request": Request }
Peer = { "path": string, "epoch": string }
Receipt = { "peer": Peer, "through": integer }
~~~

The agent assigns turn IDs unique within its epoch. A participant signals an interruption by referring to that agent epoch and the current turn ID.
The agent determines when it interrupts its audio and reports its own `interrupt` event. Players follow the Hang catalog for playout.
An agent MAY include the active turn in its checkpoint. Text deltas are live updates. The next final text, when sent, is independently usable after a gap.
A publisher ending cleanly writes `sessionEnd` and finishes its events track. Receivers that lose the publisher before the event treat the session as disconnected.

## Reliable Requests and Receipts

A Request has a `kind` and a `to` Peer, learned from the receiver's events track.
A participant sends a `prompt` or `toolResult` to the agent. An agent sends each `toolCall` to one participant that advertised tool support.

| kind | Additional fields |
|------|-------------------|
| `prompt` | `text`: string |
| `toolCall` | `turn`, `call`, `name`: strings, `arguments`: JSON value |
| `toolResult` | `call`: string, `ok`: boolean, `value`: JSON value |

An integral number anywhere inside `arguments` or `value` MUST lie within ±(2^53-1). A sender carries a wider integer as a string, and a receiver MUST refuse a request holding one.
The tool call ID is unique in the agent's epoch. The result's destination and `call` identify that invocation. A result is accepted only from the peer named by the call.
A peer only acts on requests addressed to its own path and epoch. On learning a peer started a new epoch, a publisher retires requests addressed to the previous epoch.

A receipt acknowledges requests addressed to the receipt writer from `peer` through the given sequence, inclusively.
Receivers send receipts once they accept responsibility for the requests across reconnections. They MUST apply any restated requests through the proposed watermark before acknowledging across a sequence gap.
Receipts supersede earlier receipts for the same pair and epoch. They require no acknowledgement in return.
A receiver MUST NOT perform an already accepted request again after an application checkpoint or transport reconnection. It can retain a watermark plus the bounded set of pending invocations. A new epoch opens a new namespace and does not resume pending state from the earlier epoch.

## Checkpoints and Bounds

An events publisher writes a checkpoint as its first record and periodically as it advances, including before discarding preceding records. A checkpoint lists the writer's still-unacknowledged requests and pending tool calls, the latest receipts for active peers, and any active turn. A pending request carries its original `seq` in the checkpoint's epoch. Entries MUST be ordered by sequence, each before the checkpoint's own sequence.
A joining or recovering receiver first applies the latest available checkpoint, then subsequent events, applying the same deduplication to both. A receiver that missed retained state MUST wait for a checkpoint before advancing receipts across the gap.

A publisher MUST cap the bytes and record count it keeps for each active peer. When admitting a request would exceed that peer's bound it applies backpressure to new requests for that peer. Processing receipts and publishing checkpoints continue under this backpressure.
The publisher drops acknowledged prompts and results from rejoin state. A tool call remains pending until its result is accepted. A publisher can compact its window by appending the checkpoint and then popping the preceding prefix.
The window's transport checkpoints MUST include the latest application checkpoint and the events after it in order to support joins. Publish a new application checkpoint before the old one would leave that recoverable suffix.
Read-only subscribers do not acknowledge and incur no per-peer replay state.

# Latency Timeline {#timeline}

An optional timeline window exposes diagnostic records of the form:

~~~
{
  "version": 1,
  "turn": string,
  "at": integer,
  "event": { "kind": string, ... }
}
~~~

A receiver MUST refuse a timeline record whose `version` it does not support.
`at` is the observation time in microseconds on this publisher's Hang clock.
All `span` values are objects with inclusive `start` and exclusive `end` PTS in the same units, with `end` at or after `start`.
A publisher retains only its current exchange or its most recent completed exchange while idle. It also applies independent byte and record bounds to that exchange, evicting oldest measurements first.

| kind | Additional fields | Observation |
|------|-------------------|-------------|
| `frameArrival` | | Raw input frame arrived. |
| `vad` | `active`: boolean | Voice activity changed. |
| `turn` | `phase`: Turn phase | The active turn changed phase. |
| `llmRequest`, `llmFirstText`, `llmEnd` | | Language model milestones. |
| `ttsRequest`, `ttsFirstAudio`, `ttsEnd` | | Speech synthesis milestones. |
| `audio` | `track`: string, `span`: interval | Published audio span. |
| `word` | `text`: string, `span`: interval | Word aligned to published media. |
| `retire` | `track`: string | Audio track retired. |

# Media and Barge-in

An agent can send synthesized audio ahead of its presentation time. It bounds this lead against the broadcast's media clock. A receiver uses its media lookahead to hold those future frames and measures jitter against their scheduled time. After an idle gap, the publisher anchors its next utterance to the current media time.

On barge-in, the agent first drops the outgoing audio producer without a clean finish and publishes a catalog without that rendition. It publishes the successor `<name>-<n>` only when the next turn's first audio is ready. It anchors that audio to the media clock at publication time.
Equivalently, for a write-ahead chunk with media PTS `p` mapped onto the publisher's pacing clock at `d`, the current media time is `p + (now - d)`. The publisher advances this mapping through any wait for the successor and does not carry the outgoing turn's future end forward.
The agent leaves an interruptible utterance unfinished and sends no audio endpoint for it, so ending its track unfinished is what discards the queued audio. The discard and re-anchoring behavior is the Hang audio rendition lifecycle ({{hang}}).

# Broadcast Discovery

Deployments configure the Origin prefixes under the common conversation root and grant permissions to write or subscribe. Inputs are attributed to the publisher's broadcast path relative to that root.

- In a shared room, each participant publishes an independently named input broadcast under the room's participant prefix. The agent follows those announcements and publishes one output broadcast. Participants and read-only spectators can subscribe to that same output.
- In dedicated mode, the service and client agree on request and output prefixes. A request is an input broadcast at `<request-prefix>/<id>.hang`. The worker isolates one conversation per request ID and serves `<output-prefix>/<id>.agent.hang`. It can start from an announcement under the request prefix or a lazy subscription under the output prefix. Both triggers refer to the same path pair. A lazy subscriber can wait for that output while the worker resolves the input.

# Security Considerations

Receivers attribute data to the authenticated publication path. The embedding application authorizes room membership, worker admission, and tool names and arguments. A tool record is an application request and carries no authority on its own.
Addressing a record to a participant does not keep it private from other subscribers to the track. Grant subscriptions only to audiences allowed to read its contents.
Publishers and receivers bound retained records, decoded bytes, and the peers they maintain state for. Receivers validate checkpoints and receipts against peer and epoch before using them. A receiver cannot infer a subscriber's identity or acknowledgement from MoQ delivery alone.

# IANA Considerations

This document has no IANA actions.

--- back
