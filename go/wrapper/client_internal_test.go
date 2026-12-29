package moq

import (
	"errors"
	"reflect"
	"testing"
	"time"

	ffi "moq.dev/moq-ffi/moq"
)

// Go's zero values mean "unset" to a caller, but an empty string, zero stream cap,
// or zero duration means something else (or is refused) natively. Only nil and the
// empty values map to the native null; an explicit zero duration passes through.
func TestClientConfigFfiMapsZeroValuesToNativeDefaults(t *testing.T) {
	got, err := ClientConfig{}.ffi()
	if err != nil {
		t.Fatalf("ClientConfig{}.ffi() failed: %v", err)
	}
	// The wrapper supplies its own product token and the native default redial policy.
	if !reflect.DeepEqual(got, ffi.MoqClientConfig{
		Implementation: &implementation,
		Timeout:        ffi.MoqBoundDefault{},
		Tls:            ffi.MoqClientTls{Trust: ffi.MoqClientTrustSystem{}},
		Websocket:      ffi.MoqWebSocketConfigEnabled{},
		Quic:           ffi.MoqQuicConfig{IdleTimeout: ffi.MoqBoundDefault{}},
		Mode: ffi.MoqReconnectModeRedial{
			Backoff: ffi.MoqBackoff{Max: ffi.MoqBoundDefault{}},
			Goaway:  ffi.MoqHandover{Redirect: ffi.MoqRedirectSameHost},
			Restart: ffi.MoqRestartRedial,
		},
		Origins: ffi.MoqSessionOriginsSeparate{},
	}) {
		t.Errorf("ClientConfig{}.ffi() = %+v, want the native defaults", got)
	}

	got, err = ClientConfig{Timeout: ptr(time.Duration(0)), QUIC: QUICConfig{PingInterval: ptr(time.Duration(0))}}.ffi()
	if err != nil {
		t.Fatalf("ffi() failed: %v", err)
	}
	if got.Timeout != (ffi.MoqBoundDuration{Value: 0}) || got.Quic.PingInterval == nil || *got.Quic.PingInterval != 0 {
		t.Errorf("an explicit zero duration was dropped: timeout %v, ping interval %v", got.Timeout, got.Quic.PingInterval)
	}

	if _, err := (ClientConfig{Race: ptr(-time.Millisecond)}).ffi(); err == nil {
		t.Error("a negative race converted, want an error")
	}
}

func TestServerConfigFfiMapsZeroValuesToNativeDefaults(t *testing.T) {
	got, err := ServerConfig{}.ffi()
	if err != nil {
		t.Fatalf("ServerConfig{}.ffi() failed: %v", err)
	}
	if !reflect.DeepEqual(got, ffi.MoqServerConfig{
		Tls:            ffi.MoqServerTlsFiles{},
		Implementation: &implementation,
		Quic:           ffi.MoqQuicConfig{IdleTimeout: ffi.MoqBoundDefault{}},
		Origins:        ffi.MoqSessionOriginsSeparate{},
	}) {
		t.Errorf("ServerConfig{}.ffi() = %+v, want the native defaults", got)
	}
}

// A caller's product tokens go ahead of this module's, on both sides.
func TestImplementationPrefixesCallerTokens(t *testing.T) {
	want := "myapp/1.2 " + implementation
	client, err := ClientConfig{Implementation: "myapp/1.2"}.ffi()
	if err != nil || client.Implementation == nil || *client.Implementation != want {
		t.Errorf("client implementation = %v, %v; want %q", client.Implementation, err, want)
	}
	server, err := ServerConfig{Implementation: "myapp/1.2"}.ffi()
	if err != nil || server.Implementation == nil || *server.Implementation != want {
		t.Errorf("server implementation = %v, %v; want %q", server.Implementation, err, want)
	}
}

func TestConflictingTLSAndWebSocketOptions(t *testing.T) {
	for _, c := range []ClientConfig{
		{TLS: ClientTLS{Insecure: true, Roots: []string{"ca.pem"}}},
		{TLS: ClientTLS{Fingerprints: []string{"pin"}, SystemRoots: ptr(true)}},
		{TLS: ClientTLS{SystemRoots: ptr(false)}},
		{TLS: ClientTLS{Cert: "client.pem"}},
		{WebSocket: WebSocketConfig{Enabled: ptr(false), Delay: ptr(time.Duration(0))}},
	} {
		if _, err := c.ffi(); err == nil || !errors.Is(err, ErrConfig) {
			t.Errorf("accepted conflicting config %+v", c)
		}
	}
	for _, tls := range []ServerTLS{
		{Cert: []string{"leaf.pem"}},
		{Key: []string{"leaf.key"}},
		{Generate: []string{"localhost"}, Cert: []string{"leaf.pem"}, Key: []string{"leaf.key"}},
	} {
		if _, err := (ServerConfig{TLS: tls}).ffi(); err == nil || !errors.Is(err, ErrConfig) {
			t.Errorf("accepted conflicting TLS %+v", tls)
		}
	}
}
