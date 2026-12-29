package moq

import (
	"context"
	"iter"
	"sync"

	ffi "moq.dev/moq-ffi/moq"
	"moq.dev/moq/internal/bridge"
)

// Transport is the network transport carrying a session.
type Transport = ffi.MoqTransport

const (
	// TransportQUIC is a session that arrived over native QUIC.
	TransportQUIC = ffi.MoqTransportQuic
	// TransportWebSocket is a session that arrived over the WebSocket fallback transport.
	TransportWebSocket = ffi.MoqTransportWebSocket
	// TransportTCP is a session that arrived over a plaintext TCP connection.
	TransportTCP = ffi.MoqTransportTcp
	// TransportTLS is a session that arrived over a TCP connection inside TLS (a tls:// link).
	TransportTLS = ffi.MoqTransportTls
	// TransportUnix is a session that arrived over a Unix domain socket.
	TransportUnix = ffi.MoqTransportUnix
	// TransportWebTransport is a session that arrived over WebTransport (HTTP/3).
	TransportWebTransport = ffi.MoqTransportWebTransport
	// TransportUnknown is a session that arrived over a transport this version cannot name yet.
	TransportUnknown = ffi.MoqTransportUnknown
)

// Request is an incoming session that can be accepted (Accept) or rejected (Reject).
// Dropping a Request without responding closes the connection silently.
type Request struct {
	inner *ffi.MoqRequest
}

// URL is the requested URL, if any.
func (r *Request) URL() *string {
	return r.inner.Url()
}

// Path is the query-free request path, or an empty string for the root/missing path.
func (r *Request) Path() string {
	return r.inner.Path()
}

// Query is the encoded request query without "?"; it may contain credentials.
func (r *Request) Query() *string {
	return r.inner.Query()
}

// PeerImplementation is the implementation the client advertised, like
// "moq-go/0.7.0 moq-ffi/0.4.12 moq-net-rs/0.3.10", or nil if it advertised none.
// Peer-controlled: use it for logs and rollout counts, never to authorize.
func (r *Request) PeerImplementation() *string {
	return r.inner.PeerImplementation()
}

// Transport is the wire transport the request arrived over, e.g. TransportQUIC.
func (r *Request) Transport() Transport {
	return r.inner.Transport()
}

// Accept completes the handshake, inheriting the server's origins wherever an argument is nil
// (a fresh one per session when the server has none). Hold the session to keep the connection
// alive. The pair remains for source compatibility and is lowered to the FFI's
// SessionOrigins enum.
func (r *Request) Accept(ctx context.Context, publish, consume *OriginProducer) (*Session, error) {
	origins := sessionOrigins(publish, consume)
	inner, err := bridge.CallHandle(ctx, r.inner.Cancel, func(ctx context.Context) (*ffi.MoqSession, error) {
		return r.inner.Accept(ctx, origins)
	})
	if err != nil {
		return nil, err
	}
	return &Session{inner: inner}, nil
}

// Reject refuses the session with code, sent verbatim as an application error code. To refuse
// the client's credentials, use RejectUnauthorized.
func (r *Request) Reject(ctx context.Context, code uint16) error {
	return bridge.CallErr(ctx, r.inner.Cancel, func(ctx context.Context) error {
		return r.inner.Reject(ctx, code)
	})
}

// RejectUnauthorized refuses the session as unauthorized, which the client reports as an
// auth failure (see IsAuth) rather than retrying.
func (r *Request) RejectUnauthorized(ctx context.Context) error {
	return bridge.CallErr(ctx, r.inner.Cancel, r.inner.RejectUnauthorized)
}

// Cancel aborts an in-flight Accept, Reject, or RejectUnauthorized.
func (r *Request) Cancel() {
	r.inner.Cancel()
}

// ServerConfig configures a server created with Listen, mirroring moq-ffi's
// MoqServerConfig as ClientConfig does MoqClientConfig. TLS must select a
// non-empty certificate source. Other empty and nil fields keep native defaults.
type ServerConfig struct {
	// Bind is the address to bind, e.g. "127.0.0.1:4443", "[::]:443", or
	// "localhost:0". Empty binds "[::]:443".
	Bind string
	// Versions restricts the protocol versions accepted, spelled like
	// "moq-lite-03". Empty accepts every supported version.
	Versions []string
	// TLS is the served TLS identity.
	TLS ServerTLS
	// QUIC tunes the QUIC transport of every incoming connection, as
	// ClientConfig.QUIC does for a client; Keylog without SSLKEYLOGFILE fails Listen.
	QUIC QUICConfig
	// Implementation is your own space-separated "name/version" product tokens,
	// advertised ahead of this module's, as ClientConfig.Implementation is.
	Implementation string
	// Publish is the origin whose broadcasts are served to every incoming
	// session: create routes on it to publish. Publish and Consume are retained
	// for source compatibility. With neither set, directions are isolated.
	Publish *OriginProducer
	// Consume is the origin that receives broadcasts published by incoming
	// sessions. Pass the publish origin here too, created with OriginConfig.Proxy,
	// to let sessions see each other's broadcasts.
	Consume *OriginProducer
}

// ServerTLS is the served TLS identity for a ServerConfig.
type ServerTLS struct {
	// Cert is PEM certificate chain files, one per identity, paired with Key in order.
	Cert []string
	// Key is PEM private key files, paired with Cert in order.
	Key []string
	// Generate is hostnames to generate a self-signed certificate for. Clients
	// must pin its fingerprint (Server.CertFingerprints) or skip verification.
	Generate []string
}

