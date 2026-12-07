# moq-transcribe

Just-in-time live transcription for hang broadcasts.

Consume a source broadcast, publish a derivative broadcast next to it: the
derivative catalog lists a transcript text rendition (format `transcript`, role
`caption`, labeled `Auto-generated`) beside relative references back to the
source renditions, so a player picks captions from the same menu as imported
ones and the transcriber never proxies what it doesn't produce.

Nothing is transcribed until someone asks:

- **Subscribe** at the live edge and the source audio streams to the backend
  from its newest group on. Each utterance is published as it is heard, until
  the last such subscriber leaves; the utterance in progress is finalized so
  its group ends whole.
- **Fetch** a past span, or start at a past time, and that span is transcribed
  from three seconds of preceding audio. A time start gets the utterance
  containing it, or the silence it falls in. Groups the transcriber published
  are kept for as long as the source holds the audio beneath them and answer
  later requests as published, since a fresh run would cut the span
  differently. A run into a span between kept groups stops at the next one:
  groups never overlap, and a published group never changes.

**Known limitation:** a time start into past audio on a transcript that has
never held a group (nobody watched it live yet) waits until a live subscriber
publishes the first utterance, and only then gets its span transcribed.
moq-net doesn't yet ask a track's fill handler about a time no held group
places ([#10888](https://github.com/moq-dev/moq/issues/10888)).

The transcript is one group per utterance, keyed by where its speech starts,
holding one frame per recognition result: interim results revise a segment and
its final result ends it ([format](../../drafts/draft-lcurley-moq-hang.md)).
Times are on the source broadcast's clock. Each final segment's `lang` is the
language most of its words carry, and the rendition's catalog language is set
once three finals in a row agree.

The backend is Deepgram's Nova-3 multilingual model (`language=multi`) over its
streaming API, with `mip_opt_out=true` so Deepgram keeps no audio past the
request. Audio is decoded with [`moq-audio`](../moq-audio) and sent as mono
16-bit PCM at the source rate.

## Library

```rust
let mut deepgram = moq_transcribe::deepgram::Config::new(api_key);
// Optional: bias language detection toward the languages you expect.
deepgram.languages = vec!["en".into(), "es".into()];

let mut config = moq_transcribe::Config::new(deepgram);
// The derivative is announced at `<source>/transcribe.hang`, so the source
// renditions are referenced through its parent.
config.source = Some(moq_net::path::Relative::new(".")?);
// At most four hosted sessions at once, across every transcriber holding a clone.
config.sessions = moq_transcribe::Sessions::new(4.try_into()?);

// Dropping the route withdraws the derivative, so hold it while the transcriber runs.
let route = origin.route(format!("{path}/transcribe.hang"), RouteOptions::default())?;
moq_transcribe::run(source, route.broadcast().clone(), config).await?;
```

## Latency

Measured on 2026-12-06 from a macOS host with
`examples/latency.rs`, over 33 seconds of synthesized English and Spanish
speech in five utterances, three runs:

| From | To | p50 | p90 |
| --- | --- | --- | --- |
| A segment's first word spoken | its first interim | 0.90-0.98 s | 1.03-1.11 s |
| A revision's last word spoken | that revision | 0.18-0.25 s | 0.19-0.27 s |
| A segment's last word spoken | its final | 0.11-0.20 s | 0.15-0.24 s |

Finals arrive well within the three seconds `@moq/watch` allows a transcript
without a declared `delay`. A time start into six seconds of past audio nobody
heard live was answered in about 6.8 s: Deepgram's streaming API paces past
audio at about real time.

## Examples

Publish something with audio first (e.g. `moq import capture` from
[`moq-cli`](../moq-cli)), then:

```bash
DEEPGRAM_API_KEY=... cargo run -p moq-transcribe --example transcribe -- \
    --url http://localhost:4443/anon --source my-broadcast
```

The derivative appears at `my-broadcast/transcribe.hang`.

To measure latency in process, without a relay:

```bash
say -o speech.wav --data-format=LEI16@16000 "Good morning. [[slnc 1500]] Testing live captions."
DEEPGRAM_API_KEY=... cargo run -p moq-transcribe --example latency -- --wav speech.wav --unheard 3
```
