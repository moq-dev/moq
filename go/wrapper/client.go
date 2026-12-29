package moq

import (
	"context"
	"fmt"
	"runtime/debug"
	"strings"
	"sync"
	"time"

	ffi "moq.dev/moq-ffi/moq"
	"moq.dev/moq/internal/bridge"
)

// implementation is this module's product token, which its sessions advertise
// ahead of moq-ffi's. The module version comes from the build info Go embeds in
// every binary; a source-tree build, which has none, reports dev.
var implementation = func() string {
	version := "dev"
	if info, ok := debug.ReadBuildInfo(); ok {
		for _, module := range append([]*debug.Module{&info.Main}, info.Deps...) {
			if module.Path == "moq.dev/moq" && module.Replace == nil && strings.HasPrefix(module.Version, "v") {
				version = strings.TrimPrefix(module.Version, "v")
			}
		}
	}
	return "moq-go/" + version
}()

// productTokens is the caller's product tokens, if any, then this module's.
func productTokens(prefix string) *string {
	tokens := implementation
	if prefix != "" {
		tokens = prefix + " " + implementation
	}
	return &tokens
}

// bound converts the frozen Go wrapper's duration plus unlimited pair to the
// enum used by the current FFI. Keeping the pair here preserves source
// compatibility for the wrapper while ensuring the native API sees one value.
func bound(value *time.Duration, unlimited bool, name string) (ffi.MoqBound, error) {
	if err := bridge.NonNegative(value, name); err != nil {
		return nil, err
	}
	if value != nil && unlimited {
		return nil, ffi.NewMoqErrorConfig(fmt.Sprintf("%s and %s_unlimited are mutually exclusive", name, name))
	}
	if unlimited {
		return ffi.MoqBoundUnlimited{}, nil
	}
	if value != nil {
		return ffi.MoqBoundDuration{Value: *value}, nil
	}
	return ffi.MoqBoundDefault{}, nil
}

func sessionOrigins(publish, consume *OriginProducer) ffi.MoqSessionOrigins {
	if publish != nil && consume != nil && publish.inner == consume.inner {
		return ffi.MoqSessionOriginsShared{Origin: publish.inner}
	}
	return ffi.MoqSessionOriginsSeparate{
		Publish: optionalOrigin(publish),
		Consume: optionalOrigin(consume),
	}
}

func optionalOrigin(origin *OriginProducer) **ffi.MoqOriginProducer {
	if origin == nil {
		return nil
	}
	return &origin.inner
}

// ClientConfig configures a client created with Dial, mirroring moq-ffi's
// MoqClientConfig. The zero value dials with the native defaults: an empty
// string, a zero MaxStreams, or a nil pointer keeps each one.
type ClientConfig struct {
	// Bind is the local UDP address to bind, e.g. "0.0.0.0:0". Empty binds an
	// ephemeral dual-stack port.
	Bind string
	// Versions restricts the protocol versions offered, most preferred first,
	// spelled like "moq-lite-03". Empty offers every supported version, which
	// the Versions function lists.
	Versions []string
	// Tokens are the credentials every dial presents. A caller-configured URL
	// carrying ?jwt= cannot be combined with a non-empty list. The first is the
	// connection credential, and each other one widens the session's grant. A
	// peer-supplied GOAWAY redirect's own non-empty ?jwt= is the connection
	// credential instead, and then every token rides AUTH. Replace them with
	// Session.Tokens.
	Tokens []string
	// Timeout bounds one connect, dial and handshake together. Nil uses 30s, and
	// zero is refused.
	Timeout *time.Duration
	// TimeoutUnlimited waits forever for a connect instead. Refused with Timeout set.
	TimeoutUnlimited bool
	// Race is the Happy Eyeballs stagger: how long before the next resolved
	// address is also dialed. Zero dials every address at once.
	Race *time.Duration
	// ResolutionDelay is how long IPv4 waits for the full DNS answer before
	// dialing alone (Happy Eyeballs).
	ResolutionDelay *time.Duration
	// TLS sets certificate trust and the mTLS identity.
	TLS ClientTLS
	// QUIC tunes the QUIC transport; the WebSocket fallback takes only its
	// MaxStreams, IdleTimeout, IdleTimeoutUnlimited, and PingInterval.
	QUIC QUICConfig
	// WebSocket configures the fallback raced against QUIC for http(s) URLs.
	WebSocket WebSocketConfig
	// Once dials a single time instead of redialing with Backoff whenever the
	// transport drops, so the transport's close ends the session.
	Once bool
	// Backoff paces the automatic reconnect.
	Backoff Backoff
	// Publish is the origin whose broadcasts are published to the remote.
	// Publish and Consume are retained for source compatibility. With neither
	// set, the directions are isolated and each gets its own native origin.
	Publish *OriginProducer
	// Consume is the origin that receives broadcasts consumed from the remote.
	Consume *OriginProducer
	// Implementation is your own space-separated "name/version" product tokens,
	// advertised in SETUP ahead of this module's, like "myapp/1.2".
	Implementation string
}

