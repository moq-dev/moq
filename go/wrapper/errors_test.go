package moq_test

import (
	"context"
	"errors"
	"fmt"
	"testing"

	"moq.dev/moq"
	ffi "moq.dev/moq-ffi/moq"
)

func TestStreamAbortProtocolDetails(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	track, err := broadcast.PublishTrack("errors", nil)
	if err != nil {
		t.Fatal(err)
	}
	producer, err := track.AppendGroup(moq.Frame{Timestamp: moq.Unscaled(0)})
	if err != nil {
		t.Fatal(err)
	}
	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}
	group, err := consumer.FetchGroup(ctx, "errors", 0, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := producer.Abort(); err != nil {
		t.Fatal(err)
	}
	_, err = group.ReadFrame(ctx)
	details, ok := moq.ProtocolErrorOf(err)
	if !ok || details.Scope != moq.ErrorScopeStream || details.Code != 1 || details.Kind != moq.ProtocolKindCancel {
		t.Fatalf("lost protocol details: %+v, %v", details, err)
	}
}

func TestErrorMessage(t *testing.T) {
	tests := []struct {
		err  error
		want string
	}{
		{ffi.NewMoqErrorClosed(), "closed"},
		{ffi.NewMoqErrorTransport("reset"), "transport: reset"},
		{ffi.NewMoqErrorProtocol(ffi.MoqProtocolError{
			Scope:   ffi.MoqErrorScopeStream,
			Code:    468,
			Kind:    ffi.MoqProtocolKindApp,
			Message: "gone",
		}), "gone"},
	}
	for _, test := range tests {
		if got := test.err.Error(); got != test.want {
			t.Errorf("Error() = %q, want %q", got, test.want)
		}
	}
}

// errorSentinels pairs each native error with its exported sentinel.
var errorSentinels = []struct {
	name     string
	err      error
	sentinel error
}{
	// A code that judges the request; ErrProtocol alone names none.
	{"Protocol", ffi.NewMoqErrorProtocol(ffi.MoqProtocolError{
		Scope: moq.ErrorScopeStream, Code: 0x33, Kind: moq.ProtocolKindNotFound, Message: "not found",
	}), moq.ErrProtocol},
	{"Internal", ffi.NewMoqErrorInternal(""), moq.ErrInternal},
	{"Transport", ffi.NewMoqErrorTransport(""), moq.ErrTransport},
	{"Media", ffi.NewMoqErrorMedia(""), moq.ErrMedia},
	{"Mux", ffi.NewMoqErrorMux(""), moq.ErrMux},
	{"JsonTrack", ffi.NewMoqErrorJsonTrack(""), moq.ErrJSONTrack},
	{"Audio", ffi.NewMoqErrorAudio(""), moq.ErrAudio},
	{"Video", ffi.NewMoqErrorVideo(""), moq.ErrVideo},
	{"Url", ffi.NewMoqErrorUrl(""), moq.ErrURL},
	{"TimeOverflow", ffi.NewMoqErrorTimeOverflow(), moq.ErrTimeOverflow},
	{"LogLevel", ffi.NewMoqErrorLogLevel(""), moq.ErrLogLevel},
	{"Task", ffi.NewMoqErrorTask(""), moq.ErrTask},
	{"Json", ffi.NewMoqErrorJson(""), moq.ErrJSON},
	{"Cancelled", ffi.NewMoqErrorCancelled(), moq.ErrCancelled},
	{"Closed", ffi.NewMoqErrorClosed(), moq.ErrClosed},
	{"Dropped", ffi.NewMoqErrorDropped(), moq.ErrDropped},
	{"Busy", ffi.NewMoqErrorBusy(), moq.ErrBusy},
	{"Connect", ffi.NewMoqErrorConnect(""), moq.ErrConnect},
	{"Bind", ffi.NewMoqErrorBind(""), moq.ErrBind},
	{"AlreadyResponded", ffi.NewMoqErrorAlreadyResponded(), moq.ErrAlreadyResponded},
	{"Codec", ffi.NewMoqErrorCodec(""), moq.ErrCodec},
	{"Unauthorized", ffi.NewMoqErrorUnauthorized(), moq.ErrUnauthorized},
	{"Forbidden", ffi.NewMoqErrorForbidden(), moq.ErrForbidden},
	{"Expired", ffi.NewMoqErrorExpired(), moq.ErrExpired},
	{"NotFound", ffi.NewMoqErrorNotFound(), moq.ErrNotFound},
	{"Unsupported", ffi.NewMoqErrorUnsupported(), moq.ErrUnsupported},
	{"UnsupportedConfig", ffi.NewMoqErrorUnsupportedConfig("description"), moq.ErrUnsupportedConfig},
	{"OutOfRange", ffi.NewMoqErrorOutOfRange("viewer"), moq.ErrOutOfRange},
	{"InvalidPrefix", ffi.NewMoqErrorInvalidPrefix(""), moq.ErrInvalidPrefix},
	{"InvalidIdentity", ffi.NewMoqErrorInvalidIdentity(""), moq.ErrInvalidIdentity},
	{"UnresolvableBroadcast", ffi.NewMoqErrorUnresolvableBroadcast(""), moq.ErrUnresolvableBroadcast},
	{"UnsupportedCatalog", ffi.NewMoqErrorUnsupportedCatalog(5), moq.ErrUnsupportedCatalog},
	{"AlreadyCommitted", ffi.NewMoqErrorAlreadyCommitted(), moq.ErrAlreadyCommitted},
	{"Log", ffi.NewMoqErrorLog(""), moq.ErrLog},
	{"Config", ffi.NewMoqErrorConfig(""), moq.ErrConfig},
}

