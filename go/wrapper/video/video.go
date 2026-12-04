// Package video owns native video encoding, publication, and decoding.
//
// Encoder and Producer calls block until the codec takes the picture, so one
// goroutine drives each. A call made while another is in flight on the same
// object fails with moq.ErrBusy: a camera callback that outruns the encoder
// should drop pictures rather than queue them.
package video

import (
	"context"
	"fmt"
	"iter"
	"time"

	"moq.dev/moq"
	ffi "moq.dev/moq-ffi/moq"
	"moq.dev/moq/internal/bridge"
	"moq.dev/moq/media"
)

// Codec selects the video codec; build one with H264Codec or H265Codec.
type Codec = *ffi.MoqVideoCodec

// H264Codec publishes H.264 / AVC as an avc3 track.
func H264Codec() Codec { return ffi.MoqVideoCodecH264() }

// H265Codec publishes H.265 / HEVC as a hev1 track. Hardware only, so it fails where no
// hardware encoder is available.
func H265Codec() Codec { return ffi.MoqVideoCodecH265() }

// PixelFormat is a CPU pixel layout; build one with I420PixelFormat or RgbaPixelFormat.
type PixelFormat = *ffi.MoqVideoPixelFormat

// I420PixelFormat is tightly-packed planar I420: Y, then U, then V.
func I420PixelFormat() PixelFormat { return ffi.MoqVideoPixelFormatI420() }

// RgbaPixelFormat is tightly-packed RGBA, four bytes per pixel.
func RgbaPixelFormat() PixelFormat { return ffi.MoqVideoPixelFormatRgba() }

// EncoderBackend selects a specific encoder backend; build one with HardwareEncoder,
// SoftwareEncoder, or NamedEncoder.
type EncoderBackend = ffi.MoqVideoEncoderBackend

// HardwareEncoder requires a hardware encoder, failing if none is available.
func HardwareEncoder() EncoderBackend { return ffi.MoqVideoEncoderBackendHardware{} }

// SoftwareEncoder requires the software encoder (openh264, H.264 only).
func SoftwareEncoder() EncoderBackend { return ffi.MoqVideoEncoderBackendSoftware{} }

// NamedEncoder selects a specific backend these bindings compile, such as "videotoolbox"
// (macOS, iOS), "mediafoundation" (Windows), or "openh264" (software, everywhere). Naming
// one this build lacks fails with a no-encoder error.
func NamedEncoder(name string) EncoderBackend { return ffi.MoqVideoEncoderBackendNamed{Name: name} }

// FrameRate is an exact video frame rate in frames per second.
type FrameRate = ffi.MoqVideoFrameRate

// EncoderInput declares the pixel layout, resolution, and framerate of written frames.
type EncoderInput = ffi.MoqVideoEncoderInput

// EncoderOutput configures the codec, bitrate, join, and backend preference.
type EncoderOutput struct {
	Codec Codec
	// Bitrate is the target in bits per second; nil derives one from the resolution and framerate.
	Bitrate *uint64
	// Join is the time between join points; nil keyframes every 2 seconds.
	Join *time.Duration
	// Backend selects the encoder. Nil prefers a platform hardware encoder, falling back to
	// software.
	Backend EncoderBackend
}

func (o EncoderOutput) ffi() (ffi.MoqVideoEncoderOutput, error) {
	var backend *EncoderBackend
	if o.Backend != nil {
		backend = &o.Backend
	}
	return ffi.MoqVideoEncoderOutput{Codec: o.Codec, Bitrate: o.Bitrate, Join: o.Join, Backend: backend}, bridge.NonNegative(o.Join, "join")
}

// Frame is one raw picture with its presentation timestamp.
type Frame = ffi.MoqVideoFrame

// Packet is one encoded access unit from an Encoder.
type Packet = ffi.MoqVideoPacket

// DecoderBackend selects a specific decoder backend; build one with HardwareDecoder,
// SoftwareDecoder, or NamedDecoder.
type DecoderBackend = ffi.MoqVideoDecoderBackend

// HardwareDecoder requires a hardware decoder.
func HardwareDecoder() DecoderBackend { return ffi.MoqVideoDecoderBackendHardware{} }

// SoftwareDecoder requires a software decoder, such as OpenH264 for H.264.
func SoftwareDecoder() DecoderBackend { return ffi.MoqVideoDecoderBackendSoftware{} }