// ClientTLS is the certificate trust and mTLS identity for a ClientConfig.
type ClientTLS struct {
	// Insecure skips certificate verification. Local development only.
	Insecure bool
	// Roots are PEM root certificate files to trust instead of the platform roots.
	Roots []string
	// SystemRoots is whether to also trust the platform roots. Nil trusts them
	// only when Roots is empty.
	SystemRoots *bool
	// Fingerprints pins the peer to one of these hex SHA-256 certificate
	// fingerprints, such as Server.CertFingerprints reports.
	Fingerprints []string
	// Cert is the path to a PEM certificate chain to present for mTLS. Pair with Key.
	Cert string
	// Key is the path to a PEM private key to present for mTLS. Pair with Cert.
	Key string
	// HostName is the server name to verify the certificate against (SNI)
	// instead of the URL's host, so a relay can be dialed by IP.
	HostName string
}

// QUICConfig tunes the QUIC transport of a client (ClientConfig.QUIC) or server
// (ServerConfig.QUIC). Zero and nil fields leave the choice to the library or backend.
type QUICConfig struct {
	// MaxStreams caps the concurrent QUIC streams the peer may open toward this
	// connection, and those this end opens; zero keeps the default. MoQ opens a stream per group, and for
	// a subscriber those arrive from the peer, so an endpoint subscribing to
	// many tracks wants this raised.
	MaxStreams uint64
	// IdleTimeout is how long an idle connection survives before it is dropped.
	// Nil keeps each transport's own default, which IdleTimeoutDefaults reports; set,
	// it governs the WebSocket fallback too. Zero is refused.
	IdleTimeout *time.Duration
	// IdleTimeoutUnlimited never drops an idle connection locally; the peer's idle
	// timeout still applies. Refused with IdleTimeout set.
	IdleTimeoutUnlimited bool
	// PingInterval is how long the peer may go unheard before a PING probes it.
	// Nil derives it from the effective idle timeout, and zero is refused.
	PingInterval *time.Duration
	// GSO toggles UDP generic segmentation offload, which batches sends into one syscall.
	GSO *bool
	// MTUDiscovery toggles path MTU discovery.
	MTUDiscovery *bool
	// CongestionControl picks the congestion control algorithm; nil runs KBR.
	CongestionControl *CongestionControl
	// Qlog is a directory, which must exist, to write qlog traces into.
	Qlog string
	// Keylog writes TLS session secrets to the file SSLKEYLOGFILE names, for
	// decrypting a capture. Without SSLKEYLOGFILE, Dial or Listen fails.
	Keylog bool
}

func (q QUICConfig) ffi() (ffi.MoqQuicConfig, error) {
	idle, err := bound(q.IdleTimeout, q.IdleTimeoutUnlimited, "QUIC idle timeout")
	if err != nil {
		return ffi.MoqQuicConfig{}, err
	}
	if err := bridge.NonNegative(q.PingInterval, "QUIC ping interval"); err != nil {
		return ffi.MoqQuicConfig{}, err
	}
	// The native side refuses zero streams and an empty qlog directory, and reads a null
	// keylog as off, so Go's zero values map to null.
	cfg := ffi.MoqQuicConfig{
		IdleTimeout:       idle,
		PingInterval:      q.PingInterval,
		Gso:               q.GSO,
		MtuDiscovery:      q.MTUDiscovery,
		CongestionControl: optional(q.CongestionControl),
	}
	if q.MaxStreams != 0 {
		cfg.MaxStreams = &q.MaxStreams
	}
	if q.Qlog != "" {
		cfg.Qlog = &q.Qlog
	}
	if q.Keylog {
		cfg.Keylog = &q.Keylog
	}
	return cfg, nil
}

// WebSocketConfig is the WebSocket fallback, raced against QUIC for http(s) URLs.
type WebSocketConfig struct {
	// Enabled toggles the fallback; nil enables it. Disable it against a relay
	// that only serves QUIC, so a failed QUIC dial reports its own error.
	Enabled *bool
	// Delay is the head start QUIC gets before the fallback joins the race.
	// Nil uses 200ms, and zero races both at once.
	Delay *time.Duration
}

