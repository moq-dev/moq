package moq_test

import (
	"context"
	"errors"
	"net"
	"sync"
	"testing"
	"time"

	"moq.dev/moq"
)

// reconnectTimeout bounds the relay-restart test; its backoff floor is 50ms, so
// even a slow CI machine reconnects well inside this.
const reconnectTimeout = 30 * time.Second

func ptr[T any](v T) *T { return &v }

// relay is a local MoQ server plus the sessions it accepted, so a test can drop
// both the way a fleet deploy does and bring a replacement up on the same port.
type relay struct {
	server   *moq.Server
	addr     string
	versions []string

	mu       sync.Mutex
	sessions []*moq.Session
}

// startRelay binds a relay at addr (an ephemeral loopback port when addr is
// host:0), accepting versions (every default one when empty), and accepts
// sessions until ctx ends. Every session shares one proxy origin, so one
// client's broadcast reaches another. Close releases the socket before it
// returns, so a restart reuses the port with no retry.
func startRelay(t *testing.T, ctx context.Context, addr string, versions ...string) *relay {
	t.Helper()

	origin := moq.NewOriginProducerWithConfig(moq.OriginConfig{Proxy: true})
	server, err := moq.Listen(ctx, addr, moq.WithTLSGenerate("localhost"), moq.WithServerVersions(versions...),
		moq.WithServerPublishOrigin(origin), moq.WithServerConsumeOrigin(origin))
	if err != nil {
		t.Fatalf("relay did not bind %s: %v", addr, err)
	}

	r := &relay{server: server, addr: server.LocalAddr(), versions: versions}
	go func() {
		for req, err := range server.All(ctx) {
			if err != nil {
				return
			}
			session, err := req.Accept(ctx, nil, nil)
			if err != nil {
				continue
			}
			r.mu.Lock()
			r.sessions = append(r.sessions, session)
			r.mu.Unlock()
			// Hold the session until it closes, like Server.Serve does.
			go func() { _ = session.Closed(ctx) }()
		}
	}()
	return r
}

// restart drops every session and the listener, then binds a fresh relay on the
// same port: the client-visible shape of a fleet deploy.
func (r *relay) restart(t *testing.T, ctx context.Context) *relay {
	t.Helper()

	r.mu.Lock()
	for _, session := range r.sessions {
		session.Cancel(0)
	}
	r.sessions = nil
	r.mu.Unlock()

	_ = r.server.Close()
	return startRelay(t, ctx, r.addr, r.versions...)
}