// NamedDecoder requires the named decoder, such as "openh264" or "v4l2".
func NamedDecoder(name string) DecoderBackend { return ffi.MoqVideoDecoderBackendNamed{Name: name} }

// DecoderOutput configures the decoder and how it delivers frames.
type DecoderOutput struct {
	Resize *media.Dimensions
	// Delay.Min is the playout delay, where a cold join starts; Delay.Max is how far a stalled
	// group may fall behind before it is skipped. The zero Delay leaves Min unstated, which the
	// decoder starts as zero, and Max zero.
	Delay   moq.Delay
	Surface bool
	// Start is where to begin on a track that already holds groups; zero is media.DecodeStartOldest.
	// A live player sets media.DecodeStartLatest, which skips the cached backlog but reaches back by
	// the playout delay, as far as the max delay and the track's max age keep groups, so a player
	// switching renditions drops what it already showed.
	Start media.DecodeStart
	// Backend selects the decoder. Nil prefers a platform hardware decoder, falling back to
	// software, and may pick the higher-latency V4L2 decoder on a Raspberry Pi 4. Use SoftwareDecoder for OpenH264.
	Backend DecoderBackend
}

func (o DecoderOutput) ffi() (ffi.MoqVideoDecoderOutput, error) {
	// Go's zero value is the native null: the oldest group.
	var start *media.DecodeStart
	if o.Start != 0 {
		start = &o.Start
	}
	var backend *DecoderBackend
	if o.Backend != nil {
		backend = &o.Backend
	}
	delay, err := bridge.Delay(o.Delay)
	return ffi.MoqVideoDecoderOutput{Resize: o.Resize, Delay: &delay, Surface: o.Surface, Start: start, Backend: backend}, err
}

// Producer encodes raw pictures and publishes them as a track in a broadcast's catalog.
type Producer struct{ inner *ffi.MoqVideoProducer }

// ProducerOptions holds input, codec settings, and publication ownership.
type ProducerOptions struct {
	// Input is the raw media layout the caller writes.
	Input EncoderInput
	// Output is the codec configuration.
	Output EncoderOutput
	// Track names the published track; nil derives a name from the codec.
	Track *string
	// Bandwidth reserves the track against a session allocator when non-nil.
	Bandwidth *moq.Allocator
	// Lower is the next rendition down a simulcast ladder: when non-nil, this one
	// disables while the grant cannot fund it and resumes once it recovers. Needs
	// Bandwidth and a bitrate above the lower rendition's.
	Lower *Producer
}

// NewProducer opens a video track on the catalog's broadcast and registers its rendition,
// blocking while the encoder starts.
func NewProducer(ctx context.Context, catalog *media.CatalogProducer, options ProducerOptions) (*Producer, error) {
	raw, err := options.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := bridge.Call(ctx, nil, func(ctx context.Context) (*ffi.MoqVideoProducer, error) {
		return ffi.MoqVideoProducerOpen(ctx, bridge.CatalogProducer(catalog), raw)
	})
	if err != nil {
		return nil, err
	}
	return &Producer{inner}, nil
}

// NewRequestedProducer opens a video track on the track a subscriber's request asks for, which
// names it, so options.Track must be nil. This is how an on-demand publisher serves a track asked
// for again after its producer was closed while read: pass the options it was first published
// with. Options that change the track info its readers hold end the track with MalformedTrack and fail
// here; nothing checks the codec settings, which its readers decode with, so keep those too. The
// request must belong to the catalog's broadcast, and a config that can't be encoded rejects it
// with NotFound.
func NewRequestedProducer(ctx context.Context, catalog *media.CatalogProducer, request *moq.TrackRequest, options ProducerOptions) (*Producer, error) {
	raw, err := options.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := bridge.Call(ctx, nil, func(ctx context.Context) (*ffi.MoqVideoProducer, error) {
		return ffi.MoqVideoProducerRequested(ctx, bridge.CatalogProducer(catalog), bridge.TrackRequest(request), raw)
	})
	if err != nil {
		return nil, err
	}
	return &Producer{inner}, nil
}

