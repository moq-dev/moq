package moq_test

import (
	"context"
	"errors"
	"reflect"
	"runtime"
	"runtime/debug"
	"sync/atomic"
	"testing"
	"time"

	"moq.dev/moq"
	moqaudio "moq.dev/moq/audio"
	moqjson "moq.dev/moq/json"
	moqmedia "moq.dev/moq/media"
	moqvideo "moq.dev/moq/video"
)

// closeCase is one handle with a Close.
type closeCase struct {
	name string
	// open returns a fresh handle.
	open func(t *testing.T, ctx context.Context) any
	// writer is the method a goroutine calls while another closes the handle.
	writer string
	// want is what a call after Close returns, ErrClosed when nil.
	want error
}

// must unwraps a constructor's result, failing the test on an error.
func must[T any](value T, err error) func(t *testing.T) T {
	return func(t *testing.T) T {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
		return value
	}
}

// openBroadcast returns a broadcast kept open until the test ends.
func openBroadcast(t *testing.T) *moq.BroadcastProducer {
	t.Helper()
	broadcast := must(moq.NewBroadcastProducer())(t)
	t.Cleanup(func() { _ = broadcast.Close() })
	return broadcast
}

func openTrack(t *testing.T, broadcast *moq.BroadcastProducer) *moq.TrackProducer {
	t.Helper()
	return must(broadcast.PublishTrack("track", timedInfo()))(t)
}

func openCatalog(t *testing.T) *moqmedia.CatalogProducer {
	t.Helper()
	return must(moqmedia.NewCatalogProducer(openBroadcast(t)))(t)
}

var (
	closeVideoInput  = moqvideo.EncoderInput{Format: moqvideo.I420PixelFormat(), Width: 320, Height: 240, Framerate: moqvideo.FrameRate{Numerator: 30, Denominator: 1}}
	closeVideoOutput = moqvideo.EncoderOutput{Codec: moqvideo.H264Codec(), Backend: moqvideo.SoftwareBackend()}
)

// openFrame decodes one picture of a track encoded in process.
func openFrame(t *testing.T, ctx context.Context) any {
	t.Helper()
	broadcast := openBroadcast(t)
	catalog := must(moqmedia.NewCatalogProducer(broadcast))(t)
	name := "camera"
	video := must(moqvideo.NewProducer(ctx, catalog, moqvideo.ProducerOptions{Input: closeVideoInput, Output: closeVideoOutput, Track: &name}))(t)
	t.Cleanup(video.Close)
	consumer := must(broadcast.Consume())(t)
	rendition, ok := must(moqmedia.CatalogSnapshot(ctx, consumer))(t).Video[name]
	if !ok {
		t.Fatal("no video rendition")
	}
	decoder := must(moqvideo.Subscribe(ctx, consumer, moqvideo.TrackConfig{
		ID: name, Rendition: rendition,
		Output: moqvideo.DecoderOutput{Backend: moqvideo.SoftwareBackend(), Delay: moq.Delay{MaxUnlimited: true}},
	}))(t)
	t.Cleanup(decoder.Cancel)
	for i := range uint64(5) {
		if err := video.Write(ctx, moqvideo.Frame{Timestamp: ts(i * 33_333), Data: make([]byte, 320*240*3/2)}); err != nil {
			t.Fatal(err)
		}
	}
	frame, ok := must(decoder.Next(ctx))(t).(moqvideo.ReadFrame)
	if !ok {
		t.Fatal("the first read was not a frame")
	}
	return frame.Frame
}

func openViewer(t *testing.T, ctx context.Context) any {
	t.Helper()
	relay := startRelay(t, ctx, "127.0.0.1:0")
	t.Cleanup(func() { _ = relay.server.Close() })
	client := must(moq.Dial(ctx, "https://"+relay.addr, moq.ClientConfig{TLS: moq.ClientTLS{Insecure: true}, Once: true}))(t)
	t.Cleanup(func() { _ = client.Close() })
	return must(client.Session().Viewers().Watch(1_000_000))(t)
}

