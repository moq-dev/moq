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

// Codec selects the video codec; build one with H264Codec, H265Codec, or AV1Codec.
type Codec = *ffi.MoqVideoCodec

// H264Codec publishes H.264 / AVC as an avc3 track.
func H264Codec() Codec { return ffi.MoqVideoCodecH264() }

// H265Codec publishes H.265 / HEVC as a hev1 track. Hardware only, so it fails where no
// hardware encoder is available.
func H265Codec() Codec { return ffi.MoqVideoCodecH265() }

// AV1Codec publishes AV1 as an av01 track. VA-API on Linux only, and AV1 cannot crop, so a size
// off the hardware's block alignment fails too.
func AV1Codec() Codec { return ffi.MoqVideoCodecAv1() }

// PixelFormat is a CPU pixel layout; build one with I420PixelFormat or RgbaPixelFormat.
type PixelFormat = *ffi.MoqVideoPixelFormat

// I420PixelFormat is tightly-packed planar I420: Y, then U, then V.
func I420PixelFormat() PixelFormat { return ffi.MoqVideoPixelFormatI420() }

// RgbaPixelFormat is tightly-packed RGBA, four bytes per pixel.
func RgbaPixelFormat() PixelFormat { return ffi.MoqVideoPixelFormatRgba() }

// Backend selects a specific encoder or decoder backend; build one with HardwareBackend,
// SoftwareBackend, or NamedBackend.
type Backend = ffi.MoqVideoBackend

// HardwareBackend requires a platform hardware codec, failing if none is available.
func HardwareBackend() Backend { return ffi.MoqVideoBackendHardware{} }

// SoftwareBackend requires the software codec, for H.264 only: openh264 to encode, kodecs-h264 to decode.
func SoftwareBackend() Backend { return ffi.MoqVideoBackendSoftware{} }

// NamedBackend selects a specific backend these bindings compile, such as "videotoolbox"
// (macOS, iOS), "mediafoundation" (Windows), "v4l2" (decode, Linux), or in software
// "openh264" (encode) or "kodecs-h264" (decode). Naming one this build lacks fails with a no-codec error.
func NamedBackend(name string) Backend { return ffi.MoqVideoBackendNamed{Name: name} }

// FrameRate is an exact video frame rate in frames per second.
type FrameRate = ffi.MoqVideoFrameRate

// EncoderInput declares the pixel layout, resolution, and framerate of written frames.
type EncoderInput = ffi.MoqVideoEncoderInput

// Preset controls how the encoder trades latency for compression.
type Preset = ffi.MoqVideoPreset

const (
	PresetLowLatency = ffi.MoqVideoPresetLowLatency
	PresetBalanced   = ffi.MoqVideoPresetBalanced
	PresetQuality    = ffi.MoqVideoPresetQuality
)

// EncoderOutput configures the codec, bitrate, join, backend, and preset.
type EncoderOutput struct {
	Codec Codec
	// Bitrate is the target in bits per second; nil derives one from the resolution and framerate.
	Bitrate *uint64
	// Join is the time between join points; nil keyframes every 2 seconds.
	Join *time.Duration
	// Backend selects the encoder. Nil prefers a platform hardware encoder, falling back to
	// software.
	Backend Backend
	// Preset selects the encoder's compression policy. Nil uses the encoder default.
	Preset *Preset
}

func (o EncoderOutput) ffi() (ffi.MoqVideoEncoderOutput, error) {
	var backend *Backend
	if o.Backend != nil {
		backend = &o.Backend
	}
	return ffi.MoqVideoEncoderOutput{Codec: o.Codec, Bitrate: o.Bitrate, Join: o.Join, Backend: backend, Preset: o.Preset}, bridge.NonNegative(o.Join, "join")
}

// Frame is one raw picture with its presentation timestamp.
type Frame = ffi.MoqVideoFrame

// Packet is one encoded access unit from an Encoder.
type Packet = ffi.MoqVideoPacket

