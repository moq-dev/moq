# [S] Complete rs/libmoq out-param UB sweep (20 &mut + 5 unguarded write sites)

## Goal

Eliminate all remaining uninitialized/misaligned C out-parameter UB in `rs/libmoq`, completing the sweep started by [#15130](https://github.com/moq-dev/moq/pull/15130) (`16a9bc1921`) across the 20 remaining `dst.as_mut()` / `&mut *out` sites and 5 unguarded `dst.write(...)` sites, verified with uninitialized-memory (`MaybeUninit::uninit()`) tests.

Non-goals: adding any new public C API to frozen `rs/libmoq` (bug-fix and memory-safety only per `rs/moq-ffi/AGENTS.md` and [c-retire.md](/quest/parked/c-retire.md)).

## Plan

Decided 2027-01-01 (maintainer, 24h PR audit `/quest-plan`): ✅ complete the remaining 20 `&mut T` + 5 unguarded `dst.write` out-param UB sites in `rs/libmoq` in `0.22.0` (rejected: leaving known Rust UB in shipped `rs/libmoq` while it remains in maintenance).

### Verified sites on `origin/main`

**20 `&mut T` (`dst.as_mut()` / `&mut *out`) sites on uninitialized/unaligned C out-params:**
- `rs/libmoq/src/api.rs`: `moq_error_protocol` (`:1449`), `moq_server_addr` (`:2261`), `moq_session_request_path` (`:2307`), `moq_session_request_query` (`:2323`), `moq_session_request_peer_implementation` (`:2341`), `moq_broadcast_request_path` (`:2658`), `moq_identity_text` (`:2978`), `moq_track_request_name` (`:4130`), `moq_group_request_start` (`:4235`), `moq_group_request_priority` (`:4251`), `moq_group_request_frame_start` (`:4270`), `moq_publish_group_start` (`:4362`), `moq_consume_video_config` (`:4836`), `moq_consume_catalog_section_at` (`:4950`), `moq_consume_catalog_section` (`:4976`), `moq_consume_datagram` (`:5490`), `moq_consume_json_value` (`:5616`).
- `rs/libmoq/src/encoder.rs`: `moq_audio_encoder_finish` (`:330`).
- `rs/libmoq/src/datagram.rs`: `moq_datagram_request_name` (`:163`), `moq_consume_datagrams_info` (`:223`).

**5 unguarded `if dst.is_null()` + `dst.write(...)` sites missing `ffi::out_ptr` alignment/wrap validation:**
- `rs/libmoq/src/api.rs`: `moq_consume_catalog_timestamp` (`:4787`), `moq_consume_video_enabled` (`:4855`), `moq_consume_audio_enabled` (`:4911`), `moq_consume_read` (`:5080`), `moq_consume_track_read` (`:5271`).

### Steps

1. **Migrate all 25 sites to `ffi::out_ptr` + raw pointer writes (`ptr::write` / `dst.write`):**
   - Replace every `dst.as_mut()` and `unsafe { &mut *out }` on C out-parameters with `ffi::out_ptr(dst)?` (checking null, alignment, and address-space wrap) and write the constructed value via raw pointer `write()`, matching `moq_consume_audio_config` (`api.rs:4892`), `moq_consume_json_window_event` (`api.rs:5587`), and `#15130`'s `bandwidth.rs`/`auth.rs` fixes.
   - Audit `rs/libmoq/src/` with a grep for `.as_mut()` and `&mut *` on FFI parameters to confirm zero out-param sites remain.
2. **Add regression tests & verify:**
   - Add Rust tests exercising representative out-param C entrypoints with `MaybeUninit::uninit().as_mut_ptr()` (with non-zero poison bytes for structs containing `bool`/enum fields) and misaligned/null pointers (returning invalid-argument error without UB).
   - Run `just rs fast libmoq` and `just ci`.

Public API: none. Wire: none.

## Related

- [moq-dev/moq#15130](https://github.com/moq-dev/moq/pull/15130) - fixed the first 3 `rs/libmoq` out-param UB sites in `bandwidth.rs` and `auth.rs`
- [Retire legacy C libmoq](/quest/parked/c-retire.md) - `rs/libmoq` remains bug-fix only until retired