// closeCases lists every publishing handle with a Close, and every other handle whose Close
// releases native state.
func closeCases() []closeCase {
	return []closeCase{
		{name: "moq.BroadcastProducer", writer: "PublishTrack", open: func(t *testing.T, _ context.Context) any {
			return openBroadcast(t)
		}},
		{name: "moq.TrackProducer", writer: "WriteFrame", open: func(t *testing.T, _ context.Context) any {
			return openTrack(t, openBroadcast(t))
		}},
		{name: "moq.DatagramProducer", writer: "Write", open: func(t *testing.T, _ context.Context) any {
			scale := uint64(1_000_000)
			return must(openBroadcast(t).CreateDatagrams("track", &moq.DatagramInfo{Timescale: &scale}))(t)
		}},
		{name: "moq.Viewer", writer: "Update", want: moq.ErrCancelled, open: openViewer},
		{name: "json.SnapshotProducer", writer: "Update", open: func(t *testing.T, _ context.Context) any {
			broadcast := openBroadcast(t)
			return must(moqjson.NewSnapshotProducer(broadcast, openTrack(t, broadcast), moqjson.SnapshotOptions{}))(t)
		}},
		{name: "json.StreamProducer", writer: "Append", open: func(t *testing.T, _ context.Context) any {
			broadcast := openBroadcast(t)
			return must(moqjson.NewStreamProducer(broadcast, openTrack(t, broadcast)))(t)
		}},
		{name: "json.WindowProducer", writer: "Push", open: func(t *testing.T, _ context.Context) any {
			return must(moqjson.NewWindowProducer(openTrack(t, openBroadcast(t)), moqjson.WindowOptions{}))(t)
		}},
		{name: "media.TrackProducer", writer: "WriteFrame", open: func(t *testing.T, _ context.Context) any {
			init := moqmedia.AudioInit{Format: moqmedia.OpusAudioFormat(), Data: opusHead()}
			return must(moqmedia.NewAudioTrackProducer(openBroadcast(t), moqmedia.Named{}, init))(t)
		}},
		{name: "media.TrackStreamProducer", writer: "Write", open: func(t *testing.T, _ context.Context) any {
			init := moqmedia.VideoInit{Format: moqmedia.H264VideoFormat()}
			return must(moqmedia.NewVideoTrackStreamProducer(openBroadcast(t), moqmedia.Named{}, init))(t)
		}},
		{name: "audio.Producer", writer: "Write", open: func(t *testing.T, _ context.Context) any {
			return must(moqaudio.NewProducer(openCatalog(t), moqaudio.ProducerOptions{
				Input:  moqaudio.EncoderInput{Format: moqaudio.F32SampleFormat(), SampleRate: 48_000, Channels: 1},
				Output: moqaudio.EncoderOutput{Codec: moqaudio.OpusCodec()},
			}))(t)
		}},
		{name: "audio.Encoder", writer: "Encode", open: func(t *testing.T, ctx context.Context) any {
			channels := uint32(1)
			return must(moqaudio.NewEncoder(ctx, moqaudio.EncoderOutput{Codec: moqaudio.OpusCodec(), Channels: &channels}))(t)
		}},
		{name: "video.Producer", writer: "Write", open: func(t *testing.T, ctx context.Context) any {
			return must(moqvideo.NewProducer(ctx, openCatalog(t), moqvideo.ProducerOptions{Input: closeVideoInput, Output: closeVideoOutput}))(t)
		}},
		{name: "video.Encoder", writer: "Encode", open: func(t *testing.T, ctx context.Context) any {
			return must(moqvideo.NewEncoder(ctx, closeVideoInput, closeVideoOutput))(t)
		}},
		{name: "video.DecodedFrame", writer: "Pixels", open: openFrame},
	}
}

// calls invokes handle methods with valid arguments, stamping each frame past the last.
type calls struct {
	ctx  context.Context
	tick atomic.Uint64
}

func (c *calls) call(t *testing.T, handle any, method string) error {
	t.Helper()
	fn := reflect.ValueOf(handle).MethodByName(method)
	if !fn.IsValid() {
		t.Fatalf("no method %s", method)
	}
	now := ts(c.tick.Add(1) * 20_000)
	args := make([]reflect.Value, fn.Type().NumIn())
	for i := range args {
		in := fn.Type().In(i)
		var arg any
		switch in {
		case reflect.TypeFor[context.Context]():
			arg = c.ctx
		case reflect.TypeFor[moq.Timestamp]():
			arg = now
		case reflect.TypeFor[moq.Frame]():
			arg = moq.Frame{Timestamp: now, Payload: []byte{0xfc}}
		case reflect.TypeFor[moq.Datagram]():
			arg = moq.Datagram{Timestamp: now, Payload: []byte("a")}
		case reflect.TypeFor[moqaudio.Frame]():
			arg = moqaudio.Frame{Timestamp: now, Data: make([]byte, 960*4)}
		case reflect.TypeFor[moqvideo.Frame]():
			arg = moqvideo.Frame{Timestamp: now, Data: make([]byte, 320*240*3/2)}
		case reflect.TypeFor[moqvideo.PixelFormat]():
			arg = moqvideo.RgbaPixelFormat()
		case reflect.TypeFor[[]float32]():
			arg = make([]float32, 960)
		case reflect.TypeFor[string]():
			arg = "other"
		case reflect.TypeFor[uint64]():
			arg = uint64(100_000)
		case reflect.TypeFor[any]():
			arg = map[string]int{"value": 1}
		default:
			args[i] = reflect.Zero(in)
			continue
		}
		args[i] = reflect.ValueOf(arg)
	}
	out := fn.Call(args)
	if len(out) == 0 {
		return nil
	}
	err, _ := out[len(out)-1].Interface().(error)
	return err
}