func TestErrorSentinels(t *testing.T) {
	for _, test := range errorSentinels {
		t.Run(test.name, func(t *testing.T) {
			if !errors.Is(test.err, test.sentinel) {
				t.Fatalf("errors.Is(%v, %v) = false", test.err, test.sentinel)
			}
		})
	}
}

// A sentinel, bare or wrapped, classifies as the native error it stands for.
func TestSentinelsClassifyLikeNative(t *testing.T) {
	for _, test := range errorSentinels {
		t.Run(test.name, func(t *testing.T) {
			wantRetry, ok := moq.RetryOf(test.err)
			if !ok {
				t.Fatalf("RetryOf(%v) has no answer", test.err)
			}
			for _, err := range []error{test.sentinel, fmt.Errorf("wrap: %w", test.sentinel)} {
				if got, want := moq.IsAuth(err), moq.IsAuth(test.err); got != want {
					t.Errorf("IsAuth(%v) = %v, want %v", err, got, want)
				}
				if got, want := moq.IsShutdown(err), moq.IsShutdown(test.err); got != want {
					t.Errorf("IsShutdown(%v) = %v, want %v", err, got, want)
				}
				if got, ok := moq.RetryOf(err); !ok || got != wantRetry {
					t.Errorf("RetryOf(%v) = %v, %v, want %v", err, got, ok, wantRetry)
				}
			}
		})
	}
}

func TestUnrelatedErrorsAreUnclassified(t *testing.T) {
	var typedNil *moq.Error
	for _, err := range []error{nil, typedNil, context.Canceled, errors.New("closed")} {
		if moq.IsAuth(err) || moq.IsShutdown(err) {
			t.Errorf("%T classified as a moq error", err)
		}
		if _, ok := moq.RetryOf(err); ok {
			t.Errorf("%T has a retry answer", err)
		}
	}
}

func TestSessionLimitProtocolKind(t *testing.T) {
	err := ffi.NewMoqErrorProtocol(ffi.MoqProtocolError{
		Scope: moq.ErrorScopeSession, Code: 7, Kind: moq.ProtocolKindTooManyRequests, Message: "request limit",
	})
	details, ok := moq.ProtocolErrorOf(err)
	if !ok || details.Kind != moq.ProtocolKindTooManyRequests || moq.IsAuth(err) {
		t.Fatalf("session limit lost its kind: %+v, %v", details, err)
	}
}

func TestExpiredIsAuth(t *testing.T) {
	err := ffi.NewMoqErrorProtocol(ffi.MoqProtocolError{
		Scope: moq.ErrorScopeSession, Code: 0x18, Kind: moq.ProtocolKindExpired, Message: "expired",
	})
	if !moq.IsAuth(err) {
		t.Fatalf("expired credentials are not an auth error: %v", err)
	}
	if !moq.IsAuth(ffi.NewMoqErrorExpired()) {
		t.Fatal("an expired request token is not an auth error")
	}
}

func TestTrackRevocationIsAuth(t *testing.T) {
	err := ffi.NewMoqErrorProtocol(ffi.MoqProtocolError{
		Scope: moq.ErrorScopeStream, Code: 0x3b, Kind: moq.ProtocolKindUnauthorized, Message: "unauthorized",
	})
	if !moq.IsAuth(err) {
		t.Fatalf("a track revocation is not an auth error: %v", err)
	}
}

// RetryOf finds the moq error in a wrapped chain and answers false for any other error.
func TestRetryOf(t *testing.T) {
	tests := []struct {
		err  error
		want moq.Retry
	}{
		{fmt.Errorf("read: %w", ffi.NewMoqErrorDropped()), moq.RetrySame},
		{ffi.NewMoqErrorBusy(), moq.RetrySame},
		{ffi.NewMoqErrorNotFound(), moq.RetryNever},
	}
	for _, test := range tests {
		if got, ok := moq.RetryOf(test.err); !ok || got != test.want {
			t.Errorf("RetryOf(%v) = %v, %v, want %v", test.err, got, ok, test.want)
		}
	}
	if _, ok := moq.RetryOf(context.Canceled); ok {
		t.Fatal("a non-moq error has a retry answer")
	}
}

func TestShutdownIsCancelledOrClosed(t *testing.T) {
	if !moq.IsShutdown(fmt.Errorf("read: %w", ffi.NewMoqErrorClosed())) {
		t.Fatal("a wrapped Closed is not a shutdown")
	}
	if !moq.IsShutdown(ffi.NewMoqErrorCancelled()) {
		t.Fatal("Cancelled is not a shutdown")
	}
	if moq.IsShutdown(ffi.NewMoqErrorBusy()) || moq.IsShutdown(context.Canceled) {
		t.Fatal("a failure counted as a shutdown")
	}
}
