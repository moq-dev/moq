// Cross-language interop client for the smoke test, built against the ergonomic
// moq.dev/moq wrapper (package moq: Dial, Route, Follow; package media: stream
// importer, catalog, and track consumers). The raw uniffi-bindgen-go surface
// lives in moq.dev/moq-ffi; this client exercises the idiomatic wrapper a real
// Go user would reach for.
//
// publish reads raw Annex-B H.264 from stdin (e.g. piped from ffmpeg) and feeds
// it to a streaming importer, which infers frame boundaries. subscribe connects,
// finds the video track in the catalog, and exits 0 as soon as any non-empty
// frame arrives (exit 1 on timeout / no data). Usage:
//
//	ffmpeg ... -f h264 - | go-smoke publish --url http://127.0.0.1:4443 --broadcast b.hang
//	go-smoke subscribe --url http://127.0.0.1:4443 --broadcast b.hang --timeout 20
package main

import (
	"context"
	"flag"
	"fmt"
	"io"
	"os"
	"time"

	"moq.dev/moq"
	moqmedia "moq.dev/moq/media"
)

const readChunk = 64 * 1024

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: go-smoke publish|subscribe --url U --broadcast B [--timeout S]")
		os.Exit(2)
	}
	role := os.Args[1]

	fs := flag.NewFlagSet(role, flag.ExitOnError)
	url := fs.String("url", "", "MoQ server URL")
	broadcast := fs.String("broadcast", "", "broadcast name")
	timeout := fs.Float64("timeout", 20, "subscribe timeout in seconds")
	_ = fs.Parse(os.Args[2:])

	if *url == "" || *broadcast == "" {
		fmt.Fprintln(os.Stderr, "error: --url and --broadcast are required")
		os.Exit(2)
	}

	var err error
	switch role {
	case "publish":
		err = publish(*url, *broadcast)
	case "subscribe":
		err = subscribe(*url, *broadcast, *timeout)
	default:
		fmt.Fprintf(os.Stderr, "unknown role: %s\n", role)
		os.Exit(2)
	}

	if err != nil {
		fmt.Fprintf(os.Stderr, "error: %v\n", err)
		os.Exit(1)
	}
}

// The relay uses a self-signed cert, so verification is off.
var config = moq.ClientConfig{TLS: moq.ClientTLS{Insecure: true}}

func publish(url, broadcast string) error {
	client, err := moq.Dial(context.Background(), url, config)
	if err != nil {
		return err
	}
	defer client.Close()

	// Hold the route for the lifetime of the publish loop; Close on its
	// broadcast unpublishes.
	route, err := client.Route(broadcast, moq.RouteOptions{Hidden: true})
	if err != nil {
		return err
	}
	defer route.Cancel()
	producer := route.Broadcast()
	defer producer.Close()

	// The stream importer frames a raw Annex-B H.264 byte stream on its own and
	// emits whole frames as they complete.
	media, err := moqmedia.NewVideoTrackStreamProducer(producer, moqmedia.Named{}, moqmedia.VideoInit{Format: moqmedia.H264VideoFormat()})
	if err != nil {
		return err
	}
	defer media.Close()

	// Announce once the tracks exist, so a subscriber never sees an empty catalog.
	if err := route.Announce(); err != nil {
		return err
	}

	fmt.Fprintf(os.Stderr, "publishing %q (Annex-B H.264 from stdin) to %s\n", broadcast, url)

	buf := make([]byte, readChunk)
	for {
		n, rerr := os.Stdin.Read(buf)
		if n > 0 {
			if werr := media.Write(buf[:n]); werr != nil {
				return werr
			}
		}
		if rerr == io.EOF {
			break
		}
		if rerr != nil {
			return rerr
		}
	}
	return media.Finish()
}

func subscribe(url, broadcast string, timeoutS float64) error {
	// The whole subscribe must complete within the timeout; a cancelled context
	// aborts any in-flight wrapper call.
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(timeoutS*float64(time.Second)))
	defer cancel()

	client, err := moq.Dial(ctx, url, config)
	if err != nil {
		return err
	}
	defer client.Close()

	following, err := client.Follow(broadcast, nil)
	if err != nil {
		return err
	}
	defer following.Cancel()

	// The first answer is the broadcast once it is announced.
	bc, err := following.Available(ctx)
	if err != nil {
		return err
	}

	id, video, err := videoTrack(ctx, bc)
	if err != nil {
		return err
	}

	media, err := moqmedia.NewTrackConsumer(ctx, bc, moqmedia.TrackConfig{Rendition: moqmedia.VideoRendition(id, video)})
	if err != nil {
		return err
	}
	defer media.Cancel()

	for read, err := range media.All(ctx) {
		if err != nil {
			return err
		}
		// Gaps, the end marker, and unknown records carry no media payload.
		value, ok := read.(moqmedia.ReadFrame)
		if !ok {
			continue
		}
		if len(value.Frame.Payload) > 0 {
			fmt.Fprintf(os.Stderr, "received %d bytes from %q\n", len(value.Frame.Payload), broadcast)
			return nil
		}
	}
	return fmt.Errorf("no frame data received")
}

// videoTrack waits for a catalog update that actually carries a video track. A
// lazy publisher (e.g. the browser, which only encodes on demand) may announce
// video in a later update, not the first snapshot.
func videoTrack(ctx context.Context, bc *moq.BroadcastConsumer) (string, moqmedia.Video, error) {
	catalogs, err := moqmedia.NewCatalogConsumer(ctx, bc, 0)
	if err != nil {
		return "", moqmedia.Video{}, err
	}
	defer catalogs.Cancel()

	for catalog, err := range catalogs.All(ctx) {
		if err != nil {
			return "", moqmedia.Video{}, err
		}
		for id, video := range catalog.Video {
			return id, video, nil
		}
	}
	return "", moqmedia.Video{}, fmt.Errorf("catalog stream ended without a video track")
}
