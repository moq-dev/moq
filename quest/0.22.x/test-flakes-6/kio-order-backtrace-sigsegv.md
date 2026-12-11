# [S] kio lock-order checker: backtrace capture segfaults debug binaries on macOS

## Goal

On macOS arm64, debug builds of the `moq` binary no longer die with SIGSEGV
inside the lock-order checker's backtrace capture, and `moq-cli`'s integration
tests pass under a loaded `just ci`. Add a check that fails before the fix.

## Plan

The lock-order checker from
[moq-dev/moq#10993](https://github.com/moq-dev/moq/pull/10993)
(`rs/kio/src/order.rs`, debug builds only) runs `Backtrace::force_capture()`
in `checked::record` for every lock-order edge it sees for the first time.
On 2026-12-11, four `moq` processes on one macOS arm64 host crashed there with
`EXC_BAD_ACCESS` (`KERN_INVALID_ADDRESS at 0x0`) in
`libunwind::CFI_Parser::parseFDEInstructions`, called from `_Unwind_Backtrace`
inside `std::backtrace::Backtrace::create`. The crashes came from `kio::channel`
reads of `moq_net::auth::State` and `origin_impl::Watched` on tokio worker
threads and the main thread. Three of them failed
`listen::listening_export_drains_publishers_on_sigterm`,
`listen::an_export_stage_ending_during_drain_waits_for_every_session`, and
`import::import_delivers_the_catalog_finish_at_eof` in `just ci` during
[moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666). The fourth
came from another checkout's build, so the crash is on `main`. The tests
pass when rerun alone.

Read the `.ips` reports in `~/Library/Logs/DiagnosticReports/moq-*.ips` to
find the frames. Then check whether the crash comes from unwinding concurrently
on several threads or from one particular frame's DWARF FDE, and fix that
cause. If capturing at every new edge can't be made safe, capture the
backtrace only when a cycle is reported: the report already captures the
current stack there, and an edge can keep its first call site's address
instead of a full backtrace.

Public API: none. Wire: none.
