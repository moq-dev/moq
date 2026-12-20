package moq_test

import (
	"context"
	"errors"
	"reflect"
	"strings"
	"testing"
	"time"

	"moq.dev/moq"
)

// awaitGrant follows session's grant until it reports want.
func awaitGrant(t *testing.T, ctx context.Context, session *moq.Session, want moq.Grant) {
	t.Helper()

	grants := session.Grants()
	defer grants.Cancel()
	got := grants.Grant()
	for got == nil || !reflect.DeepEqual(*got, want) {
		var err error
		if got, err = grants.Changed(ctx); err != nil {
			t.Fatalf("grant = %+v, want %+v: %v", got, want, err)
		}
	}
}

// Both sides read the grant their peer gave them, and a peer that verifies no
// tokens of its own refuses another one as unsupported.
func TestSessionAuthReadsTheGrant(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	const version = "moq-lite-07"
	server, err := moq.Listen(ctx, moq.ServerConfig{Bind: "127.0.0.1:0", Versions: []string{version}, TLS: moq.ServerTLS{Generate: []string{"localhost"}}})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()

	accepted := make(chan *moq.Session, 1)
	implementation := make(chan *string, 1)
	go func() {
		req, err := server.Accept(ctx)
		if err != nil || req == nil {
			return
		}
		// The wrapper names itself ahead of moq-ffi, so a server can tell bindings apart.
		implementation <- req.PeerImplementation()
		session, err := req.Accept(ctx, nil, nil)
		if err != nil {
			return
		}
		accepted <- session
	}()

	client, err := moq.Dial(ctx, "https://"+server.LocalAddr(), moq.ClientConfig{
		TLS:            moq.ClientTLS{Insecure: true},
		Versions:       []string{version},
		Once:           true,
		Implementation: "authtest/1",
		Tokens:         []string{"setup"},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()

	select {
	case got := <-implementation:
		if got == nil || !strings.HasPrefix(*got, "authtest/1 moq-go/") {
			t.Fatalf("peer implementation = %v, want the caller's token ahead of moq-go/", got)
		}
	case <-ctx.Done():
		t.Fatal("no request")
	}

	everything := moq.Grant{Publish: []string{""}, Subscribe: []string{""}}
	awaitGrant(t, ctx, client.Session(), everything)

	var session *moq.Session
	select {
	case session = <-accepted:
	case <-ctx.Done():
		t.Fatal("no session accepted")
	}
	defer session.Cancel(0)
	awaitGrant(t, ctx, session, everything)
	if session.Tokens() != nil {
		t.Fatal("an accepted session presents no tokens")
	}

	tokens := client.Session().Tokens()
	if _, err := tokens.Watch(""); !errors.Is(err, moq.ErrConfig) {
		t.Fatalf("empty token: %v", err)
	}
	setup, err := tokens.Watch("setup")
	if err != nil {
		t.Fatal(err)
	}
	extra, err := tokens.Watch("extra")
	if err != nil {
		t.Fatal(err)
	}
	late, err := tokens.Watch("extra")
	if err != nil {
		t.Fatal(err)
	}
	all, err := tokens.Watch("all")
	if err != nil {
		t.Fatal(err)
	}
	if got := all.Status(); got.Verdict != (moq.TokenVerdictPending{}) {
		t.Fatalf("all status = %+v", got)
	}
	if got := extra.Status(); got.Verdict != (moq.TokenVerdictPending{}) || got.Grant != nil {
		t.Fatalf("unconfigured token = %+v", got)
	}
	if err := tokens.Set("setup", "extra"); err != nil {
		t.Fatal(err)
	}
	if err := tokens.Answered(ctx); !errors.Is(err, moq.ErrUnsupported) {
		t.Fatalf("answered = %v, want ErrUnsupported", err)
	}
	denied, err := extra.Changed(ctx)
	refused, ok := denied.Verdict.(moq.TokenVerdictRefused)
	if err != nil || !ok || !errors.Is(refused.Error, moq.ErrUnsupported) || denied.Grant != nil {
		t.Fatalf("extra = %+v, %v", denied, err)
	}
	setup.Cancel()
	if got, err := setup.Changed(ctx); got != (moq.TokenStatus{}) || !errors.Is(err, moq.ErrCancelled) {
		t.Fatalf("cancelled watch: %v", err)
	}
	if got := setup.Status(); got.Verdict != (moq.TokenVerdictGranted{}) || !reflect.DeepEqual(got.Grant, &everything) {
		t.Fatalf("connection token = %+v", got)
	}
	grants := client.Session().Grants()
	defer grants.Cancel()
	if got := grants.Grant(); got == nil || !reflect.DeepEqual(*got, everything) {
		t.Fatalf("grant after a refusal = %+v", got)
	}
	for got, err := range grants.All(ctx) {
		if err != nil || got == nil || !reflect.DeepEqual(*got, everything) {
			t.Fatalf("grant All = %+v, %v", got, err)
		}
		break
	}
	// All yields an update and then ends cleanly when the session shuts down.
	type tokenEvent struct {
		status moq.TokenStatus
		err    error
	}
	events := make(chan tokenEvent, 3)
	done := make(chan struct{})
	go func() {
		defer close(done)
		for status, err := range all.All(ctx) {
			events <- tokenEvent{status: status, err: err}
		}
	}()
	first := <-events
	if first.err != nil || first.status.Verdict != (moq.TokenVerdictPending{}) {
		t.Fatalf("all initial status = %+v, %v", first.status, first.err)
	}
	if err := tokens.Set("all", "extra"); err != nil {
		t.Fatal(err)
	}
	second := <-events
	if second.err != nil {
		t.Fatalf("all updated status = %+v, %v", second.status, second.err)
	}
	client.Session().Cancel(0)
	select {
	case <-done:
	case <-ctx.Done():
		t.Fatal("token iterator did not stop")
	}
	// Start the loop after the answer.
	current := late.Status()
	if _, ok := current.Verdict.(moq.TokenVerdictRefused); !ok {
		t.Fatal("expected the current refusal")
	}
	if _, err := late.Changed(ctx); err != nil {
		t.Fatalf("consume refusal: %v", err)
	}
	client.Session().Cancel(0)
	if got, err := late.Changed(ctx); !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("closed watch: %+v, %v", got, err)
	}
}

// A credential is answered by the peer, names a route and a claim, and cancels.
func TestSessionCredentialLifecycle(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	const version = "moq-lite-07"
	server, err := moq.Listen(ctx, moq.ServerConfig{Bind: "127.0.0.1:0", Versions: []string{version}, TLS: moq.ServerTLS{Generate: []string{"localhost"}}})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()

	accepted := make(chan *moq.Session, 1)
	go func() {
		req, err := server.Accept(ctx)
		if err != nil || req == nil {
			return
		}
		session, err := req.Accept(ctx, nil, nil)
		if err != nil {
			return
		}
		accepted <- session
	}()

	client, err := moq.Dial(ctx, "https://"+server.LocalAddr(), moq.ClientConfig{
		TLS:      moq.ClientTLS{Insecure: true},
		Versions: []string{version},
		Once:     true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	select {
	case session := <-accepted:
		defer session.Cancel(0)
	case <-ctx.Done():
		t.Fatal("no session accepted")
	}

	session := client.Session()
	if _, err := session.Credential(""); !errors.Is(err, moq.ErrConfig) {
		t.Fatalf("empty token = %v, want ErrConfig", err)
	}
	credential, err := session.Credential("extra")
	if err != nil {
		t.Fatal(err)
	}
	// The server verifies no tokens of its own, so it refuses this one.
	if err := credential.Answered(ctx); !errors.Is(err, moq.ErrUnsupported) {
		t.Fatalf("answered = %v, want ErrUnsupported", err)
	}

	route, err := session.Publish().Route("room/x", moq.RouteOptions{Hidden: true})
	if err != nil {
		t.Fatal(err)
	}
	defer route.Cancel()
	claim, err := session.Publish().Claim("live", moq.RouteOptions{Hidden: true})
	if err != nil {
		t.Fatal(err)
	}
	defer claim.Cancel()
	for _, set := range []func(*moq.Credential) error{route.SetAuth, claim.SetAuth} {
		if err := set(credential); err != nil {
			t.Fatal(err)
		}
		if err := set(nil); err != nil {
			t.Fatal(err)
		}
	}

	credential.Cancel()
	if err := credential.Answered(ctx); !errors.Is(err, moq.ErrCancelled) {
		t.Fatalf("answered after cancel = %v, want ErrCancelled", err)
	}
	for _, set := range []func(*moq.Credential) error{route.SetAuth, claim.SetAuth} {
		if err := set(credential); !errors.Is(err, moq.ErrCancelled) {
			t.Fatalf("set_auth with a cancelled credential = %v, want ErrCancelled", err)
		}
	}
}