// DecoderOutput configures the decoder and how it delivers frames.
type DecoderOutput struct {
	Resize *media.Dimensions
	// Delay.Min is the playout delay, where a cold join starts; Delay.Max is how far a stalled
	// group may fall behind before it is skipped. The zero Delay leaves Min unstated, which the
	// decoder starts as zero, and Max zero.
	Delay   moq.Delay
	Surface bool
	// Start defaults to media.DecodeStartOldest, reaching back by Delay.Max.
	// To decode every cached group, set Delay.MaxUnlimited and leave Delay.Min nil.
	// A live player sets media.DecodeStartLatest, which skips the cached backlog but reaches back by
	// the playout delay, as far as the max delay and the track's max age keep groups, so a player
	// switching renditions drops what it already showed.
	Start media.DecodeStart
	// Backend selects the decoder. Nil prefers a platform hardware decoder, falling back to
	// software, and may pick the higher-latency V4L2 decoder on a Raspberry Pi 4. Use SoftwareBackend for kodecs-h264.
	Backend Backend
}

func (o DecoderOutput) ffi() (ffi.MoqVideoDecoderOutput, error) {
	// Go's zero value maps to the native default, DecodeStartOldest.
	var start *media.DecodeStart
	if o.Start != 0 {
		start = &o.Start
	}
	var backend *Backend
	if o.Backend != nil {
		backend = &o.Backend
	}
	delay, err := bridge.Delay(o.Delay)
	return ffi.MoqVideoDecoderOutput{
		Resize: o.Resize, Delay: &delay, Estimate: false, Surface: o.Surface, Start: start, Backend: backend,
	}, err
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
// request for it while a request handler is live. A call in flight and later calls fail with
// moq.ErrClosed; closing again does nothing.
func (p *Producer) Close() { p.inner.Close() }

// Finish drains the encoder and ends the track.
func (p *Producer) Finish(ctx context.Context) error {
	return bridge.CallErr(ctx, nil, func(ctx context.Context) error { return p.inner.Finish(ctx, nil) })
}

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

// Close releases the encoder, dropping any access unit not yet received. A call in flight
// finishes first. Later calls fail with moq.ErrClosed; closing again does nothing.
func (e *Encoder) Close() { e.inner.Close() }

// Consumer subscribes to a video rendition and yields decoded frames.
type Consumer struct{ inner *ffi.MoqVideoConsumer }

// TrackConfig names a catalog rendition and how to decode it.
type TrackConfig struct {
	// ID is the rendition's key in the catalog.
	ID string
	// Rendition is the rendition configuration, from the catalog.
	Rendition media.Video
	// Output configures the decoder; the zero value takes the defaults.
	Output DecoderOutput
}

// Subscribe subscribes to and decodes a catalog rendition, following its broadcast and track.
func Subscribe(ctx context.Context, broadcast *moq.BroadcastConsumer, config TrackConfig) (*Consumer, error) {
	out, err := config.Output.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqVideoConsumerSubscribe(ctx, bridge.BroadcastConsumer(broadcast), ffi.MoqVideoTrackConfig{Id: config.ID, Rendition: config.Rendition, Output: out})
	if err != nil {
		return nil, err
	}
	return &Consumer{inner}, nil
}

// Read is one item a Consumer reads, in delivery order: a ReadFrame, ReadGap, ReadEnd, or
// ReadUnknown.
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

// ReadUnknown is a read this version of the package cannot name yet; skip it.
type ReadUnknown struct{}

func (ReadFrame) read()   {}
func (ReadGap) read()     {}
func (ReadEnd) read()     {}
func (ReadUnknown) read() {}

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
	case ffi.MoqVideoReadUnknown:
		return ReadUnknown{}, nil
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
func (f *DecodedFrame) Surface() (Surface, error) {
	surface, err := f.inner.Surface()
	if err != nil || surface == nil {
		return nil, err
	}
	return *surface, nil
}

// Close releases the frame's surface back to the decoder, on the calling goroutine. Later
// Pixels and Surface calls fail with moq.ErrClosed; closing again does nothing.
func (f *DecodedFrame) Close() {
	f.inner.Close()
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
