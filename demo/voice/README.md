# Voice AI demo

Talk to a [Pipecat](https://github.com/pipecat-ai/pipecat) voice agent over Media over QUIC with faster-than-real-time TTS bursts, instant barge-in, live transcripts, and per-packet timing telemetry.

```text
├── moq_voice_demo/   # worker, Pipecat pipeline, session budget, voice.json timeline
├── systemd/          # rootless user unit for an always-on Linux host
├── tests/            # offline unit tests
└── ../justfile          # `just voice <recipe>`
```

## Running locally

The repo's dev shell (`nix develop`, or direnv) provides everything needed. Build the virtualenv once (compiling the in-tree `moq` Python bindings from `py/`), then start a local relay and the worker in offline `--fake` mode (no API keys required):

```bash
just voice venv
just voice
```

In `--fake` mode, STT emits a canned transcript when VAD hears speech, LLM replies with a numbered test sequence, and TTS streams distinct tones faster than real time so gaps or barge-in retirements are audible and visible.

To run against live providers locally, export `DEEPGRAM_API_KEY`, `OPENAI_API_KEY`, and `CARTESIA_API_KEY` and run `just voice worker`.

## Broadcasts

```text
viewer/voice/{id}.hang    <- caller publishes mic audio + RTVI `transcript.json.z`
voice/{id}.hang           <- worker publishes reply audio + `transcript.json.z` + `voice.json`
voice/status              <- worker publishes live capacity snapshot on `status`
```

`{id}` is a 16-character lowercase alphanumeric session ID chosen by the caller.

### Status (`voice/status`)

Published as a compressed `moq-json` snapshot on the `status` track while the worker is connected (unannounced automatically when offline):

```json
{
  "active": 1,
  "max": 3,
  "busy": false,
  "budget_exhausted": false,
  "max_duration_secs": 300
}
```

### Timeline (`voice.json`, version 2)

Published on `voice/{id}.hang` as a `moq-json` window holding the latest exchange on each side (not listed in the catalog; subscribe by name). Each record carries `version: 2` and `type`:

| Type | Fields | Meaning |
| --- | --- | --- |
| `arrival` | `sequence`, `track`, `timescale`, `media_ticks`, `arrival_ns` | Raw request frame media timestamp and arrival time on the agent's monotonic clock. |
| `word` | `speaker`, `track`, `timescale`, `text`, `start_ticks`, `end_ticks`, `at_ns` (user only) | Authoritative word span on the named audio track (`user` or `agent`). |
| `interim` | `track`, `timescale`, `text`, `start_ticks`, `end_ticks`, `at_ns` | Interim STT user word before finalization. |
| `vad` | `track`, `timescale`, `speaking`, `media_ticks`, `confirm_ticks`, `at_ns` | Raw VAD transition and confirmation window. |
| `turn` | `track`, `timescale`, `speaking`, `media_ticks`, `at_ns` | Turn start or end; a stop lets the agent reply. |
| `llm` | `event`, `at_ns` | `request`, `first_text`, or `end`. |
| `tts` | `event`, `context`, `at_ns` | `request`, `first_audio`, or `end`. |
| `publish` | `track`, `timescale`, `start_ticks`, `end_ticks`, `at_ns` | Reply audio chunk media span and publish time. |
| `retire` | `track`, `timescale`, `unplayed_ticks`, `at_ns` | Barge-in retired a reply track with `unplayed_ticks` still buffered ahead of playout. |

## Environment variables

| Variable | Default | Description |
| --- | --- | --- |
| `MOQ_URL` | `http://localhost:4443` | Relay URL, including `?jwt=...` when connecting to a hosted relay. |
| `DEEPGRAM_API_KEY` | required (live) | Deepgram Nova-3 STT key (demo uses `mip_opt_out=True`). |
| `OPENAI_API_KEY` | required (live) | OpenAI LLM key. |
| `CARTESIA_API_KEY` | required (live) | Cartesia Sonic TTS key. |
| `CARTESIA_VOICE_ID` | stock Pipecat voice | Cartesia voice UUID. |
| `VOICE_LLM_MODEL` | `gpt-5.6-luna` | OpenAI model name. |
| `VOICE_BLOG_URL` | `https://moq.dev/blog.json` | Optional JSON blog archive loaded into the system prompt at startup (empty to disable). |
| `VOICE_REQUEST_PREFIX` | `viewer/voice` | Broadcast prefix watched for incoming caller sessions. |
| `VOICE_RESPONSE_PREFIX` | `voice` | Broadcast prefix used for replies and `<prefix>/status`. |
| `VOICE_MAX_SESSIONS` | `3` | Maximum concurrent calls. |
| `VOICE_MAX_DURATION_SECS` | `300` | Hard per-call duration limit in seconds. |
| `VOICE_DAILY_BUDGET_SECS` | `36000` | Aggregate connected seconds allowed per UTC day (600 minutes). |
| `VOICE_LOG_LEVEL` | `INFO` | Loguru log level. |

The worker never logs audio, transcripts, prompts, responses, API keys, or relay query strings.

## Keeping it running

On an always-on Linux host, install the worker as a rootless systemd user service:

```bash
just voice venv
just voice service-install

env_file="${VOICE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/moq}/voice.env"
cat >"$env_file" <<'EOF'
MOQ_URL=https://cdn.moq.pro/<project>?jwt=<worker token>
DEEPGRAM_API_KEY=<key>
OPENAI_API_KEY=<key>
CARTESIA_API_KEY=<key>
EOF
chmod 600 "$env_file"

just voice service-enable
just voice service-status
just voice service-logs
```

The installer prints the path to use for `voice.env`. To use another directory, export `VOICE_CONFIG_DIR` with its absolute path before running the commands above.

Run `sudo loginctl enable-linger "$USER"` once so the service starts at boot.

## Relay access

On a hosted relay, give the demo a project of its own with no public publish rule, so only callers holding a token can reach a call. moq.dev's `/voice` page mints each caller a short-lived token behind a bot check, rooted at the project, that publishes only under `viewer/voice/{id}.hang` and subscribes only under `voice/{id}.hang` and `voice/status`. Nobody else can listen to a call or speak into it.

The worker connects with a long-lived token for the whole demo, signed with a key on that project (re-sign it before it expires):

```bash
moq auth sign --key voice.jwk --root <project> --subscribe viewer/voice --publish voice --ttl 90d
```

Two project settings go with it:

- A public subscribe rule for `voice/status`, so the page shows capacity before a call.
- Any per-token session limit at `2 * VOICE_MAX_SESSIONS + 1` or more: the worker holds its own relay session plus two per call (the call transport and the observer that waits for the caller's audio).

## Checks

`just voice check` type-checks and runs unit tests without live provider keys or a GPU. Run `OPENAI_API_KEY=... just voice eval` for the opt-in prompt regression check.
