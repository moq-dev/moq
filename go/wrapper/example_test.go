package moq_test

import (
	"context"
	"fmt"
	"log"

	"moq.dev/moq"
	moqmedia "moq.dev/moq/media"
)

// Subscribe to a broadcast and print its catalog. These examples have no Output
// line, so they are compiled (API-checked) but not executed.
func ExampleClient_Announced() {
	ctx := context.Background()

	client, err := moq.Dial(ctx, "https://relay.example.com", moq.ClientConfig{})
	if err != nil {
		log.Fatal(err)
	}
	defer client.Close()

	announced, err := client.Announced(moq.AnnounceOptions{Prefix: "demos"})
	if err != nil {
		log.Fatal(err)
	}
	defer announced.Cancel()

	for event, err := range announced.All(ctx) {
		if err != nil {
			if moq.IsShutdown(err) {
				break
			}
			log.Fatal(err)
		}
		if event, ok := event.(moq.AnnounceEventPresent); ok {
			fmt.Println("broadcast:", event.Announce.Prefix)
		}
	}
}

// Read a broadcast across publisher restarts, noticing when it goes offline.
func ExampleClient_Follow() {
	ctx := context.Background()

	client, err := moq.Dial(ctx, "https://relay.example.com", moq.ClientConfig{})
	if err != nil {
		log.Fatal(err)
	}
	defer client.Close()

	following, err := client.Follow("demos/bbb", nil)
	if err != nil {
		log.Fatal(err)
	}
	defer following.Cancel()

	for {
		broadcast, err := following.Available(ctx)
		if err != nil {
			if moq.IsShutdown(err) {
				break
			}
			log.Fatal(err)
		}
		if broadcast == nil {
			fmt.Println("offline")
			continue
		}
		catalog, err := moqmedia.CatalogSnapshot(ctx, broadcast)
		if err != nil {
			log.Fatal(err)
		}
		fmt.Printf("online: %+v\n", catalog)
	}
}

// Publish a media track to a relay.
func ExampleClient_Route() {
	ctx := context.Background()

	client, err := moq.Dial(ctx, "https://relay.example.com", moq.ClientConfig{})
	if err != nil {
		log.Fatal(err)
	}
	defer client.Close()

	// Hidden until the catalog is filled; hold the route while it should stay announced.
	route, err := client.Route("me/mic", moq.RouteOptions{Hidden: true})
	if err != nil {
		log.Fatal(err)
	}
	defer route.Cancel()
	broadcast := route.Broadcast()

	media, err := moqmedia.NewAudioTrackProducer(broadcast, moqmedia.Named{}, moqmedia.AudioInit{Format: moqmedia.OpusAudioFormat(), Data: opusHead()})
	if err != nil {
		log.Fatal(err)
	}
	_ = route.Announce()

	// 20 ms in, counted on the Opus 48 kHz sample clock.
	pts := moq.TimestampFromScale(960, 48_000)
	if err := media.WriteFrame(moq.Frame{Payload: []byte("opus frame"), Timestamp: pts}); err != nil {
		log.Fatal(err)
	}

	// Finish before closing: Close drains, and a live track never drains.
	_ = media.Finish()
	// Closing ends the broadcast for good.
	broadcast.Close()
}

// Publish a stream whose group starts continue across restarts.
func ExampleNewStableIdentity() {
	ctx := context.Background()

	client, err := moq.Dial(ctx, "https://relay.example.com", moq.ClientConfig{})
	if err != nil {
		log.Fatal(err)
	}
	defer client.Close()

	cam, err := moq.ParseIdentity("cam")
	if err != nil {
		log.Fatal(err)
	}
	// Raise the epoch on each run, such as from a counter persisted across restarts.
	var epoch uint64 = 7
	identity := moq.NewStableIdentity(cam, epoch)

	route, err := client.Route("me/cam", moq.RouteOptions{Identity: &identity})
	if err != nil {
		log.Fatal(err)
	}
	defer route.Cancel()
}

// Connect with pinned TLS material and read a stats snapshot.
func ExampleClient_Session_stats() {
	ctx := context.Background()
	systemRoots := true
	client, err := moq.Dial(ctx, "https://relay.example.com", moq.ClientConfig{
		TLS: moq.ClientTLS{
			Roots:        []string{"/etc/ssl/custom-ca.pem"},
			SystemRoots:  &systemRoots,
			Fingerprints: []string{"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"},
		},
	})
	if err != nil {
		log.Fatal(err)
	}
	defer client.Close()

	stats := client.Session().Stats()
	fmt.Println("rtt:", stats.RTT)
}

// Publish a video track with catalog hints known before the first keyframe.
func Example_mediaVideoHint() {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		log.Fatal(err)
	}
	defer broadcast.Close()

	media, err := moqmedia.NewVideoTrackProducer(broadcast, moqmedia.Named{}, moqmedia.VideoInit{Format: moqmedia.H264VideoFormat(), Data: nil, Hint: &moqmedia.VideoHint{}})
	if err != nil {
		log.Fatal(err)
	}
	defer media.Finish()
}

// Run a server with a self-signed certificate, accepting every session.
func ExampleListen() {
	ctx := context.Background()

	server, err := moq.Listen(ctx, moq.ServerConfig{Bind: "127.0.0.1:4443", TLS: moq.ServerTLS{Generate: []string{"localhost"}}})
	if err != nil {
		log.Fatal(err)
	}
	defer server.Close()

	if err := server.Serve(ctx); err != nil && !moq.IsShutdown(err) {
		log.Fatal(err)
	}
}

// Serve one broadcast to every session. Without a publish origin, each session gets its own.
func ExampleListen_publish() {
	ctx := context.Background()

	origin := moq.NewOriginProducer()
	server, err := moq.Listen(ctx, moq.ServerConfig{Bind: "127.0.0.1:4443", TLS: moq.ServerTLS{Generate: []string{"localhost"}}, Publish: origin})
	if err != nil {
		log.Fatal(err)
	}
	defer server.Close()

	route, err := origin.Route("clock", moq.RouteOptions{})
	if err != nil {
		log.Fatal(err)
	}
	defer route.Cancel()
	// Publish tracks on route.Broadcast() here.

	if err := server.Serve(ctx); err != nil && !moq.IsShutdown(err) {
		log.Fatal(err)
	}
}

// Drive the accept loop directly to decide which sessions to admit.
func ExampleServer_All() {
	ctx := context.Background()

	server, err := moq.Listen(ctx, moq.ServerConfig{Bind: "127.0.0.1:4443", TLS: moq.ServerTLS{Generate: []string{"localhost"}}})
	if err != nil {
		log.Fatal(err)
	}
	defer server.Close()

	for req, err := range server.All(ctx) {
		if err != nil {
			if moq.IsShutdown(err) {
				break
			}
			log.Fatal(err)
		}

		// Refuse a request with no query, where this server expects its token (`?jwt=`).
		// A real server verifies the token before accepting.
		if req.Query() == nil {
			_ = req.RejectUnauthorized(ctx)
			continue
		}

		session, err := req.Accept(ctx, nil, nil)
		if err != nil {
			continue
		}
		// Hold the session to keep the connection alive, disconnecting once ctx ends.
		go func() {
			defer session.Cancel(0)
			_ = session.Closed(ctx)
		}()
	}
}