// dialWorker connects as a Worker would: automatic reconnects with fast retries
// that never give up, against a relay with a self-signed certificate, offering
// versions (every default one when empty).
func dialWorker(t *testing.T, ctx context.Context, url string, versions ...string) *moq.Client {
	t.Helper()

	client, err := moq.Dial(ctx, url, moq.ClientConfig{
		Versions: versions,
		TLS:      moq.ClientTLS{Insecure: true},
		Backoff: moq.Backoff{
			Initial: ptr(50 * time.Millisecond),
			Max:     ptr(time.Second),
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	return client
}

// waitConnects blocks until the session reports at least want connections, proving
// the worker redialed rather than just reusing the transport.
func waitConnects(t *testing.T, ctx context.Context, session *moq.Session, want uint64) {
	t.Helper()

	state := session.State()
	for state.Connects < want {
		var err error
		state, err = session.StateChanged(ctx, state.Revision)
		if err != nil {
			t.Fatalf("wait connects: %v", err)
		}
	}
}

// awaitAnnouncement drains announcements until path is present, returning its route.
func awaitAnnouncement(t *testing.T, ctx context.Context, announced *moq.AnnounceConsumer, path string) moq.RouteInfo {
	t.Helper()

	for {
		event, err := announced.Next(ctx)
		if err != nil {
			t.Fatalf("waiting for %q: %v", path, err)
		}
		if event == nil {
			t.Fatalf("announcement stream ended before %q", path)
		}
		if ann, ok := event.(moq.AnnounceEventPresent); ok && ann.Announce.Prefix == path {
			return ann.Announce.Route
		}
	}
}

// Close releases the listening socket before it returns, so the same address
// binds again on the first try. A retry here would hide the async teardown the
// restart above relies on.
func TestServerCloseReleasesPort(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), reconnectTimeout)
	defer cancel()

	first, err := moq.Listen(ctx, "127.0.0.1:0", moq.WithTLSGenerate("localhost"))
	if err != nil {
		t.Fatal(err)
	}
	addr := first.LocalAddr()
	if err := first.Close(); err != nil {
		t.Fatal(err)
	}

	// No retry: the port is already free.
	second, err := moq.Listen(ctx, addr, moq.WithTLSGenerate("localhost"))
	if err != nil {
		t.Fatalf("rebind %s: %v", addr, err)
	}
	defer func() { _ = second.Close() }()
}

// The server's QUIC config reaches the native side, which refuses a keylog without
// SSLKEYLOGFILE, and a negative duration is refused before the converter panics on it.
func TestListenQUICConfig(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), reconnectTimeout)
	defer cancel()
	t.Setenv("SSLKEYLOGFILE", "")

	server, err := moq.Listen(ctx, "127.0.0.1:0", moq.WithTLSGenerate("localhost"), moq.WithServerQUIC(moq.QUICConfig{Keylog: false}))
	if err != nil {
		t.Fatal(err)
	}
	_ = server.Close()

	if _, err := moq.Listen(ctx, "127.0.0.1:0", moq.WithTLSGenerate("localhost"), moq.WithServerQUIC(moq.QUICConfig{Keylog: true})); !errors.Is(err, moq.ErrConfig) {
		t.Fatalf("keylog without SSLKEYLOGFILE: got %v, want ErrConfig", err)
	}
	if _, err := moq.Listen(ctx, "127.0.0.1:0", moq.WithServerQUIC(moq.QUICConfig{IdleTimeout: ptr(-time.Millisecond)})); err == nil {
		t.Fatal("a negative idle timeout was accepted")
	}
}

// A Go worker survives a relay restart the way a libmoq worker does: the session
// redials with backoff, the publisher re-announces its broadcast to the fresh
// relay, and the subscriber's subscription receives frames again. The connect count
// pairs with Status so a worker can log each reconnect.
func TestReconnectAcrossRelayRestart(t *testing.T) {
	reconnectAcrossRelayRestart(t)
}

// TestReconnectAcrossRelayRestart over moq-lite-07, where the relay forwards one
// session's broadcast to another only because its origin is a proxy.
func TestReconnectAcrossRelayRestartLite07(t *testing.T) {
	reconnectAcrossRelayRestart(t, "moq-lite-07-wip")
}