func returnsError(handle any, method string) bool {
	fn := reflect.ValueOf(handle).MethodByName(method).Type()
	return fn.NumOut() > 0 && fn.Out(fn.NumOut()-1) == reflect.TypeFor[error]()
}

// Every method of a closed handle reports the close instead of panicking, and closing again does
// nothing.
func TestCallsAfterClose(t *testing.T) {
	for _, tc := range closeCases() {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
			defer cancel()
			want := tc.want
			if want == nil {
				want = moq.ErrClosed
			}
			c := &calls{ctx: ctx}
			handle := tc.open(t, ctx)
			for range 2 {
				if err := c.call(t, handle, "Close"); err != nil {
					t.Fatalf("Close = %v", err)
				}
			}
			kind := reflect.TypeOf(handle)
			for i := range kind.NumMethod() {
				method := kind.Method(i).Name
				if method == "Close" {
					continue
				}
				err := c.call(t, handle, method)
				if returnsError(handle, method) && !errors.Is(err, want) {
					t.Errorf("%s after Close = %v, want %v", method, err, want)
				}
			}
		})
	}
}

// A writer racing Close ends with the close's error.
func TestWriterRacesClose(t *testing.T) {
	for _, tc := range closeCases() {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
			defer cancel()
			want := tc.want
			if want == nil {
				want = moq.ErrClosed
			}
			for range 5 {
				c := &calls{ctx: ctx}
				handle := tc.open(t, ctx)
				started := make(chan struct{})
				done := make(chan error, 1)
				go func() {
					// Writes may fail for reasons of their own, such as a repeated name.
					err := c.call(t, handle, tc.writer)
					close(started)
					for !errors.Is(err, want) && ctx.Err() == nil {
						err = c.call(t, handle, tc.writer)
					}
					done <- err
				}()
				<-started
				_ = c.call(t, handle, "Close")
				if err := <-done; !errors.Is(err, want) {
					t.Fatalf("%s racing Close = %v, want %v", tc.writer, err, want)
				}
			}
		})
	}
}

// A closed timebase has no methods left, so naming it is what fails.
func TestTimebaseAfterClose(t *testing.T) {
	broadcast := openBroadcast(t)
	timebase := must(moqmedia.NewTimebase(broadcast))(t)
	publish := func() error {
		_, err := moqmedia.NewContainerProducer(broadcast, moqmedia.ContainerInit{Format: moqmedia.Fmp4ContainerFormat(), Timebase: timebase})
		return err
	}
	if err := publish(); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() {
		deadline := time.Now().Add(testTimeout)
		err := publish()
		for err == nil && time.Now().Before(deadline) {
			err = publish()
		}
		done <- err
	}()
	timebase.Close()
	timebase.Close()
	if err := <-done; !errors.Is(err, moq.ErrClosed) {
		t.Fatalf("a container naming a closed timebase = %v, want ErrClosed", err)
	}
}

// Close ends the track itself: with the collector off, nothing else could, and the handle is
// still reachable.
func TestCloseReleasesWithoutCollection(t *testing.T) {
	defer debug.SetGCPercent(debug.SetGCPercent(-1))
	for _, tc := range closeCases() {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
			defer cancel()
			handle := tc.open(t, ctx)
			watched, ok := handle.(interface {
				Demand() (*moq.TrackDemand, error)
			})
			if !ok {
				t.Skip("no track to watch")
			}
			demand := must(watched.Demand())(t)
			_ = (&calls{ctx: ctx}).call(t, handle, "Close")
			if err := untilWanted(ctx, demand, true); !errors.Is(err, moq.ErrClosed) {
				t.Fatalf("demand after Close = %v, want ErrClosed", err)
			}
			runtime.KeepAlive(handle)
		})
	}
}
