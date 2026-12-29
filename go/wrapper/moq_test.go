package moq_test

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"reflect"
	"runtime"
	"slices"
	"sync"
	"testing"
	"time"

	"moq.dev/moq"
	moqaudio "moq.dev/moq/audio"
	moqmedia "moq.dev/moq/media"
	moqvideo "moq.dev/moq/video"
)

// testTimeout bounds the blocking stream calls so a regression fails the test
// job instead of hanging it.
const testTimeout = 10 * time.Second

// newOrigin returns an origin that lasts the whole test. An OriginProducer has
// no Close: the collector ends its origin once nothing reaches an owner, even
// while consumers made from it are still in use.
func newOrigin(t *testing.T) *moq.OriginProducer {
	origin := moq.NewOriginProducer()
	t.Cleanup(func() { runtime.KeepAlive(origin) })
	return origin
}

// newRoute creates an exact route on origin with its broadcast, retracted when
// the test ends.
func newRoute(t *testing.T, origin *moq.OriginProducer, path string, options moq.RouteOptions) (*moq.Route, *moq.BroadcastProducer) {
	t.Helper()
	route, err := origin.Route(path, options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(route.Cancel)
	broadcast := route.Broadcast()
	return route, broadcast
}

// opusHead builds a valid OpusHead init buffer (RFC 7845): 48 kHz, 2 channels.
func opusHead() []byte {
	buf := []byte("OpusHead")
	buf = append(buf, 1, 2) // version, channels
	buf = binary.LittleEndian.AppendUint16(buf, 0)
	buf = binary.LittleEndian.AppendUint32(buf, 48000)
	buf = binary.LittleEndian.AppendUint16(buf, 0)
	buf = append(buf, 0) // channel mapping
	return buf
}

func TestDynamicBroadcastRequest(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	dynamic, err := origin.Claim("", moq.RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()

	type result struct {
		broadcast *moq.BroadcastConsumer
		err       error
	}
	requested := make(chan result, 1)
	go func() {
		broadcast, err := origin.Consume().Request(ctx, "dynamic/broadcast", nil)
		requested <- result{broadcast: broadcast, err: err}
	}()

	request, err := dynamic.Requested(ctx)
	if err != nil {
		t.Fatal(err)
	}
	path, err := request.Path()
	if err != nil {
		t.Fatal(err)
	}
	if path != "dynamic/broadcast" {
		t.Fatalf("path = %q, want %q", path, "dynamic/broadcast")
	}

	served, err := request.Route(moq.RouteOptions{Hidden: true})
	if err != nil {
		t.Fatal(err)
	}
	defer served.Cancel()
	if served.Identity().Eq(dynamic.Identity()) {
		t.Fatal("a job's route took its claim's identity")
	}
	broadcast := served.Broadcast()
	track, err := broadcast.PublishTrack("status", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	// Only announcing answers the requester.
	if err := served.Announce(); err != nil {
		t.Fatal(err)
	}

	var res result
	select {
	case res = <-requested:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if res.err != nil {
		t.Fatal(res.err)
	}

	trackConsumer, err := res.broadcast.SubscribeTrackOrdered(ctx, "status", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer trackConsumer.Cancel()

	payload := []byte("served dynamically")
	if err := track.WriteFrame(moq.Frame{Payload: payload, Timestamp: ts(0)}); err != nil {
		t.Fatal(err)
	}
	frame, err := trackConsumer.ReadFrame(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if frame == nil || string(frame.Payload) != string(payload) || !sameTime(frame.Timestamp, ts(0)) {
		t.Fatalf("frame = %+v, want payload=%q ts=0", frame, payload)
	}

	if err := track.Finish(); err != nil {
		t.Fatal(err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
	// The route hands out one broadcast, so closing it ends the route too.
	again := served.Broadcast()
	if _, err := again.PublishTrack("late", nil); !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("PublishTrack after close = %v, want ErrClosed", err)
	}
	if err := served.Announce(); !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("Announce after close = %v, want ErrClosed", err)
	}
}

func TestPublishAudioLifecycle(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	media, err := moqmedia.NewAudioTrackProducer(broadcast, moqmedia.Named{}, moqmedia.AudioInit{Format: moqmedia.OpusAudioFormat(), Data: opusHead()})
	if err != nil {
		t.Fatal(err)
	}
	if err := media.WriteFrame(moq.Frame{Payload: []byte("opus frame"), Timestamp: ts(1000)}); err != nil {
		t.Fatal(err)
	}
	if err := media.Finish(); err != nil {
		t.Fatal(err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestBroadcastCloseEndsFills(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	track, err := broadcast.PublishTrack("events", nil)
	if err != nil {
		t.Fatal(err)
	}
	requests, err := track.Requests()
	if err != nil {
		t.Fatal(err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
	for fill, err := range requests.All(context.Background()) {
		t.Fatalf("unexpected fill after close: %v, %v", fill, err)
	}
}

func TestCatalogFinishThenClose(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	catalog, err := moqmedia.NewCatalogProducer(broadcast)
	if err != nil {
		t.Fatal(err)
	}
	track, err := broadcast.PublishTrack("status", nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := track.Finish(); err != nil {
		t.Fatal(err)
	}
	if err := catalog.Finish(); err != nil {
		t.Fatal(err)
	}
	// Finishing the content leaves the broadcast up until it closes.
	if _, err := broadcast.Consume(); err != nil {
		t.Fatalf("Consume after Finish = %v", err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
	if err := catalog.Finish(); !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("catalog Finish after Close = %v, want closed", err)
	}
}

func TestBroadcastCloseTwiceIsNoop(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatalf("second Close: %v", err)
	}
	if _, err := broadcast.PublishTrack("events", nil); err == nil {
		t.Fatal("PublishTrack after Close succeeded")
	}
}

// The standalone audio encoder bridges its async calls like the video one.
func TestAudioEncoderRoundTrip(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	channels := uint32(1)
	encoder, err := moqaudio.NewEncoder(ctx, moqaudio.EncoderOutput{Codec: moqaudio.OpusCodec(), Channels: &channels})
	if err != nil {
		t.Fatal(err)
	}
	defer encoder.Close()
	if err := encoder.SetBitrate(ctx, 32_000); err != nil {
		t.Fatal(err)
	}
	size, err := encoder.FrameSize()
	if err != nil {
		t.Fatal(err)
	}
	if err := encoder.Encode(ctx, make([]float32, size)); err != nil {
		t.Fatal(err)
	}
	if err := encoder.Flush(ctx); err != nil {
		t.Fatal(err)
	}
	packets := 0
	for {
		packet, err := encoder.Receive()
		if err != nil {
			t.Fatal(err)
		}
		if packet == nil {
			break
		}
		packets++
	}
	if packets == 0 {
		t.Fatal("no packet after a full frame and a flush")
	}
	if _, err := encoder.Finish(ctx, nil); err != nil {
		t.Fatal(err)
	}
	if err := encoder.Encode(ctx, make([]float32, size)); !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("Encode after Finish = %v, want ErrClosed", err)
	}
}

func TestEncodeAudioWithOpusObject(t *testing.T) {
	// The producer retains the codec, so releasing the codec and the
	// config in either order must still encode.
	for _, codecFirst := range []bool{true, false} {
		broadcast, err := moq.NewBroadcastProducer()
		if err != nil {
			t.Fatal(err)
		}
		codec := moqaudio.OpusCodec()
		name := "mic"
		output := moqaudio.EncoderOutput{Codec: codec, FrameDuration: 20 * time.Millisecond}
		catalog, err := moqmedia.NewCatalogProducer(broadcast)
		if err != nil {
			t.Fatal(err)
		}
		producer, err := moqaudio.NewProducer(catalog, moqaudio.ProducerOptions{
			Input: moqaudio.EncoderInput{
				Format:     moqaudio.F32SampleFormat(),
				SampleRate: 48000,
				Channels:   1,
			},
			Output:    output,
			Track:     &name,
			Bandwidth: nil,
		})
		if err != nil {
			t.Fatal(err)
		}
		if codecFirst {
			codec.Destroy()
		}
		// One 20 ms Opus frame of silence at 48 kHz mono.
		if err := producer.Write(moqaudio.Frame{Timestamp: moq.TimestampFromScale(0, 48_000), Data: make([]byte, 960*4)}); err != nil {
			t.Fatal(err)
		}
		if !codecFirst {
			codec.Destroy()
		}
		demand, err := producer.Demand()
		if err != nil || demand.Name() != "mic" {
			t.Fatalf("demand name err=%v", err)
		}
		if err := producer.Finish(); err != nil {
			t.Fatal(err)
		}
		if err := broadcast.Close(); err != nil {
			t.Fatal(err)
		}
	}
}

// A fixed playout delay is reported back as is, and an estimated one moves as frames are read.
func TestAudioConsumerDelay(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	route, broadcast := newRoute(t, origin, "audio-delay", moq.RouteOptions{Hidden: true})
	track := "mic"
	catalogProducer, err := moqmedia.NewCatalogProducer(broadcast)
	if err != nil {
		t.Fatal(err)
	}
	audio, err := moqaudio.NewProducer(catalogProducer, moqaudio.ProducerOptions{
		Input:     moqaudio.EncoderInput{Format: moqaudio.F32SampleFormat(), SampleRate: 48000, Channels: 1},
		Output:    moqaudio.EncoderOutput{Codec: moqaudio.OpusCodec()},
		Track:     &track,
		Bandwidth: nil,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := route.Announce(); err != nil {
		t.Fatal(err)
	}

	bc, err := origin.Consume().Request(ctx, "audio-delay", nil)
	if err != nil {
		t.Fatal(err)
	}
	catalog, err := moqmedia.CatalogSnapshot(ctx, bc)
	if err != nil {
		t.Fatal(err)
	}
	rendition, ok := catalog.Audio[track]
	if !ok {
		t.Fatalf("catalog has no %q rendition: %v", track, catalog.Audio)
	}

	// No max delay: a zero one skips a group once its successor is a warmup old by the native
	// wall clock, so a read that starts late under load never returns.
	fixedDelay := 80 * time.Millisecond
	estimate := false
	fixed, err := moqaudio.Subscribe(ctx, bc, moqaudio.TrackConfig{ID: track, Rendition: rendition, Output: moqaudio.DecoderOutput{
		Format:   moqaudio.F32SampleFormat(),
		Delay:    moq.Delay{Min: &fixedDelay, MaxUnlimited: true},
		Estimate: &estimate,
	}})
	if err != nil {
		t.Fatal(err)
	}
	defer fixed.Cancel()
	estimated, err := moqaudio.Subscribe(ctx, bc, moqaudio.TrackConfig{ID: track, Rendition: rendition, Output: moqaudio.DecoderOutput{
		Format: moqaudio.F32SampleFormat(),
		Delay:  moq.Delay{MaxUnlimited: true},
	}})
	if err != nil {
		t.Fatal(err)
	}
	defer estimated.Cancel()
	if fixed.SampleRate() != 48000 || fixed.Channels() != 1 {
		t.Fatalf("decoded PCM = %d Hz, %d channels, want 48000 Hz mono", fixed.SampleRate(), fixed.Channels())
	}
	if got := fixed.Delay(); got != fixedDelay {
		t.Fatalf("fixed delay = %v, want %v", got, fixedDelay)
	}
	initial := estimated.Delay()

	// Two 20 ms Opus frames of silence at 48 kHz mono.
	for i := range 2 {
		if err := audio.Write(moqaudio.Frame{Timestamp: moq.TimestampFromScale(uint64(i)*960, 48_000), Data: make([]byte, 960*4)}); err != nil {
			t.Fatal(err)
		}
	}
	for _, consumer := range []*moqaudio.Consumer{fixed, estimated} {
		if read, err := consumer.Next(ctx); err != nil {
			t.Fatal(err)
		} else if _, ok := read.(moqaudio.ReadFrame); !ok {
			t.Fatalf("next = %#v, want a frame", read)
		}
	}

	if got := fixed.Delay(); got != fixedDelay {
		t.Fatalf("fixed delay after a read = %v, want %v", got, fixedDelay)
	}
	if got := estimated.Delay(); got == initial {
		t.Fatalf("estimated delay stayed at %v after a read", got)
	}

	if err := audio.Finish(); err != nil {
		t.Fatal(err)
	}
}

// Opus' 2.5 ms frame reaches the encoder, and a duration outside the Opus set is
// refused rather than silently rounded.
func TestEncodeAudioFrameDurations(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	input := moqaudio.EncoderInput{
		Format:     moqaudio.F32SampleFormat(),
		SampleRate: 48000,
		Channels:   1,
	}

	catalog, err := moqmedia.NewCatalogProducer(broadcast)
	if err != nil {
		t.Fatal(err)
	}
	fineName := "fine"
	fine, err := moqaudio.NewProducer(catalog, moqaudio.ProducerOptions{
		Input:     input,
		Output:    moqaudio.EncoderOutput{Codec: moqaudio.OpusCodec(), FrameDuration: 2500 * time.Microsecond},
		Track:     &fineName,
		Bandwidth: nil,
	})
	if err != nil {
		t.Fatal(err)
	}
	// 2.5 ms of silence at 48 kHz mono f32: exactly one encoded frame.
	if err := fine.Write(moqaudio.Frame{Timestamp: moq.TimestampFromScale(0, 48_000), Data: make([]byte, 120*4)}); err != nil {
		t.Fatal(err)
	}
	if err := fine.Finish(); err != nil {
		t.Fatal(err)
	}

	coarseName := "coarse"
	_, err = moqaudio.NewProducer(catalog, moqaudio.ProducerOptions{
		Input:     input,
		Output:    moqaudio.EncoderOutput{Codec: moqaudio.OpusCodec(), FrameDuration: 2 * time.Millisecond},
		Track:     &coarseName,
		Bandwidth: nil,
	})
	if !errors.Is(err, moq.ErrAudio) {
		t.Fatalf("err = %v, want ErrAudio: 2 ms is not an opus frame duration", err)
	}

	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestVideoPropertiesUseDefaultedFields(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	rotation := 315.0
	catalogProducer, err := moqmedia.NewCatalogProducer(broadcast)
	if err != nil {
		t.Fatal(err)
	}
	if err := catalogProducer.SetVideoProperties(moqmedia.VideoProperties{Rotation: &rotation}); err != nil {
		t.Fatal(err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

// TestDecodeVideoFrame pins a decoded frame owning its picture: it converts to
// either CPU layout on demand and stays readable after its consumer is
// cancelled, until Close. A surface decode also exposes the platform surface,
// and is refused where no surface variant exists.
func TestDecodeVideoFrame(t *testing.T) {
	t.Run("cpu", func(t *testing.T) { testDecodeVideoFrame(t, false) })
	t.Run("surface", func(t *testing.T) { testDecodeVideoFrame(t, true) })
}

func testDecodeVideoFrame(t *testing.T, surface bool) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	route, broadcast := newRoute(t, origin, "video-decode-frame", moq.RouteOptions{Hidden: true})
	track := "camera"
	catalogProducer, err := moqmedia.NewCatalogProducer(broadcast)
	if err != nil {
		t.Fatal(err)
	}
	video, err := moqvideo.NewProducer(ctx, catalogProducer, moqvideo.ProducerOptions{
		Input:     moqvideo.EncoderInput{Format: moqvideo.RgbaPixelFormat(), Width: 320, Height: 240, Framerate: moqvideo.FrameRate{Numerator: 30000, Denominator: 1001}},
		Output:    moqvideo.EncoderOutput{Codec: moqvideo.H264Codec(), Backend: moqvideo.SoftwareBackend()},
		Track:     &track,
		Bandwidth: nil,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := route.Announce(); err != nil {
		t.Fatal(err)
	}

	// Exercise an encoder that rested before the decoder subscribed.
	rgba := make([]byte, 320*240*4)
	for i := range rgba {
		rgba[i] = 0x80
	}
	if err := video.Cut(ctx); err != nil {
		t.Fatal(err)
	}
	for i := range 10 {
		if err := video.Write(ctx, moqvideo.Frame{Timestamp: moq.TimestampFromScale(uint64(i)*1001, 30_000), Data: rgba}); err != nil {
			t.Fatal(err)
		}
	}

	bc, err := origin.Consume().Request(ctx, "video-decode-frame", nil)
	if err != nil {
		t.Fatal(err)
	}
	catalog, err := moqmedia.CatalogSnapshot(ctx, bc)
	if err != nil {
		t.Fatal(err)
	}
	rendition, ok := catalog.Video[track]
	if !ok {
		t.Fatalf("catalog has no %q rendition: %v", track, catalog.Video)
	}

	output := moqvideo.DecoderOutput{Surface: surface, Delay: moq.Delay{MaxUnlimited: true}}
	if !surface {
		output.Backend = moqvideo.SoftwareBackend()
	}
	decoder, err := moqvideo.Subscribe(ctx, bc, moqvideo.TrackConfig{ID: track, Rendition: rendition, Output: output})
	if surface && runtime.GOOS != "darwin" {
		if !errors.Is(err, moq.ErrUnsupported) {
			t.Fatalf("surface decode off macOS: err = %v, want ErrUnsupported", err)
		}
		return
	}
	if err != nil {
		t.Fatal(err)
	}

	// Keep the encoder fed so the decoder sees frames after it joined.
	for i := 10; i < 40; i++ {
		if err := video.Write(ctx, moqvideo.Frame{Timestamp: moq.TimestampFromScale(uint64(i)*1001, 30_000), Data: rgba}); err != nil {
			t.Fatal(err)
		}
	}

	read, err := decoder.Next(ctx)
	if err != nil {
		t.Fatal(err)
	}
	decoded, ok := read.(moqvideo.ReadFrame)
	if !ok {
		t.Fatalf("next = %#v, want a frame", read)
	}
	frame := decoded.Frame
	defer frame.Close()

	decoder.Cancel()

	got, err := frame.Surface()
	if err != nil {
		t.Fatal(err)
	}
	if !surface {
		if got != nil {
			t.Fatalf("CPU decode surface = %#v, want nil", got)
		}
	} else if pb, ok := got.(moqvideo.SurfacePixelBuffer); !ok || pb.Pointer == 0 {
		t.Fatalf("surface = %#v, want a non-null SurfacePixelBuffer", got)
	}

	i420, err := frame.Pixels(moqvideo.I420PixelFormat())
	if err != nil {
		t.Fatal(err)
	}
	if want := int(frame.Width()) * int(frame.Height()) * 3 / 2; len(i420) != want {
		t.Fatalf("I420 length = %d, want %d", len(i420), want)
	}

	packed, err := frame.Pixels(moqvideo.RgbaPixelFormat())
	if err != nil {
		t.Fatal(err)
	}
	if want := int(frame.Width()) * int(frame.Height()) * 4; len(packed) != want {
		t.Fatalf("RGBA length = %d, want %d", len(packed), want)
	}
	for i := 3; i < len(packed); i += 4 {
		if packed[i] != 0xFF {
			t.Fatalf("RGBA alpha at %d = %#x, want 0xff", i, packed[i])
		}
	}

	if err := video.Finish(ctx); err != nil {
		t.Fatal(err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestWriteDatagramAndLargest(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	track, err := broadcast.CreateDatagrams("events", nil)
	if err != nil {
		t.Fatal(err)
	}
	consumer, err := track.Consume()
	if err != nil {
		t.Fatal(err)
	}
	if err := track.Write(moq.Datagram{Timestamp: moq.Unscaled(7), Payload: []byte("seven")}); err != nil {
		t.Fatal(err)
	}
	datagram, err := consumer.Recv(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if datagram == nil || datagram.Timestamp != moq.Unscaled(7) || string(datagram.Payload) != "seven" {
		t.Fatalf("got datagram %+v", datagram)
	}
	if err := track.Write(moq.Datagram{Timestamp: moq.Unscaled(8), Payload: []byte("next")}); err != nil {
		t.Fatal(err)
	}
	if err := consumer.SetPriority(12); err != nil {
		t.Fatal(err)
	}
	if priority, err := track.Priority(); err != nil || priority == nil || *priority != 12 {
		t.Fatalf("priority %v, error %v", priority, err)
	}
	consumer.Cancel()
	last := int8(12)
	if priority, err := track.PriorityChanged(ctx, &last); err != nil || priority != nil {
		t.Fatalf("priority %v, error %v", priority, err)
	}
	if err := track.Finish(); err != nil {
		t.Fatal(err)
	}
	track.Close()
	track.Close() // closing again does nothing
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

// An omitted max age is zero, MaxAgeUnlimited sets no limit and wins over MaxAge, and a
// received info republishes unchanged.
func TestTrackInfoMaxAge(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	two := 2 * time.Second
	cases := []struct {
		info *moq.TrackInfo
		want moq.TrackInfo
	}{
		{nil, moq.TrackInfo{}},
		{&moq.TrackInfo{}, moq.TrackInfo{}},
		{&moq.TrackInfo{MaxAge: two}, moq.TrackInfo{MaxAge: two}},
		{&moq.TrackInfo{MaxAgeUnlimited: true}, moq.TrackInfo{MaxAgeUnlimited: true}},
		{&moq.TrackInfo{MaxAge: two, MaxAgeUnlimited: true}, moq.TrackInfo{MaxAgeUnlimited: true}},
	}
	info := func(name string, in *moq.TrackInfo) moq.TrackInfo {
		track, err := broadcast.PublishTrack(name, in)
		if err != nil {
			t.Fatal(err)
		}
		consumer, err := track.Consume(nil)
		if err != nil {
			t.Fatal(err)
		}
		return consumer.Info()
	}
	for i, c := range cases {
		got := info(fmt.Sprint(i), c.info)
		if got.MaxAge != c.want.MaxAge || got.MaxAgeUnlimited != c.want.MaxAgeUnlimited {
			t.Errorf("case %d: Info() = %+v, want %+v", i, got, c.want)
		}
		again := info(fmt.Sprint("again", i), &got)
		if again.MaxAge != got.MaxAge || again.MaxAgeUnlimited != got.MaxAgeUnlimited {
			t.Errorf("case %d: republished Info() = %+v, want %+v", i, again, got)
		}
	}
	if _, err := broadcast.PublishTrack("negative", &moq.TrackInfo{MaxAge: -time.Second}); err == nil {
		t.Error("a negative max age was accepted")
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

// A refresh survives the record mapping both ways, the zero value reads back as
// none, and a negative interval is refused.
func TestTrackInfoRefresh(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	ratio, interval := uint32(2), 500*time.Millisecond
	for i, in := range []moq.TrackRefresh{{}, {Ratio: &ratio, Interval: &interval}} {
		track, err := broadcast.PublishTrack(fmt.Sprint(i), &moq.TrackInfo{Refresh: in})
		if err != nil {
			t.Fatal(err)
		}
		consumer, err := track.Consume(nil)
		if err != nil {
			t.Fatal(err)
		}
		got := consumer.Info().Refresh
		if (got.Ratio == nil) != (in.Ratio == nil) || (got.Ratio != nil && *got.Ratio != *in.Ratio) {
			t.Errorf("case %d: Ratio = %v, want %v", i, got.Ratio, in.Ratio)
		}
		if (got.Interval == nil) != (in.Interval == nil) || (got.Interval != nil && *got.Interval != *in.Interval) {
			t.Errorf("case %d: Interval = %v, want %v", i, got.Interval, in.Interval)
		}
	}
	negative := -time.Second
	if _, err := broadcast.PublishTrack("negative", &moq.TrackInfo{Refresh: moq.TrackRefresh{Interval: &negative}}); err == nil {
		t.Error("a negative refresh interval was accepted")
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

// Refresh waits until a subscriber asks for a group, and a cancelled wait returns
// the context's error.
func TestTrackDemandRefresh(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	info := timedInfo()
	ratio := uint32(0)
	info.Refresh.Ratio = &ratio
	track, err := broadcast.PublishTrack("status", info)
	if err != nil {
		t.Fatal(err)
	}
	demand, err := track.Demand()
	if err != nil {
		t.Fatal(err)
	}
	if err := demand.Refresh(newCancelOnWait()); !errors.Is(err, context.Canceled) {
		t.Fatalf("Refresh error = %v, want context.Canceled", err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()
	consumer, err := track.ConsumeOrdered(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer consumer.Cancel()
	if err := demand.Refresh(ctx); err != nil {
		t.Fatalf("Refresh error = %v, want the first group asked for", err)
	}
	demand.Cancel()
	if _, err := demand.WantedChanged(ctx); !errors.Is(err, moq.ErrCancelled) {
		t.Fatalf("WantedChanged after Cancel = %v, want ErrCancelled", err)
	}
}

// A subscriber's Refresh returns once the publisher reads the request, and a
// cancelled one returns the context's error.
func TestTrackConsumerRefresh(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	info := timedInfo()
	ratio := uint32(0)
	info.Refresh.Ratio = &ratio
	track, err := broadcast.PublishTrack("status", info)
	if err != nil {
		t.Fatal(err)
	}
	demand, err := track.Demand()
	if err != nil {
		t.Fatal(err)
	}
	consumer, err := track.ConsumeOrdered(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer consumer.Cancel()
	// A delta after the first frame puts the group past a ratio of 0.
	group, err := track.AppendGroup(moq.Frame{Payload: []byte("key"), Timestamp: ts(0)})
	if err != nil {
		t.Fatal(err)
	}
	if err := group.WriteFrame(moq.Frame{Payload: []byte("delta"), Timestamp: ts(0)}); err != nil {
		t.Fatal(err)
	}
	if err := consumer.Refresh(newCancelOnWait()); !errors.Is(err, context.Canceled) {
		t.Fatalf("Refresh error = %v, want context.Canceled", err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()
	sent := make(chan error, 1)
	go func() { sent <- consumer.Refresh(ctx) }()
	if err := demand.Refresh(ctx); err != nil {
		t.Fatalf("demand Refresh error = %v, want the request", err)
	}
	if err := <-sent; err != nil {
		t.Fatalf("Refresh error = %v, want sent", err)
	}
}

// A compression survives the record mapping both ways, and nil reads back as none.
func TestTrackInfoCompression(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	for i, in := range []*moq.Compression{nil, moq.DeflateCompression()} {
		track, err := broadcast.PublishTrack(fmt.Sprint(i), &moq.TrackInfo{Compression: in})
		if err != nil {
			t.Fatal(err)
		}
		consumer, err := track.ConsumeOrdered(nil)
		if err != nil {
			t.Fatal(err)
		}
		got := consumer.Info().Compression
		if in == nil && got != nil {
			t.Errorf("case %d: Compression = %s, want none", i, got.Name())
		}
		if in != nil && (got == nil || got.Name() != "deflate") {
			t.Errorf("case %d: Compression = %v, want deflate", i, got)
		}
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestBroadcastConsumerClosed(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}
	closed := make(chan error, 1)
	go func() { closed <- consumer.Closed(ctx) }()
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
	if err := <-closed; err != nil {
		t.Fatal(err)
	}
}

func TestFetchGroupAndServeDynamicMiss(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	track, err := broadcast.PublishTrack("events", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	// Its last use is Requests below, after which a collection would drop the track mid-fetch.
	defer track.Close()
	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}

	cached, err := track.AppendGroup(moq.Frame{Payload: []byte("cached"), Timestamp: ts(0)})
	if err != nil {
		t.Fatal(err)
	}
	if err := cached.Finish(); err != nil {
		t.Fatal(err)
	}

	fetched, err := consumer.FetchGroup(ctx, "events", 0, &moq.FetchGroupOptions{Priority: 3})
	if err != nil {
		t.Fatal(err)
	}
	frame, err := fetched.ReadFrame(ctx)
	if err != nil || frame == nil || string(frame.Payload) != "cached" {
		t.Fatalf("cached fetch: frame=%+v err=%v", frame, err)
	}

	dynamic, err := track.Requests()
	if err != nil {
		t.Fatal(err)
	}
	type fetchResult struct {
		group *moq.GroupConsumer
		err   error
	}
	result := make(chan fetchResult, 1)
	go func() {
		group, err := consumer.FetchGroup(ctx, "events", 7, &moq.FetchGroupOptions{Priority: 11})
		result <- fetchResult{group: group, err: err}
	}()

	fill, err := dynamic.RequestedFill(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if priority, err := fill.Priority(); err != nil || fill.Start() != (moq.Position{Group: 7, Frame: 0}) || fill.Floor() != 7 || fill.End() != 8 || priority != 11 {
		t.Fatalf("unexpected fill: start=%+v floor=%d end=%d priority=%d err=%v", fill.Start(), fill.Floor(), fill.End(), priority, err)
	}
	if wanted := fill.Wanted(); wanted == nil || *wanted != 7 {
		t.Fatalf("unexpected fill: wanted=%v", wanted)
	}
	if !fill.IsWanted(7) || fill.IsWanted(8) {
		t.Fatalf("unexpected wants: 7=%v 8=%v", fill.IsWanted(7), fill.IsWanted(8))
	}
	produced, err := fill.Accept(7)
	if err != nil {
		t.Fatal(err)
	}
	if err := produced.WriteFrame(moq.Frame{Payload: []byte("archive"), Timestamp: ts(7)}); err != nil {
		t.Fatal(err)
	}
	if err := produced.Finish(); err != nil {
		t.Fatal(err)
	}

	res := <-result
	if res.err != nil {
		t.Fatal(res.err)
	}
	frame, err = res.group.ReadFrame(ctx)
	if err != nil || frame == nil || string(frame.Payload) != "archive" {
		t.Fatalf("dynamic fetch: frame=%+v err=%v", frame, err)
	}
	fill.Cancel()
	if _, err := fill.Priority(); !errors.Is(err, moq.ErrCancelled) {
		t.Fatalf("priority after cancel: err=%v, want ErrCancelled", err)
	}
}

func TestUnknownFormat(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	// A bad format is no longer expressible: it is an enum. Bad init bytes still are.
	if _, err := moqmedia.NewAudioTrackProducer(broadcast, moqmedia.Named{}, moqmedia.AudioInit{Format: moqmedia.OpusAudioFormat(), Data: nil}); err == nil {
		t.Fatal("expected error for unknown format")
	}
}

func TestLocalPublishConsumeAudio(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	route, broadcast := newRoute(t, origin, "live", moq.RouteOptions{Hidden: true})
	media, err := moqmedia.NewAudioTrackProducer(broadcast, moqmedia.Named{}, moqmedia.AudioInit{Format: moqmedia.OpusAudioFormat(), Data: opusHead()})
	if err != nil {
		t.Fatal(err)
	}
	if err := route.Announce(); err != nil {
		t.Fatal(err)
	}

	consumer := origin.Consume()
	announced, err := consumer.Announced(moq.AnnounceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer announced.Cancel()

	ann := nextAnnounced(t, ctx, announced)
	if ann.Prefix != "live" {
		t.Fatalf("prefix = %q, want %q", ann.Prefix, "live")
	}

	bc, err := consumer.Request(ctx, ann.Prefix, nil)
	if err != nil {
		t.Fatal(err)
	}

	catalog, err := moqmedia.CatalogSnapshot(ctx, bc)
	if err != nil {
		t.Fatal(err)
	}
	if len(catalog.Audio) != 1 || len(catalog.Video) != 0 {
		t.Fatalf("catalog audio=%d video=%d, want 1/0", len(catalog.Audio), len(catalog.Video))
	}

	var trackName string
	var audio moqmedia.Audio
	for name, a := range catalog.Audio {
		trackName, audio = name, a
	}
	if audio.Codec != "opus" || audio.SampleRate != 48000 || audio.ChannelCount != 2 {
		t.Fatalf("audio = %+v, want opus/48000/2", audio)
	}

	mediaConsumer, err := moqmedia.NewTrackConsumer(ctx, bc, moqmedia.TrackConfig{Rendition: moqmedia.AudioRendition(trackName, audio)})
	if err != nil {
		t.Fatal(err)
	}
	defer mediaConsumer.Cancel()

	payload := []byte("opus audio payload data")
	if err := media.WriteFrame(moq.Frame{Payload: payload, Timestamp: ts(1_000_000)}); err != nil {
		t.Fatal(err)
	}

	read, err := mediaConsumer.Next(ctx)
	if err != nil {
		t.Fatal(err)
	}
	value, ok := read.(moqmedia.ReadFrame)
	if !ok {
		t.Fatalf("expected a media frame, got %T", read)
	}
	frame := &value.Frame
	if string(frame.Payload) != string(payload) || durationOf(t, frame.Timestamp) != time.Second {
		t.Fatalf("frame = %+v, want payload=%q ts=1000000", frame, payload)
	}

	// The same group, received raw in arrival order and decoded with the rendition.
	track, err := bc.SubscribeTrack(ctx, trackName, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer track.Cancel()
	group, err := track.RecvGroup(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if group == nil {
		t.Fatal("expected a group")
	}
	decoded, err := moqmedia.NewGroupConsumer(group, moqmedia.AudioRendition(trackName, audio))
	if err != nil {
		t.Fatal(err)
	}
	defer decoded.Cancel()
	frame, err = decoded.Next(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if frame == nil || string(frame.Payload) != string(payload) || durationOf(t, frame.Timestamp) != time.Second {
		t.Fatalf("decoded frame = %+v, want payload=%q ts=1000000", frame, payload)
	}
}

func TestTrackPublishConsume(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	track, err := broadcast.PublishTrack("data", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	consumer, err := track.ConsumeOrdered(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer consumer.Cancel()

	if err := track.WriteFrame(moq.Frame{Payload: []byte("hello"), Timestamp: ts(12_345)}); err != nil {
		t.Fatal(err)
	}

	frame, err := consumer.ReadFrame(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if frame == nil {
		t.Fatal("expected a frame")
	}
	if string(frame.Payload) != "hello" || !sameTime(frame.Timestamp, ts(12_345)) {
		t.Fatalf("frame = %+v, want payload=hello ts=12345", frame)
	}

	group, err := track.AppendGroup(moq.Frame{Payload: []byte("group"), Timestamp: ts(23_456)})
	if err != nil {
		t.Fatal(err)
	}
	groupConsumer, err := group.Consume()
	if err != nil {
		t.Fatal(err)
	}
	defer groupConsumer.Cancel()
	if err := group.Finish(); err != nil {
		t.Fatal(err)
	}
	frame, err = groupConsumer.ReadFrame(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if frame == nil {
		t.Fatal("expected a group frame")
	}
	if string(frame.Payload) != "group" || !sameTime(frame.Timestamp, ts(23_456)) {
		t.Fatalf("frame = %+v, want payload=group ts=23456", frame)
	}
}

func TestSubscribeMetaReadsHeaders(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	track, err := broadcast.PublishTrack("video", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}
	meta, err := consumer.SubscribeMeta(ctx, "video", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer meta.Cancel()

	group, err := track.AppendGroup(moq.Frame{Payload: []byte("key"), Timestamp: ts(0)})
	if err != nil {
		t.Fatal(err)
	}
	if err := group.WriteFrame(moq.Frame{Payload: []byte{}, Timestamp: ts(1)}); err != nil {
		t.Fatal(err)
	}
	if err := group.Finish(); err != nil {
		t.Fatal(err)
	}
	if err := track.Finish(); err != nil {
		t.Fatal(err)
	}

	var starts []uint64
	var headers []moq.FrameHeader
	for group, err := range meta.GroupsAsArrived(ctx) {
		if err != nil {
			t.Fatal(err)
		}
		starts = append(starts, group.Start())
		for header, err := range group.All(ctx) {
			if err != nil {
				t.Fatal(err)
			}
			headers = append(headers, *header)
		}
	}
	want := []moq.FrameHeader{{Size: 3, Timestamp: ts(0)}, {Size: 0, Timestamp: ts(1)}}
	if !slices.Equal(starts, []uint64{0}) || !reflect.DeepEqual(headers, want) {
		t.Fatalf("starts = %v, headers = %+v, want [0] and %+v", starts, headers, want)
	}
}

func TestAscendingSubscriptionReadsCachedBacklogOldestFirst(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	// No publisher age limit, so the superseded backlog stays readable.
	info := timedInfo()
	info.MaxAgeUnlimited = true
	track, err := broadcast.PublishTrack("backlog", info)
	if err != nil {
		t.Fatal(err)
	}
	for i := range 3 {
		group, err := track.AppendGroup(moq.Frame{Payload: []byte("x"), Timestamp: ts(uint64(i) * 1000)})
		if err != nil {
			t.Fatal(err)
		}
		if err := group.Finish(); err != nil {
			t.Fatal(err)
		}
	}

	order := moq.OrderAscending
	start := moq.Unscaled(0)
	consumer, err := track.ConsumeOrdered(&moq.Subscription{
		Delay:  moq.Delay{Max: 10 * time.Second},
		Ranges: []moq.Range{{Start: &start, Order: &order}},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer consumer.Cancel()

	var starts []uint64
	for range 3 {
		group, err := consumer.NextGroup(ctx)
		if err != nil {
			t.Fatal(err)
		}
		if group == nil {
			t.Fatal("expected a group")
		}
		starts = append(starts, group.Start())
	}
	if !slices.Equal(starts, []uint64{0, 1_000, 2_000}) {
		t.Fatalf("starts = %v, want [0 1000 2000]", starts)
	}
}

func TestTrackSparseGroupsAndKnownEnd(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	track, err := broadcast.PublishTrack("sparse", nil)
	if err != nil {
		t.Fatal(err)
	}
	group, err := track.AppendGroup(moq.Frame{Timestamp: moq.Unscaled(2)})
	if err != nil {
		t.Fatal(err)
	}
	if group.Start() != 2 {
		t.Fatalf("start = %d, want 2", group.Start())
	}
	if err := group.Finish(); err != nil {
		t.Fatal(err)
	}
	if err := track.FinishAt(5); err != nil {
		t.Fatal(err)
	}
	group, err = track.AppendGroup(moq.Frame{Timestamp: moq.Unscaled(4)})
	if err != nil {
		t.Fatal(err)
	}
	if err := group.Finish(); err != nil {
		t.Fatal(err)
	}
	if _, err := track.AppendGroup(moq.Frame{Timestamp: moq.Unscaled(5)}); err == nil {
		t.Fatal("expected group at final start to fail")
	}
	if err := track.Finish(); err != nil {
		t.Fatal(err)
	}
}

func TestDynamicTrackRequest(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	dynamic, err := broadcast.Requests()
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()

	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}

	type subscribeResult struct {
		track *moq.OrderedTrackConsumer
		err   error
	}
	subscribe := make(chan subscribeResult, 1)
	go func() {
		track, err := consumer.SubscribeTrackOrdered(ctx, "events", nil)
		subscribe <- subscribeResult{track: track, err: err}
	}()

	request, err := dynamic.RequestedTrack(ctx)
	if err != nil {
		t.Fatal(err)
	}
	name, err := request.Name()
	if err != nil {
		t.Fatal(err)
	}
	if name != "events" {
		t.Fatalf("request name = %q, want events", name)
	}

	track, err := request.Accept(timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	payload := []byte("hello dynamic track")
	if err := track.WriteFrame(moq.Frame{Payload: payload, Timestamp: ts(0)}); err != nil {
		t.Fatal(err)
	}

	var trackConsumer *moq.OrderedTrackConsumer
	select {
	case res := <-subscribe:
		if res.err != nil {
			t.Fatal(res.err)
		}
		trackConsumer = res.track
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	defer trackConsumer.Cancel()

	frame, err := trackConsumer.ReadFrame(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if frame == nil || string(frame.Payload) != string(payload) || !sameTime(frame.Timestamp, ts(0)) {
		t.Fatalf("frame = %+v, want payload=%q ts=0", frame, payload)
	}
	if err := track.Finish(); err != nil {
		t.Fatal(err)
	}
}

func TestDynamicTrackRequestCanPublishAudio(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	dynamic, err := broadcast.Requests()
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()

	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}

	type subscribeResult struct {
		media *moqmedia.TrackConsumer
		err   error
	}
	subscribe := make(chan subscribeResult, 1)
	go func() {
		media, err := moqmedia.NewTrackConsumer(ctx, consumer, moqmedia.TrackConfig{Rendition: moqmedia.AudioRendition("requested-audio", moqmedia.Audio{Codec: "opus", SampleRate: 48000, ChannelCount: 2, Enabled: true, Container: moqmedia.LegacyContainer()})})
		subscribe <- subscribeResult{media: media, err: err}
	}()

	request, err := dynamic.RequestedTrack(ctx)
	if err != nil {
		t.Fatal(err)
	}
	name, err := request.Name()
	if err != nil {
		t.Fatal(err)
	}
	if name != "requested-audio" {
		t.Fatalf("request name = %q, want requested-audio", name)
	}

	media, err := moqmedia.NewAudioTrackProducer(broadcast, moqmedia.Requested{Request: request}, moqmedia.AudioInit{Format: moqmedia.OpusAudioFormat(), Data: opusHead()})
	if err != nil {
		t.Fatal(err)
	}
	mediaDemand, err := media.Demand()
	if err != nil {
		t.Fatal(err)
	}
	mediaName := mediaDemand.Name()
	if mediaName != "requested-audio" {
		t.Fatalf("media name = %q, want requested-audio", mediaName)
	}
	if _, err := request.Name(); !errors.Is(err, moq.ErrAlreadyResponded) {
		t.Fatalf("request name after accept error = %v, want ErrAlreadyResponded", err)
	}

	var mediaConsumer *moqmedia.TrackConsumer
	select {
	case res := <-subscribe:
		if res.err != nil {
			t.Fatal(res.err)
		}
		mediaConsumer = res.media
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	defer mediaConsumer.Cancel()

	payload := []byte("dynamic opus frame")
	if err := media.WriteFrame(moq.Frame{Payload: payload, Timestamp: ts(20_000)}); err != nil {
		t.Fatal(err)
	}

	read, err := mediaConsumer.Next(ctx)
	if err != nil {
		t.Fatal(err)
	}
	value, ok := read.(moqmedia.ReadFrame)
	if !ok {
		t.Fatalf("expected a media frame, got %T", read)
	}
	frame := &value.Frame
	if string(frame.Payload) != string(payload) || durationOf(t, frame.Timestamp) != 20*time.Millisecond {
		t.Fatalf("frame = %+v, want payload=%q ts=20000", frame, payload)
	}
	// The explicit pause marker is an encoder end even while the track stays open. The importer
	// reads the packet's duration from its TOC byte ('d' is a 10ms hybrid frame), and the marker
	// sits one microsecond before that frame's end, so what resumes there starts after it.
	if err := media.Discontinuity(); err != nil {
		t.Fatal(err)
	}
	if err := media.Finish(); err != nil {
		t.Fatal(err)
	}
	end, err := mediaConsumer.Next(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if value, ok := end.(moqmedia.ReadEnd); !ok || durationOf(t, value.End) != 30*time.Millisecond-time.Microsecond {
		t.Fatalf("expected encoder end at 29999us, got %T %+v", end, end)
	}
	if next, err := mediaConsumer.Next(ctx); next != nil || err != nil {
		t.Fatalf("after finish: %v %v", next, err)
	}
}

// TestRecvGroupCancelRace exercises the core bridge.Call path under -race:
// the native RecvGroup runs on an internal goroutine while ctx ending triggers a
// concurrent Cancel on the same consumer. No group is ever written, so each read
// blocks until the cancel. The race detector flags any unsynchronized access
// between the in-flight call and the cancel.
func TestRecvGroupCancelRace(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	var wg sync.WaitGroup
	for i := 0; i < 16; i++ {
		track, err := broadcast.PublishTrack(fmt.Sprintf("t%d", i), nil)
		if err != nil {
			t.Fatal(err)
		}
		consumer, err := track.Consume(nil)
		if err != nil {
			t.Fatal(err)
		}

		wg.Add(1)
		go func(c *moq.TrackConsumer) {
			defer wg.Done()
			// Returns ctx.Err(); we only care that it returns without a data
			// race or panic.
			_, _ = c.RecvGroup(newCancelOnWait())
		}(consumer)
	}
	wg.Wait()
}

// TestRecvGroupCancelKeepsConsumer confirms a cancelled read aborts only
// itself: the same consumer still receives the next group.
func TestRecvGroupCancelKeepsConsumer(t *testing.T) {

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	track, err := broadcast.PublishTrack("x", nil)
	if err != nil {
		t.Fatal(err)
	}
	consumer, err := track.Consume(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer consumer.Cancel()

	if _, err := consumer.RecvGroup(newCancelOnWait()); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled RecvGroup = %v, want context.Canceled", err)
	}

	group, err := track.AppendGroup(moq.Frame{Timestamp: moq.Unscaled(0)})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	got, err := consumer.RecvGroup(ctx)
	if err != nil {
		t.Fatalf("RecvGroup after cancel = %v", err)
	}
	if got == nil || got.Start() != group.Start() {
		t.Fatalf("RecvGroup after cancel = %v, want group %d", got, group.Start())
	}
}

// TestConsumerCancelConcurrent confirms Cancel is safe to call repeatedly from
// multiple goroutines (it underlies every stream's cleanup and Close path).
func TestConsumerCancelConcurrent(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	track, err := broadcast.PublishTrack("x", nil)
	if err != nil {
		t.Fatal(err)
	}
	consumer, err := track.ConsumeOrdered(nil)
	if err != nil {
		t.Fatal(err)
	}

	var wg sync.WaitGroup
	for i := 0; i < 8; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			consumer.Cancel()
		}()
	}
	wg.Wait()
}

// TestRequestCancelKeepsTheOrigin cancels a Request parked on a
// dynamic handler, then proves the origin still resolves: the cancel has to abort
// that one request rather than the consumer it was made on.
func TestRequestCancelKeepsTheOrigin(t *testing.T) {
	origin := newOrigin(t)
	dynamic, err := origin.Claim("", moq.RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()
	consumer := origin.Consume()

	waitCtx, waitCancel := context.WithTimeout(context.Background(), testTimeout)
	defer waitCancel()

	ctx, cancel := context.WithCancel(context.Background())
	requested := make(chan error, 1)
	go func() {
		_, err := consumer.Request(ctx, "never/served", nil)
		requested <- err
	}()

	// Take the request but never answer it, so the cancel lands on a call that is
	// genuinely parked rather than one that has not started.
	pending, err := dynamic.Requested(waitCtx)
	if err != nil {
		t.Fatal(err)
	}
	cancel()

	select {
	case err := <-requested:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("err = %v, want context.Canceled", err)
		}
	case <-waitCtx.Done():
		t.Fatal("Request did not return after its context was cancelled")
	}
	_ = pending.Reject(0)

	// The same consumer resolves the next path, which it could not do if the
	// cancel had torn the origin down.
	resolved := make(chan error, 1)
	go func() {
		_, err := consumer.Request(waitCtx, "later/served", nil)
		resolved <- err
	}()

	next, err := dynamic.Requested(waitCtx)
	if err != nil {
		t.Fatal(err)
	}
	served, err := next.Route(moq.RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer served.Cancel()
	select {
	case err := <-resolved:
		if err != nil {
			t.Fatal(err)
		}
	case <-waitCtx.Done():
		t.Fatal(waitCtx.Err())
	}
}

// TestSubscribeTrackCancelKeepsTheBroadcast cancels a SubscribeTrack parked on a
// dynamic producer that has not accepted the track, then subscribes again on the
// same broadcast consumer.
func TestSubscribeTrackCancelKeepsTheBroadcast(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	dynamic, err := broadcast.Requests()
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()

	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}

	waitCtx, waitCancel := context.WithTimeout(context.Background(), testTimeout)
	defer waitCancel()

	ctx, cancel := context.WithCancel(context.Background())
	subscribed := make(chan error, 1)
	go func() {
		_, err := consumer.SubscribeTrackOrdered(ctx, "never", nil)
		subscribed <- err
	}()

	pending, err := dynamic.RequestedTrack(waitCtx)
	if err != nil {
		t.Fatal(err)
	}
	cancel()

	select {
	case err := <-subscribed:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("err = %v, want context.Canceled", err)
		}
	case <-waitCtx.Done():
		t.Fatal("SubscribeTrack did not return after its context was cancelled")
	}
	_ = pending.Reject(0)

	resolved := make(chan error, 1)
	go func() {
		_, err := consumer.SubscribeTrackOrdered(waitCtx, "later", nil)
		resolved <- err
	}()

	next, err := dynamic.RequestedTrack(waitCtx)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := next.Accept(nil); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-resolved:
		if err != nil {
			t.Fatal(err)
		}
	case <-waitCtx.Done():
		t.Fatal(waitCtx.Err())
	}
}

// TestUsedCancelKeepsTheTrack cancels a demand Used wait, which has no
// object-wide cancel to fall back on, and confirms the track still publishes.
func TestUsedCancelKeepsTheTrack(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	track, err := broadcast.PublishTrack("status", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	demand, err := track.Demand()
	if err != nil {
		t.Fatal(err)
	}

	if err := untilWanted(newCancelOnWait(), demand, true); !errors.Is(err, context.Canceled) {
		t.Fatalf("untilWanted error = %v, want context.Canceled", err)
	}

	readCtx, readCancel := context.WithTimeout(context.Background(), testTimeout)
	defer readCancel()

	consumer, err := track.ConsumeOrdered(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer consumer.Cancel()
	if err := untilWanted(readCtx, demand, true); err != nil {
		t.Fatal(err)
	}

	payload := []byte("still publishing")
	if err := track.WriteFrame(moq.Frame{Payload: payload, Timestamp: ts(0)}); err != nil {
		t.Fatal(err)
	}
	frame, err := consumer.ReadFrame(readCtx)
	if err != nil {
		t.Fatal(err)
	}
	if frame == nil || string(frame.Payload) != string(payload) {
		t.Fatalf("frame = %+v, want payload=%q", frame, payload)
	}
}

// requested subscribes to name and returns the request the subscribe makes, with a wait for the
// subscribe, which answering the request completes.
func requested(ctx context.Context, t *testing.T, consumer *moq.BroadcastConsumer, dynamic *moq.BroadcastRequests, name string) (*moq.TrackRequest, func() *moq.OrderedTrackConsumer) {
	t.Helper()
	type subscribed struct {
		track *moq.OrderedTrackConsumer
		err   error
	}
	subscribe := make(chan subscribed, 1)
	go func() {
		track, err := consumer.SubscribeTrackOrdered(ctx, name, nil)
		subscribe <- subscribed{track, err}
	}()
	request, err := dynamic.RequestedTrack(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if got, err := request.Name(); err != nil || got != name {
		t.Fatalf("request name = %q, %v; want %s", got, err, name)
	}
	return request, func() *moq.OrderedTrackConsumer {
		t.Helper()
		res := <-subscribe
		if res.err != nil {
			t.Fatal(res.err)
		}
		return res.track
	}
}

// TestCloseEndsAnOnDemandTrack closes an idle track, which ends, then an upfront one a reader
// joined, which fails the reader, then one a request served while read, which the broadcast asks
// for again.
func TestCloseEndsAnOnDemandTrack(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()
	dynamic, err := broadcast.Requests()
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()
	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	idle, err := broadcast.PublishTrack("idle", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	demand, err := idle.Demand()
	if err != nil {
		t.Fatal(err)
	}
	if err := untilWanted(ctx, demand, false); err != nil {
		t.Fatal(err)
	}
	idle.Close()
	if err := untilWanted(ctx, demand, true); !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("untilWanted after Close = %v, want ErrClosed", err)
	}

	upfront, err := broadcast.PublishTrack("upfront", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	reader, err := consumer.SubscribeTrackOrdered(ctx, "upfront", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Cancel()
	upfront.Close()
	if _, err := reader.ReadFrame(ctx); !errors.Is(err, moq.ErrDropped) {
		t.Fatalf("ReadFrame of a closed upfront track = %v, want ErrDropped", err)
	}

	request, subscribed := requested(ctx, t, consumer, dynamic, "status")
	track, err := request.Accept(timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	late := subscribed()
	defer late.Cancel()
	track.Close()

	request, err = dynamic.RequestedTrack(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if name, err := request.Name(); err != nil || name != "status" {
		t.Fatalf("request name = %q, %v; want status", name, err)
	}
	next, err := request.Accept(timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	payload := []byte("served again")
	if err := next.WriteFrame(moq.Frame{Payload: payload, Timestamp: ts(0)}); err != nil {
		t.Fatal(err)
	}
	frame, err := late.ReadFrame(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if frame == nil || string(frame.Payload) != string(payload) {
		t.Fatalf("frame = %+v, want payload=%q", frame, payload)
	}
}

// TestNativeEncodersServeARenewal serves a track asked for again after the encoder serving its
// request was closed while read with an encoder on the renewal, given the same options.
func TestNativeEncodersServeARenewal(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()
	dynamic, err := broadcast.Requests()
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()
	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}
	catalog, err := moqmedia.NewCatalogProducer(broadcast)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	// Close the producer serving a request a reader made, returning the renewal for it.
	renewal := func(name string, subscribed func() *moq.OrderedTrackConsumer, close func()) (*moq.OrderedTrackConsumer, *moq.TrackRequest) {
		t.Helper()
		late := subscribed()
		close()
		request, err := dynamic.RequestedTrack(ctx)
		if err != nil {
			t.Fatal(err)
		}
		if got, err := request.Name(); err != nil || got != name {
			t.Fatalf("request name = %q, %v; want %s", got, err, name)
		}
		return late, request
	}
	read := func(late *moq.OrderedTrackConsumer) {
		t.Helper()
		frame, err := late.ReadFrame(ctx)
		if err != nil || frame == nil {
			t.Fatalf("frame = %+v, %v; want one", frame, err)
		}
		late.Cancel()
	}

	mic := "mic"
	audioOptions := moqaudio.ProducerOptions{
		Input:  moqaudio.EncoderInput{Format: moqaudio.F32SampleFormat(), SampleRate: 48000, Channels: 1},
		Output: moqaudio.EncoderOutput{Codec: moqaudio.OpusCodec(), FrameDuration: 20 * time.Millisecond},
	}
	request, subscribed := requested(ctx, t, consumer, dynamic, mic)
	audio, err := moqaudio.NewRequestedProducer(catalog, request, audioOptions)
	if err != nil {
		t.Fatal(err)
	}
	late, request := renewal(mic, subscribed, audio.Close)
	if audio, err = moqaudio.NewRequestedProducer(catalog, request, audioOptions); err != nil {
		t.Fatal(err)
	}
	for i := range 3 {
		if err := audio.Write(moqaudio.Frame{Timestamp: moq.TimestampFromScale(uint64(i)*960, 48_000), Data: make([]byte, 960*4)}); err != nil {
			t.Fatal(err)
		}
	}
	read(late)

	camera := "camera"
	videoOptions := moqvideo.ProducerOptions{
		Input:  moqvideo.EncoderInput{Format: moqvideo.RgbaPixelFormat(), Width: 320, Height: 240, Framerate: moqvideo.FrameRate{Numerator: 30, Denominator: 1}},
		Output: moqvideo.EncoderOutput{Codec: moqvideo.H264Codec(), Backend: moqvideo.SoftwareBackend()},
	}
	request, subscribed = requested(ctx, t, consumer, dynamic, camera)
	video, err := moqvideo.NewRequestedProducer(ctx, catalog, request, videoOptions)
	if err != nil {
		t.Fatal(err)
	}
	late, request = renewal(camera, subscribed, video.Close)
	if video, err = moqvideo.NewRequestedProducer(ctx, catalog, request, videoOptions); err != nil {
		t.Fatal(err)
	}
	if err := video.Write(ctx, moqvideo.Frame{Timestamp: moq.TimestampFromScale(0, 30), Data: make([]byte, 320*240*4)}); err != nil {
		t.Fatal(err)
	}
	if err := video.Finish(ctx); err != nil {
		t.Fatal(err)
	}
	read(late)
}

// TestCancelDoesNotLeakGoroutines parks many subscribes on a dynamic producer
// that never answers, cancels them all, and waits for the goroutine count to come
// back. Each parked call holds a goroutine inside cgo, so a cancel that returned
// ctx.Err() without aborting the native task would strand all of them.
func TestCancelDoesNotLeakGoroutines(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	dynamic, err := broadcast.Requests()
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()

	consumer, err := broadcast.Consume()
	if err != nil {
		t.Fatal(err)
	}

	waitCtx, waitCancel := context.WithTimeout(context.Background(), testTimeout)
	defer waitCancel()

	const parked = 32
	baseline := runtime.NumGoroutine()

	ctx, cancel := context.WithCancel(context.Background())
	var wg sync.WaitGroup
	for i := range parked {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			_, err := consumer.SubscribeTrackOrdered(ctx, fmt.Sprintf("never-%d", i), nil)
			if !errors.Is(err, context.Canceled) {
				t.Errorf("SubscribeTrack error = %v, want context.Canceled", err)
			}
		}(i)
	}

	// Drain the requests so every subscribe is parked on one before we cancel.
	pending := make([]*moq.TrackRequest, 0, parked)
	for range parked {
		request, err := dynamic.RequestedTrack(waitCtx)
		if err != nil {
			t.Fatal(err)
		}
		pending = append(pending, request)
	}

	cancel()
	wg.Wait()

	// The requests stay pending on purpose: nothing but the cancel can unwind the
	// native subscribes, so a count that comes back proves the cancel reached them.
	// Allow the scheduler some slack rather than the 32 a leak would leave behind.
	deadline := time.Now().Add(testTimeout)
	for runtime.NumGoroutine() > baseline+parked/4 {
		if time.Now().After(deadline) {
			t.Fatalf("goroutines = %d, want back near the baseline of %d", runtime.NumGoroutine(), baseline)
		}
		time.Sleep(10 * time.Millisecond)
	}

	runtime.KeepAlive(pending)
	for _, request := range pending {
		_ = request.Reject(0)
	}
}

func TestBroadcastIsReachableOnlyWhileAnnounced(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	route, broadcast := newRoute(t, origin, "live", moq.RouteOptions{Hidden: true})
	if _, err := broadcast.PublishTrack("events", nil); err != nil {
		t.Fatal(err)
	}
	consumer := origin.Consume()
	if _, err := consumer.Request(ctx, "live", nil); err == nil {
		t.Fatal("an unannounced broadcast must be unroutable")
	}

	if err := route.SetCost(3); err != nil {
		t.Fatal(err)
	}
	if err := route.Announce(); err != nil {
		t.Fatal(err)
	}
	announced, err := consumer.Announced(moq.AnnounceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer announced.Cancel()

	if ann := nextAnnounced(t, ctx, announced); ann.Prefix != "live" || ann.Route.Cost != 3 {
		t.Fatalf("announce: ann=%+v", ann)
	}

	if err := route.Withdraw(); err != nil {
		t.Fatal(err)
	}
	event := nextRoute(t, ctx, announced)
	if retracted, ok := event.(moq.AnnounceEventAbsent); !ok || retracted.Announce.Prefix != "live" {
		t.Fatalf("withdraw: event=%+v", event)
	}
	if _, err := consumer.Request(ctx, "live", nil); err == nil {
		t.Fatal("an unannounced broadcast must be unroutable")
	}

	if err := route.Announce(); err != nil {
		t.Fatal(err)
	}
	if ann := nextAnnounced(t, ctx, announced); !ann.Route.Identity.Eq(route.Identity()) {
		t.Fatalf("reannounce: ann=%+v, want identity %s", ann, route.Identity())
	}
	if _, err := consumer.Request(ctx, "live", nil); err != nil {
		t.Fatal(err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
}

// A route outliving its closed broadcast cannot announce, re-price, or withdraw
// the route that replaced it at the same path.
func TestStaleRouteLeavesItsReplacementAlone(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	stale, broadcast := newRoute(t, origin, "live", moq.RouteOptions{})
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}

	_, replacement := newRoute(t, origin, "live", moq.RouteOptions{})
	defer replacement.Close()
	if err := stale.Announce(); !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("stale Announce = %v, want ErrClosed", err)
	}
	if err := stale.SetCost(1); !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("stale SetCost = %v, want ErrClosed", err)
	}
	if err := stale.Withdraw(); err != nil {
		t.Fatalf("stale Withdraw = %v, want a no-op", err)
	}
	if _, err := origin.Consume().Request(ctx, "live", nil); err != nil {
		t.Fatalf("Request = %v, want the replacement", err)
	}
}

// A prefix lists itself and what lies beneath it, and refuses a wildcard.
func TestAnnouncedPrefix(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	announced, err := origin.Consume().Announced(moq.AnnounceOptions{Prefix: "room/alice"})
	if err != nil {
		t.Fatal(err)
	}
	defer announced.Cancel()

	newRoute(t, origin, "room/bob/chat", moq.RouteOptions{})
	newRoute(t, origin, "room/alice/chat", moq.RouteOptions{})

	update := nextAnnounced(t, ctx, announced)
	if update.Prefix != "room/alice/chat" {
		t.Fatalf("update = %+v, want room/alice/chat", update)
	}

	if _, err := origin.Consume().Announced(moq.AnnounceOptions{Prefix: "room/*"}); !errors.Is(err, moq.ErrInvalidPrefix) {
		t.Fatalf("Announced(room/*) = %v, want ErrInvalidPrefix", err)
	}
}

// A route mints its own identity and keeps it across re-pricing. Another route
// keeps the path present in the listing and reaches only followers.
func TestNewRouteReachesFollowers(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	consumer := origin.Consume()
	announced, err := consumer.Announced(moq.AnnounceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer announced.Cancel()
	following, err := consumer.Follow("identity", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer following.Cancel()

	route, _ := newRoute(t, origin, "identity", moq.RouteOptions{})
	fresh := nextAnnounced(t, ctx, announced).Route.Identity
	if !fresh.Eq(route.Identity()) || fresh.IsMinted() {
		t.Fatalf("present identity = %v, want the route's own %v", fresh, route.Identity())
	}
	if _, err := following.Available(ctx); err != nil {
		t.Fatal(err)
	}

	if err := route.SetCost(1); err != nil {
		t.Fatal(err)
	}
	stable := moq.NewStableIdentity(parseIdentity(t, "cam"), 1)
	second, _ := newRoute(t, origin, "identity", moq.RouteOptions{Identity: &stable})
	if _, err := following.Available(ctx); err != nil {
		t.Fatalf("follow after the identity change: %v", err)
	}

	// The listing's next event is the absence, so neither the re-price nor the new
	// route reached it, and the absence retracts the identity it listed.
	if err := route.Withdraw(); err != nil {
		t.Fatal(err)
	}
	if err := second.Withdraw(); err != nil {
		t.Fatal(err)
	}
	event := nextRoute(t, ctx, announced)
	if absent, ok := event.(moq.AnnounceEventAbsent); !ok || !absent.Announce.Route.Identity.Eq(fresh) {
		t.Fatalf("event = %+v, want absent with identity %s", event, fresh)
	}
}

// A follower reports the path going offline as nil, then the next broadcast once it returns.
func TestFollowReportsOffline(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	following, err := origin.Consume().Follow("offline", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer following.Cancel()

	route, _ := newRoute(t, origin, "offline", moq.RouteOptions{})
	if broadcast, err := following.Available(ctx); err != nil || broadcast == nil {
		t.Fatalf("first Available = %v, %v; want a broadcast", broadcast, err)
	}

	if err := route.Withdraw(); err != nil {
		t.Fatal(err)
	}
	if broadcast, err := following.Available(ctx); err != nil || broadcast != nil {
		t.Fatalf("Available after withdraw = %v, %v; want nil", broadcast, err)
	}

	if err := route.Announce(); err != nil {
		t.Fatal(err)
	}
	if broadcast, err := following.Available(ctx); err != nil || broadcast == nil {
		t.Fatalf("Available after re-announce = %v, %v; want a broadcast", broadcast, err)
	}
}

// A follower pinned to an identity reports another identity taking over as nil.
func TestPinnedFollowReportsTakeoverOffline(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	pinned := parseIdentity(t, "cam")
	following, err := origin.Consume().Follow("pinned", pinned)
	if err != nil {
		t.Fatal(err)
	}
	defer following.Cancel()

	first := moq.NewStableIdentity(pinned, 0)
	newRoute(t, origin, "pinned", moq.RouteOptions{Identity: &first})
	if broadcast, err := following.Available(ctx); err != nil || broadcast == nil {
		t.Fatalf("first Available = %v, %v; want a broadcast", broadcast, err)
	}

	other := moq.NewStableIdentity(parseIdentity(t, "other"), 1)
	newRoute(t, origin, "pinned", moq.RouteOptions{Identity: &other})
	if broadcast, err := following.Available(ctx); err != nil || broadcast != nil {
		t.Fatalf("Available after takeover = %v, %v; want nil", broadcast, err)
	}
}

// A stable identity without a stream fails at its constructor, not deep in Route.
func TestNewStableIdentityPanicsOnNil(t *testing.T) {
	defer func() {
		if recover() == nil {
			t.Fatal("NewStableIdentity(nil, 1) did not panic")
		}
	}()
	moq.NewStableIdentity(nil, 1)
}

// Callers only name identities: the same text names the same one, and empty text names none.
func TestParseIdentity(t *testing.T) {
	cam := parseIdentity(t, "cam")
	if cam.Text() != "cam" || cam.String() != "cam" || cam.IsMinted() {
		t.Fatalf("parsed = %v (minted %v), want the named cam", cam, cam.IsMinted())
	}
	again := parseIdentity(t, "cam")
	if !cam.Eq(again) || cam.Hash() != again.Hash() || cam.Eq(parseIdentity(t, "other")) {
		t.Fatal("identities compare by text and the minted flag")
	}
	if _, err := moq.ParseIdentity(""); !errors.Is(err, moq.ErrInvalidIdentity) {
		t.Fatalf("ParseIdentity(empty) = %v, want ErrInvalidIdentity", err)
	}
}

// Over a wire that carries no identity, the session mints the announced one, and
// passing it back as is pins Request and Follow to that stream.
func TestMintedIdentityPinsRequestAndFollow(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	const version = "moq-lite-06"
	origin := newOrigin(t)
	server, err := moq.Listen(ctx, moq.ServerConfig{Bind: "127.0.0.1:0", Versions: []string{version}, TLS: moq.ServerTLS{Generate: []string{"localhost"}}, Publish: origin})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()
	go func() { _ = server.Serve(ctx) }()
	newRoute(t, origin, "live", moq.RouteOptions{})

	client, err := moq.Dial(ctx, "https://"+server.LocalAddr(), moq.ClientConfig{
		TLS:      moq.ClientTLS{Insecure: true},
		Versions: []string{version},
		Once:     true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()

	announced, err := client.Announced(moq.AnnounceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer announced.Cancel()
	minted := nextAnnounced(t, ctx, announced).Route.Identity
	if !minted.IsMinted() {
		t.Fatalf("announced identity %v over %s is not minted", minted, version)
	}

	if _, err := client.Request(ctx, "live", minted); err != nil {
		t.Fatalf("Request(minted) = %v", err)
	}
	following, err := client.Follow("live", minted)
	if err != nil {
		t.Fatal(err)
	}
	defer following.Cancel()
	if broadcast, err := following.Available(ctx); err != nil || broadcast == nil {
		t.Fatalf("Available(minted) = %v, %v; want a broadcast", broadcast, err)
	}

	// The same text, named, is another identity, which nothing serves.
	named := parseIdentity(t, minted.Text())
	if named.Eq(minted) || named.IsMinted() {
		t.Fatalf("parsed %v equals the minted %v", named, minted)
	}
	_, err = client.Request(ctx, "live", named)
	if protocol, ok := moq.ProtocolErrorOf(err); !ok || protocol.Kind != moq.ProtocolKindUnroutable {
		t.Fatalf("Request(named) = %v, want Unroutable", err)
	}
}

// parseIdentity names an identity, failing the test on an error.
func parseIdentity(t *testing.T, text string) *moq.Identity {
	t.Helper()

	identity, err := moq.ParseIdentity(text)
	if err != nil {
		t.Fatal(err)
	}
	return identity
}

// nextRoute returns the next announce event.
func nextRoute(t *testing.T, ctx context.Context, announced *moq.AnnounceConsumer) moq.AnnounceEvent {
	t.Helper()

	event, err := announced.Next(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if event == nil {
		t.Fatal("announcement stream ended")
	}
	return event
}

// nextAnnounced returns the route of the next path to become present.
func nextAnnounced(t *testing.T, ctx context.Context, announced *moq.AnnounceConsumer) moq.Announce {
	t.Helper()

	event := nextRoute(t, ctx, announced)
	announcedEvent, ok := event.(moq.AnnounceEventPresent)
	if !ok {
		t.Fatalf("expected an announcement, got %+v", event)
	}
	return announcedEvent.Announce
}

func TestDynamicServesARequestUnderAPrefix(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	dynamic, err := origin.Claim("live", moq.RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()

	consumer := origin.Consume()
	done := make(chan error, 1)
	go func() {
		_, err := consumer.Request(ctx, "live/cam", nil)
		done <- err
	}()

	request, err := dynamic.Requested(ctx)
	if err != nil {
		t.Fatal(err)
	}
	path, err := request.Path()
	if err != nil || path != "live/cam" {
		t.Fatalf("path = %q err=%v", path, err)
	}
	served, err := request.Route(moq.RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer served.Cancel()
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}

func TestCancellingAHiddenAnswerRefusesTheRequest(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	dynamic, err := origin.Claim("live", moq.RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()

	consumer := origin.Consume()
	done := make(chan error, 1)
	go func() {
		_, err := consumer.Request(ctx, "live/cam", nil)
		done <- err
	}()

	request, err := dynamic.Requested(ctx)
	if err != nil {
		t.Fatal(err)
	}
	hidden, err := request.Route(moq.RouteOptions{Hidden: true})
	if err != nil {
		t.Fatal(err)
	}
	hidden.Cancel()

	select {
	case err := <-done:
		if err == nil {
			t.Fatal("Request succeeded, want the abandoned answer refused")
		}
		if ctx.Err() != nil {
			t.Fatalf("Request err = %v, want a refusal before the deadline", err)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
}

// ts is a presentation time in microseconds, the scale timedInfo declares.
func ts(us uint64) moq.Timestamp { return moq.TimestampFromScale(us, 1_000_000) }

// sameTime reports whether a and b are the same timestamp, comparing Scale by value.
func sameTime(a, b moq.Timestamp) bool { return reflect.DeepEqual(a, b) }

// durationOf is t as a time.Duration, failing the test when it has no time.
func durationOf(t *testing.T, ts moq.Timestamp) time.Duration {
	t.Helper()
	d, err := moq.TimestampToDuration(ts)
	if err != nil {
		t.Fatal(err)
	}
	return d
}

// timedInfo declares the microsecond timeline used by timed raw fixtures.
func timedInfo() *moq.TrackInfo {
	scale := uint64(1_000_000)
	return &moq.TrackInfo{Timescale: &scale}
}

// cancelOnWait is a context that cancels itself the moment a call starts
// waiting on it, so the cancel always lands on a call already in flight.
type cancelOnWait struct {
	context.Context
	once   sync.Once
	cancel context.CancelFunc
}

func newCancelOnWait() *cancelOnWait {
	ctx, cancel := context.WithCancel(context.Background())
	return &cancelOnWait{Context: ctx, cancel: cancel}
}

func (c *cancelOnWait) Done() <-chan struct{} {
	c.once.Do(c.cancel)
	return c.Context.Done()
}

// untilWanted blocks until some subscriber wants the track, or none does.
func untilWanted(ctx context.Context, demand *moq.TrackDemand, wanted bool) error {
	for {
		next, err := demand.WantedChanged(ctx)
		if err != nil {
			return err
		}
		if next == wanted {
			return nil
		}
	}
}

// Breaking out of Claim.All leaves the claim advertised; ending its ctx retracts it.
func TestClaimAllEndsWithItsContext(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	claim, err := origin.Claim("live", moq.RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer claim.Cancel()

	go func() { _, _ = origin.Consume().Request(ctx, "live/a", nil) }()
	for request, err := range claim.All(ctx) {
		if err != nil {
			t.Fatal(err)
		}
		_ = request.Reject(404)
		break
	}

	ended, end := context.WithCancel(ctx)
	end()
	for _, err := range claim.All(ended) {
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("claim loop over an ended ctx = %v, want context.Canceled", err)
		}
	}
	if _, err := claim.Requested(ctx); !errors.Is(err, moq.ErrCancelled) {
		t.Fatalf("Requested after the loop's ctx ended = %v, want ErrCancelled", err)
	}
}

// A broadcast's request handlers end like any other stream once it closes: (nil, nil) from
// the single-shot call, and a range loop that stops without an error.
func TestRequestHandlersEndCleanly(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	tracks, err := broadcast.Requests()
	if err != nil {
		t.Fatal(err)
	}
	datagrams, err := tracks.Datagrams()
	if err != nil {
		t.Fatal(err)
	}

	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
	if request, err := tracks.RequestedTrack(ctx); request != nil || err != nil {
		t.Fatalf("track request after close = %v, %v, want nil, nil", request, err)
	}
	for _, err := range tracks.All(ctx) {
		t.Fatalf("track requests yielded after close: %v", err)
	}
	if request, err := datagrams.Requested(ctx); request != nil || err != nil {
		t.Fatalf("datagram request after close = %v, %v, want nil, nil", request, err)
	}
	for _, err := range datagrams.All(ctx) {
		t.Fatalf("datagram requests yielded after close: %v", err)
	}
}
