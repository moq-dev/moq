import 'package:moq_ffi/moq_ffi.dart';

/// Whether asking again can succeed after an error: `same`, `reroute`, or
/// `never`; see [MoqExceptionChecks.retry].
typedef Retry = MoqRetry;

/// Classifies a [MoqException] the way every binding does.
extension MoqExceptionChecks on MoqException {
  /// True for `CancelledMoqException` and `ClosedMoqException`, which arise
  /// from graceful shutdown rather than actual failures.
  bool get isShutdown => moqErrorIsShutdown(err: this);

  /// True for HTTP 401/403, an expired or malformed token, a protocol
  /// Unauthorized or Expired session close, and a track revocation. Unlike a
  /// transport failure, retrying without new credentials won't help, so
  /// surface these rather than reconnect.
  bool get isAuth => moqErrorIsAuth(err: this);

  /// Whether asking again can succeed: [Retry.same] from the same source (its
  /// connection dropped, a call was busy, or a producer was dropped
  /// unfinished), [Retry.reroute] only through another route, or [Retry.never]
  /// because the answer judged the request itself.
  Retry get retry => moqErrorRetry(err: this);
}