func (c ServerConfig) ffi() (ffi.MoqServerConfig, error) {
	quic, err := c.QUIC.ffi()
	if err != nil {
		return ffi.MoqServerConfig{}, err
	}
	var tls ffi.MoqServerTls
	if len(c.TLS.Generate) > 0 {
		if len(c.TLS.Cert) > 0 || len(c.TLS.Key) > 0 {
			return ffi.MoqServerConfig{}, ffi.NewMoqErrorConfig("choose TLS files or generated certificates")
		}
		tls = ffi.MoqServerTlsGenerate{Hostnames: c.TLS.Generate}
	} else {
		if len(c.TLS.Cert) != len(c.TLS.Key) {
			return ffi.MoqServerConfig{}, ffi.NewMoqErrorConfig("each TLS certificate requires a matching key")
		}
		var pairs []ffi.MoqTlsKeyPair
		for i, cert := range c.TLS.Cert {
			pairs = append(pairs, ffi.MoqTlsKeyPair{Cert: cert, Key: c.TLS.Key[i]})
		}
		tls = ffi.MoqServerTlsFiles{Certs: pairs}
	}
	cfg := ffi.MoqServerConfig{
		Versions:       c.Versions,
		Tls:            tls,
		Quic:           quic,
		Implementation: productTokens(c.Implementation),
		Origins:        sessionOrigins(c.Publish, c.Consume),
	}
	// Go's empty string is the native null, which binds the default address.
	if c.Bind != "" {
		cfg.Bind = &c.Bind
	}
	return cfg, nil
}

// Server accepts incoming sessions. Sessions are isolated from each other unless the
// server is given shared origins (ServerConfig.Publish, ServerConfig.Consume).
type Server struct {
	inner     *ffi.MoqServer
	closeOnce sync.Once
}

// Listen binds the server and starts accepting. Cancel ctx to abort the bind.
func Listen(ctx context.Context, config ServerConfig) (*Server, error) {
	native, err := config.ffi()
	if err != nil {
		return nil, err
	}

	inner, err := bridge.CallHandle(ctx, nil, func(ctx context.Context) (*ffi.MoqServer, error) {
		return ffi.MoqServerListen(ctx, native)
	})
	if err != nil {
		return nil, err
	}
	return &Server{inner: inner}, nil
}

// LocalAddr is the bound local address.
func (s *Server) LocalAddr() string {
	return s.inner.LocalAddr()
}

// CertFingerprints returns the SHA-256 fingerprints of the configured TLS
// certificates, hex-encoded. Useful for pinning a generated self-signed
// certificate in a browser via WebTransport's serverCertificateHashes.
func (s *Server) CertFingerprints() []string {
	return s.inner.CertFingerprints()
}

// Accept returns the next incoming request, or (nil, nil) when the server stops.
//
// Cancelling ctx aborts this accept alone and leaves the server listening; use
// Close to tear the listener down.
func (s *Server) Accept(ctx context.Context) (*Request, error) {
	res, err := s.inner.Accept(ctx)
	if err != nil || res == nil {
		return nil, err
	}
	return &Request{inner: *res}, nil
}

// All ranges over incoming requests until the server stops or the loop
// breaks. Each request must be answered with Accept or Reject. Ending ctx
// stops the loop but leaves the listener open.
func (s *Server) All(ctx context.Context) iter.Seq2[*Request, error] {
	return bridge.Seq(ctx, nil, s.Accept)
}

// Serve accepts every session in a loop, holding each one alive in its own
// goroutine until it closes, so memory does not grow with past connections. It
// returns after accepting stops or fails and all of its sessions have closed.
// Ending ctx closes the listener and every session.
//
// To inspect or reject requests, range over All instead:
//
//	for req, err := range server.All(ctx) {
//	    if err != nil {
//	        return err
//	    }
//	    if req.Path() == "/admin" {
//	        _ = req.RejectUnauthorized(ctx)
//	        continue
//	    }
//	    session, err := req.Accept(ctx, nil, nil)
//	    // hold the session to keep the connection alive
//	}
func (s *Server) Serve(ctx context.Context) error {
	var wg sync.WaitGroup
	defer wg.Wait()

	for {
		req, err := s.Accept(ctx)
		if err != nil {
			// ctx-driven shutdown: the accept is already aborted, so this is what
			// stops the listener itself.
			if ctx.Err() != nil {
				_ = s.Close()
			}
			return err
		}
		if req == nil {
			return nil
		}

		wg.Add(1)
		go func(req *Request) {
			defer wg.Done()
			session, err := req.Accept(ctx, nil, nil)
			if err != nil {
				return
			}
			// Hold the session until it closes or ctx ends. Closed ends only its
			// wait, so Cancel is what disconnects the peer.
			_ = session.Closed(ctx)
			session.Cancel(0)
		}(req)
	}
}

// Close stops accepting new sessions, closes every connection, and releases the
// listening socket before it returns, so the same address can be bound again
// immediately. Safe to call more than once and from multiple goroutines (Serve
// calls it on ctx-driven shutdown).
func (s *Server) Close() error {
	s.closeOnce.Do(func() {
		if s.inner != nil {
			s.inner.Cancel()
		}
	})
	return nil
}