func (o ProducerOptions) ffi() (ffi.MoqVideoProducerOptions, error) {
	output, err := o.Output.ffi()
	if err != nil {
		return ffi.MoqVideoProducerOptions{}, err
	}
	var bw **ffi.MoqAllocator
	if o.Bandwidth != nil {
		raw := bridge.Allocator(o.Bandwidth)
		bw = &raw
	}
	var lower **ffi.MoqVideoProducer
	if o.Lower != nil {
		lower = &o.Lower.inner
	}
	return ffi.MoqVideoProducerOptions{Input: o.Input, Output: output, Track: o.Track, Bandwidth: bw, Lower: lower}, nil
}

// Demand returns a watch-only handle to whether the track has subscribers.
func (p *Producer) Demand() (*moq.TrackDemand, error) {
	inner, err := p.inner.Demand()
	if err != nil {
		return nil, err
	}
	return bridge.TrackDemand(inner).(*moq.TrackDemand), nil
}

// Write encodes and publishes one raw picture in the configured input layout, blocking
// until the encoder takes it.
func (p *Producer) Write(ctx context.Context, value Frame) error {
	return bridge.CallErr(ctx, nil, func(ctx context.Context) error { return p.inner.Write(ctx, value) })
}

// Cut starts a new group at the next written picture.
func (p *Producer) Cut(ctx context.Context) error { return bridge.CallErr(ctx, nil, p.inner.Cut) }

// SetBitrate retunes the live encoder in bits per second.
func (p *Producer) SetBitrate(ctx context.Context, value uint64) error {
	return bridge.CallErr(ctx, nil, func(ctx context.Context) error { return p.inner.SetBitrate(ctx, value) })
}

// Reservation returns this track's bandwidth reservation, or nil without one.
func (p *Producer) Reservation() *moq.Reservation {
	raw := p.inner.Reservation()
	if raw == nil || *raw == nil {
		return nil
	}
	return bridge.Reservation(*raw).(*moq.Reservation)
}

// Close releases the producer on the calling goroutine without finishing its track: a
// track nobody wants ends cleanly, and a reader that joined since is served by the next
// request for it while a request handler is live. The producer is unusable afterwards.
func (p *Producer) Close() { p.inner.Destroy() }

// Finish drains the encoder and ends the track.
func (p *Producer) Finish(ctx context.Context) error { return bridge.CallErr(ctx, nil, p.inner.Finish) }

// Encoder encodes raw pictures without publishing them.
type Encoder struct{ inner *ffi.MoqVideoEncoder }

// NewEncoder opens a codec-only encoder, blocking while it starts.
func NewEncoder(ctx context.Context, input EncoderInput, output EncoderOutput) (*Encoder, error) {
	raw, err := output.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := bridge.Call(ctx, nil, func(ctx context.Context) (*ffi.MoqVideoEncoder, error) {
		return ffi.MoqVideoEncoderOpen(ctx, input, raw)
	})
	if err != nil {
		return nil, err
	}
	return &Encoder{inner}, nil
}

// Encode submits one picture, whose access units Receive returns, blocking until the codec
// takes it.
func (e *Encoder) Encode(ctx context.Context, value Frame) error {
	return bridge.CallErr(ctx, nil, func(ctx context.Context) error { return e.inner.Encode(ctx, value) })
}

// Receive pops the oldest ready access unit, or nil while the codec holds the rest; call it until nil.
func (e *Encoder) Receive() (*Packet, error) { return e.inner.Receive() }

// Cut forces the next encoded picture to start a new group.
func (e *Encoder) Cut(ctx context.Context) error { return bridge.CallErr(ctx, nil, e.inner.Cut) }

// SetBitrate retunes the live encoder in bits per second.
func (e *Encoder) SetBitrate(ctx context.Context, value uint64) error {
	return bridge.CallErr(ctx, nil, func(ctx context.Context) error { return e.inner.SetBitrate(ctx, value) })
}

// Flush marks the end of input, so Receive returns every access unit the codec still holds, without closing the encoder.
func (e *Encoder) Flush(ctx context.Context) error { return bridge.CallErr(ctx, nil, e.inner.Flush) }

// Close releases the encoder, dropping any access unit not yet received.
func (e *Encoder) Close() { e.inner.Destroy() }

// Consumer subscribes to a video rendition and yields decoded frames.
type Consumer struct{ inner *ffi.MoqVideoConsumer }