func reconnectAcrossRelayRestart(t *testing.T, versions ...string) {
	ctx, cancel := context.WithTimeout(context.Background(), reconnectTimeout)
	defer cancel()

	current := startRelay(t, ctx, "127.0.0.1:0", versions...)
	url := "https://" + current.addr

	// Publisher: a continuous track keeps a frame available on the far side of
	// the restart, since an unwatched live track drops what it writes.
	publisher := dialWorker(t, ctx, url, versions...)
	defer publisher.Close()

	route, err := publisher.Route("live", moq.RouteOptions{Hidden: true})
	if err != nil {
		t.Fatal(err)
	}
	defer route.Cancel()
	broadcast := route.Broadcast()
	defer broadcast.Close()

	track, err := broadcast.PublishTrack("data", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	defer track.Finish()
	if err := route.Announce(); err != nil {
		t.Fatal(err)
	}

	// Subscriber: finds the broadcast and reads a frame before the restart, so
	// the post-restart read proves delivery resumed rather than never started.
	subscriber := dialWorker(t, ctx, url, versions...)
	defer subscriber.Close()

	announced, err := subscriber.Announced(moq.AnnounceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer announced.Cancel()

	first := awaitAnnouncement(t, ctx, announced, "live")

	before, err := subscriber.Request(ctx, "live", nil)
	if err != nil {
		t.Fatal(err)
	}
	trackConsumer, err := before.SubscribeTrack(ctx, "data", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer trackConsumer.Cancel()

	// Each write starts a new group, which a live subscription receives as the latest.
	if err := track.WriteFrame(moq.Frame{Payload: []byte("before"), Timestamp: ts(0)}); err != nil {
		t.Fatal(err)
	}
	if frame, err := trackConsumer.ReadFrame(ctx); err != nil || frame == nil {
		t.Fatalf("frame before restart: frame=%+v err=%v", frame, err)
	}
	// Dial returned once the relay accepted each session, so the drop below redials.
	if state := subscriber.Session().State(); !isConnected(state) {
		t.Fatalf("not serving before any drop: %+v", state)
	}
	if version := subscriber.Session().Stats().Version; version == nil || *version == "" {
		t.Fatal("a live session must report its negotiated version")
	}

	// Drop every session and the listener, then bind a replacement on the same
	// port: a deploy, with an origin the replacement has never seen.
	current = current.restart(t, ctx)
	defer func() { _ = current.server.Close() }()

	// Both workers observe the reconnect and advance their connect count past the first.
	waitConnects(t, ctx, publisher.Session(), 2)
	waitConnects(t, ctx, subscriber.Session(), 2)
	// The connect that advanced the count also left the drop's reason behind.
	if state := subscriber.Session().State(); !isConnected(state) {
		t.Fatalf("not serving after reconnect: %+v", state)
	}

	// The publisher re-announces the broadcast the fresh relay never saw. A minted
	// identity (moq-lite-06) is the session's, so it arrives as a new route; the
	// route's own identity (moq-lite-07) is one stream across the restart, so the
	// announcement rides out the gap and the request below waits for the route.
	if first.Identity.IsMinted() {
		awaitAnnouncement(t, ctx, announced, "live")
	}

	// The subscriber resolves the re-announced broadcast again and receives
	// frames, which is how a worker follows a relay restart: the old handle's
	// broadcast closed with its source, and the announcement is what re-anchors.
	after, err := subscriber.Request(ctx, "live", nil)
	if err != nil {
		t.Fatal(err)
	}
	resumed, err := after.SubscribeTrack(ctx, "data", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer resumed.Cancel()

	if err := track.WriteFrame(moq.Frame{Payload: []byte("after"), Timestamp: ts(1)}); err != nil {
		t.Fatal(err)
	}
	frame, err := resumed.ReadFrame(ctx)
	if err != nil {
		t.Fatalf("frame after restart: %v", err)
	}
	if frame == nil {
		t.Fatal("frame after restart: nil")
	}
}

// The WebSocket fallback knobs reach the native client: a QUIC-only dial with
// no head start still connects, and a negative delay fails Dial instead of
// wrapping into an enormous one.
func TestDialWebSocketOptions(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), reconnectTimeout)
	defer cancel()

	r := startRelay(t, ctx, "127.0.0.1:0")
	defer r.server.Close()

	url := "https://" + r.addr
	client, err := moq.Dial(ctx, url, moq.ClientConfig{
		TLS:       moq.ClientTLS{Insecure: true},
		WebSocket: moq.WebSocketConfig{Enabled: ptr(false), Delay: ptr(time.Duration(0))},
	})
	if err != nil {
		t.Fatal(err)
	}
	_ = client.Close()

	if _, err := moq.Dial(ctx, url, moq.ClientConfig{WebSocket: moq.WebSocketConfig{Delay: ptr(-time.Millisecond)}}); err == nil {
		t.Fatal("negative websocket delay dialed")
	}
}

// Every connection knob reaches the native client and the dial still connects,
// and a negative duration fails Dial instead of wrapping into an enormous one.
func TestDialConnectionOptions(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), reconnectTimeout)
	defer cancel()

	r := startRelay(t, ctx, "127.0.0.1:0")
	defer r.server.Close()

	if len(moq.Versions()) == 0 {
		t.Fatal("no versions offered")
	}

	url := "https://" + r.addr
	client, err := moq.Dial(ctx, url, moq.ClientConfig{
		TLS:             moq.ClientTLS{Insecure: true, HostName: "localhost"},
		Versions:        moq.Versions(),
		Timeout:         ptr(5 * time.Second),
		Race:            ptr(time.Duration(0)),
		ResolutionDelay: ptr(time.Duration(0)),
		QUIC: moq.QUICConfig{
			IdleTimeout:       ptr(5 * time.Second),
			GSO:               ptr(false),
			MTUDiscovery:      ptr(true),
			CongestionControl: moq.CubicCongestionControl(),
		},
		WebSocket: moq.WebSocketConfig{Enabled: ptr(false)},
	})
	if err != nil {
		t.Fatal(err)
	}
	_ = client.Close()

	if _, err := moq.Dial(ctx, url, moq.ClientConfig{QUIC: moq.QUICConfig{IdleTimeout: ptr(-time.Millisecond)}}); err == nil {
		t.Fatal("negative idle timeout dialed")
	}
}