// The Go wrapper keeps its existing fields. Reject combinations that would
// discard trust material or change the set of trusted roots.
func (t ClientTLS) ffi() (ffi.MoqClientTls, error) {
	var tls ffi.MoqClientTls
	system := t.SystemRoots != nil && *t.SystemRoots
	switch {
	case t.Insecure:
		if len(t.Roots) > 0 || len(t.Fingerprints) > 0 || system {
			return tls, ffi.NewMoqErrorConfig("insecure TLS conflicts with certificate trust settings")
		}
		tls.Trust = ffi.MoqClientTrustInsecure{}
	case len(t.Fingerprints) > 0:
		if len(t.Roots) > 0 || system {
			return tls, ffi.NewMoqErrorConfig("TLS fingerprints conflict with trusted roots")
		}
		tls.Trust = ffi.MoqClientTrustFingerprints{Hashes: t.Fingerprints}
	case len(t.Roots) > 0:
		tls.Trust = ffi.MoqClientTrustRoots{Roots: t.Roots, System: system}
	case t.SystemRoots != nil && !system:
		return tls, ffi.NewMoqErrorConfig("TLS has no trusted roots")
	default:
		tls.Trust = ffi.MoqClientTrustSystem{}
	}
	if (t.Cert == "") != (t.Key == "") {
		return tls, ffi.NewMoqErrorConfig("TLS requires both cert and key")
	}
	if t.Cert != "" {
		tls.Identity = &ffi.MoqTlsKeyPair{Cert: t.Cert, Key: t.Key}
	}
	if t.HostName != "" {
		tls.HostName = &t.HostName
	}
	return tls, nil
}

func (c ClientConfig) ffi() (ffi.MoqClientConfig, error) {
	backoff, err := c.Backoff.ffi()
	if err != nil {
		return ffi.MoqClientConfig{}, err
	}
	// The generated converter panics on a negative duration, so the first one fails the whole config.
	for _, d := range []struct {
		name  string
		value *time.Duration
	}{
		{"race", c.Race},
		{"resolution delay", c.ResolutionDelay},
		{"websocket delay", c.WebSocket.Delay},
	} {
		if err := bridge.NonNegative(d.value, d.name); err != nil {
			return ffi.MoqClientConfig{}, err
		}
	}
	timeout, err := bound(c.Timeout, c.TimeoutUnlimited, "connect timeout")
	if err != nil {
		return ffi.MoqClientConfig{}, err
	}
	// Go's empty string is the native null: none of these fields accepts "".
	str := func(s string) *string {
		if s == "" {
			return nil
		}
		return &s
	}
	quic, err := c.QUIC.ffi()
	if err != nil {
		return ffi.MoqClientConfig{}, err
	}
	mode := ffi.MoqReconnectMode(ffi.MoqReconnectModeRedial{
		Backoff: backoff,
		Goaway:  ffi.MoqHandover{Redirect: ffi.MoqRedirectSameHost},
		Restart: ffi.MoqRestartRedial,
	})
	if c.Once {
		mode = ffi.MoqReconnectModeOnce{}
	}
	tls, err := c.TLS.ffi()
	if err != nil {
		return ffi.MoqClientConfig{}, err
	}
	var websocket ffi.MoqWebSocketConfig = ffi.MoqWebSocketConfigEnabled{Delay: c.WebSocket.Delay}
	if c.WebSocket.Enabled != nil && !*c.WebSocket.Enabled {
		if c.WebSocket.Delay != nil {
			return ffi.MoqClientConfig{}, ffi.NewMoqErrorConfig("disabled WebSocket cannot have a delay")
		}
		websocket = ffi.MoqWebSocketConfigDisabled{}
	}
	cfg := ffi.MoqClientConfig{
		Bind:            str(c.Bind),
		Versions:        c.Versions,
		Tokens:          c.Tokens,
		Timeout:         timeout,
		Race:            c.Race,
		ResolutionDelay: c.ResolutionDelay,
		Tls:             tls,
		Quic:            quic,
		Websocket:       websocket,
		Mode:            mode,
		Implementation:  productTokens(c.Implementation),
		Origins:         sessionOrigins(c.Publish, c.Consume),
	}
	return cfg, nil
}