// Subscribe subscribes to the catalog rendition id, following its broadcast and track.
func Subscribe(ctx context.Context, broadcast *moq.BroadcastConsumer, id string, rendition media.Video, output DecoderOutput) (*Consumer, error) {
	out, err := output.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqVideoConsumerSubscribe(ctx, bridge.BroadcastConsumer(broadcast), id, rendition, out)
	if err != nil {
		return nil, err
	}
	return &Consumer{inner}, nil
}

// Read is one item a Consumer reads, in delivery order: a ReadFrame, ReadGap, or ReadEnd.
type Read interface{ read() }

// ReadFrame is a decoded picture. Close its frame when done with it, since held
// frames hold decoder buffers.
type ReadFrame struct {
	Frame *DecodedFrame
}

// ReadGap is media lost after what was already read: every picture from before the
// loss precedes it, and what follows does not continue it.
type ReadGap struct {
	// Timestamp is the furthest presentation point already read.
	Timestamp moq.Timestamp
	// Duration is an upper bound on how long until the next picture resumes.
	Duration time.Duration
}

// ReadEnd is where the publisher stopped its encoder: it paused, switched source, or
// finished. The stopped encoder's last pictures precede it; what follows comes from a
// fresh encoder.
type ReadEnd struct {
	// End is where the stopped encoder's media stops.
	End moq.Timestamp
}

func (ReadFrame) read() {}
func (ReadGap) read()   {}
func (ReadEnd) read()   {}

// Next returns the next decoded frame, gap, or encoder end, or (nil, nil) when the
// track ends. Close each frame when done with it.
func (d *Consumer) Next(ctx context.Context) (Read, error) {
	raw, err := bridge.Call(ctx, nil, d.inner.Next)
	if err != nil || raw == nil {
		return nil, err
	}
	switch read := (*raw).(type) {
	case ffi.MoqVideoReadFrame:
		return ReadFrame{Frame: &DecodedFrame{inner: read.Frame}}, nil
	case ffi.MoqVideoReadGap:
		return ReadGap{Timestamp: read.Timestamp, Duration: read.Duration}, nil
	case ffi.MoqVideoReadEnd:
		return ReadEnd{End: read.End}, nil
	}
	return nil, fmt.Errorf("unknown video read: %T", *raw)
}

// All ranges over every read until the track ends or the loop breaks.
func (d *Consumer) All(ctx context.Context) iter.Seq2[Read, error] {
	return bridge.Seq(ctx, d.inner.Cancel, d.Next)
}

// Cancel stops the stream.
func (d *Consumer) Cancel() { d.inner.Cancel() }

// DecodedFrame is one decoded video frame. It owns the decoder's surface until Close, which
// returns it to the decoder: holding many frames stalls decoding. It stays valid after its
// Consumer is cancelled.
type DecodedFrame struct {
	inner *ffi.MoqVideoDecodedFrame
}

// Timestamp is the presentation timestamp.
func (f *DecodedFrame) Timestamp() moq.Timestamp {
	return f.inner.Timestamp()
}

// Width is the decoded width in pixels.
func (f *DecodedFrame) Width() uint32 {
	return f.inner.Width()
}

// Height is the decoded height in pixels.
func (f *DecodedFrame) Height() uint32 {
	return f.inner.Height()
}

// Pixels converts the frame to tightly packed pixels in format.
func (f *DecodedFrame) Pixels(format PixelFormat) ([]byte, error) {
	return f.inner.Pixels(format)
}

// Surface borrows the decoder's surface, or returns nil when the frame is in CPU memory.
// Only a Consumer with DecoderOutput.Surface set produces one, and it stays valid until Close.
func (f *DecodedFrame) Surface() Surface {
	if surface := f.inner.Surface(); surface != nil {
		return *surface
	}
	return nil
}

// Close releases the frame's surface back to the decoder.
func (f *DecodedFrame) Close() {
	f.inner.Destroy()
}

type (
	// Surface is a decoded frame's platform surface: SurfacePixelBuffer on macOS and iOS, or
	// SurfaceUnknown for a kind this version cannot name yet.
	Surface = ffi.MoqVideoSurface
	// SurfacePixelBuffer is an Apple CVPixelBufferRef (IOSurface-backed NV12), as the address in Pointer.
	SurfacePixelBuffer = ffi.MoqVideoSurfacePixelBuffer
	// SurfaceUnknown is a surface kind this version of the package cannot name yet.
	SurfaceUnknown = ffi.MoqVideoSurfaceUnknown
)