// A first dial that reaches no session fails Dial itself rather than retrying.
func TestDialFailsOnFirstDial(t *testing.T) {
	silent, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer silent.Close()
	ctx, cancel := context.WithTimeout(context.Background(), reconnectTimeout)
	defer cancel()
	_, err = moq.Dial(ctx, "https://"+silent.LocalAddr().String(), moq.ClientConfig{
		Bind:      "127.0.0.1:0",
		Timeout:   ptr(100 * time.Millisecond),
		TLS:       moq.ClientTLS{Insecure: true},
		WebSocket: moq.WebSocketConfig{Enabled: ptr(false)},
	})
	if !errors.Is(err, moq.ErrConnect) {
		t.Fatalf("Dial = %v, want ErrConnect", err)
	}
}

// State waiters are independent: cancelling one leaves the session and another observer
// live, and a wait at the terminal revision reports how the session ended.
func TestSessionStateWaiters(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), reconnectTimeout)
	defer cancel()
	r := startRelay(t, ctx, "127.0.0.1:0")
	defer r.server.Close()
	client, err := moq.Dial(ctx, "https://"+r.addr, moq.ClientConfig{
		TLS:  moq.ClientTLS{Insecure: true},
		Once: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	session := client.Session()
	state := session.State()
	if !isConnected(state) || state.Connects != 1 {
		t.Fatalf("state after Dial: %+v", state)
	}
	canceled, stop := context.WithCancel(ctx)
	stop()
	if _, err := session.StateChanged(canceled, state.Revision); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled waiter: %v", err)
	}
	session.Cancel(0)
	for {
		if _, ok := state.Phase.(moq.ConnectionPhaseClosed); ok {
			break
		}
		if state, err = session.StateChanged(ctx, state.Revision); err != nil {
			t.Fatalf("independent waiter: %v", err)
		}
	}
	if phase := state.Phase.(moq.ConnectionPhaseClosed); phase.Failure != nil {
		t.Fatalf("a local close reports a failure: %v", phase.Failure)
	}
	// The terminal revision never changes again, so a wait there reports the close.
	if _, err := session.StateChanged(ctx, state.Revision); err == nil {
		t.Fatal("terminal waiter returned no error")
	}
}

// isConnected reports whether a session serves with a negotiated version.
func isConnected(state moq.ConnectionState) bool {
	phase, ok := state.Phase.(moq.ConnectionPhaseConnected)
	return ok && phase.Version != ""
}