// Backoff is the retry pacing for automatic reconnects: the delay starts at
// Initial, multiplies by Multiplier after each failed attempt, and caps at Max.
// After Timeout of consecutive failures the connection gives up for good. It
// paces redials of an established session, and of a first dial the relay closed
// with TOO_MANY_REQUESTS: Dial returns any other first error rather than retrying.
//
// A nil duration means the native default (200ms, 5s, and no give-up), so a partial
// Backoff overrides only what it sets, and zero means zero: Initial or Max of 0
// retries at once, and a Timeout of 0 gives up at the first failure. A zero
// Multiplier keeps the default of x2. MaxUnlimited lifts the cap instead of Max.
type Backoff struct {
	Initial      *time.Duration // delay before the first retry
	Multiplier   uint32         // applied to the delay after each failure
	Max          *time.Duration // ceiling on the delay
	MaxUnlimited bool           // no ceiling on the delay; exclusive with Max
	Timeout      *time.Duration // give up after this long
}

// ffi refuses a negative duration, which the generated converter would panic on.
func (b Backoff) ffi() (ffi.MoqBackoff, error) {
	max, err := bound(b.Max, b.MaxUnlimited, "backoff max")
	if err != nil {
		return ffi.MoqBackoff{}, err
	}
	out := ffi.MoqBackoff{Initial: b.Initial, Max: max, Timeout: b.Timeout}
	if b.Multiplier != 0 {
		out.Multiplier = &b.Multiplier
	}
	for _, d := range []struct {
		name  string
		value *time.Duration
	}{{"backoff initial", b.Initial}, {"backoff timeout", b.Timeout}} {
		if err := bridge.NonNegative(d.value, d.name); err != nil {
			return out, err
		}
	}
	return out, nil
}

// Client is a connected MoQ client with automatic origin wiring. When no origin
// is configured, publishing and consuming use isolated origins.
type Client struct {
	inner     *ffi.MoqClient
	publisher *OriginProducer
	consumer  *OriginConsumer
	session   *Session
	closeOnce sync.Once
	closeErr  error
}

// Dial connects to url and returns once the first session is established: the peer
// accepted its credential or drained it with a GOAWAY, or, on moq-lite 03/04, which
// never answer it, it stayed up 1s. It returns the error instead if the first dial
// fails or the peer closes the session before then, such as ErrConnect or a refused
// credential (see IsAuth), and never retries it: call Dial again. Unless Once is set, a
// relay out of capacity (TOO_MANY_REQUESTS) is redialed with Backoff, as is an
// established session. Cancel ctx to abort the dial.
func Dial(ctx context.Context, url string, config ClientConfig) (*Client, error) {
	native, err := config.ffi()
	if err != nil {
		return nil, err
	}

	inner, err := ffi.NewMoqClient(native)
	if err != nil {
		return nil, err
	}
	c := &Client{inner: inner}

	session, err := bridge.CallHandle(ctx, inner.Cancel, func(ctx context.Context) (*ffi.MoqSession, error) {
		return inner.Connect(ctx, url)
	})
	if err != nil {
		inner.Cancel()
		return nil, err
	}
	c.session = &Session{inner: session}

	// The session always exposes both sides, wired from the config above or auto-created,
	// so publishing and discovery always have somewhere to go.
	c.publisher = c.session.Publish()
	c.consumer = c.session.Consume()

	return c, nil
}

// Route creates a route at exactly path on the publish origin, owning a new broadcast to fill.
//
// See [OriginProducer.Route].
func (c *Client) Route(path string, options RouteOptions) (*Route, error) {
	return c.publisher.Route(path, options)
}

// Announced lists the paths the remote announces at or beneath a prefix, as each becomes present or absent.
func (c *Client) Announced(options AnnounceOptions) (*AnnounceConsumer, error) {
	return c.consumer.Announced(options)
}

// Follow follows path, resolving each stream that serves it. A non-nil
// identity follows only that stream.
func (c *Client) Follow(path string, identity *Identity) (*Following, error) {
	return c.consumer.Follow(path, identity)
}

// Request waits for covering sessions' initial announcements unless pinned.
// It resolves one publisher identity through the best route covering path,
// or returns an error if nothing serves it once discovery syncs. A non-nil
// identity refuses any other stream. Unlike Follow, it returns only once.
func (c *Client) Request(ctx context.Context, path string, identity *Identity) (*BroadcastConsumer, error) {
	return c.consumer.Request(ctx, path, identity)
}

// Session returns the underlying session. Hold the client (or session) to keep
// the connection alive.
func (c *Client) Session() *Session {
	return c.session
}

// Close gracefully shuts down the session and stops the client. Safe to call
// more than once. After Session().Cancel it returns the cancel's error.
func (c *Client) Close() error {
	c.closeOnce.Do(func() {
		if c.session != nil {
			c.session.Shutdown()
			c.closeErr = c.session.Closed(context.Background())
		}
		if c.inner != nil {
			c.inner.Cancel()
		}
	})
	return c.closeErr
}
