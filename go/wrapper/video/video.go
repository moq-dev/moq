// Package video owns native video encoding, publication, and decoding.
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

// Codec selects the video codec; build one with moq.H264VideoCodec or moq.H265VideoCodec.
type Codec = *ffi.MoqVideoCodec

// PixelFormat is a CPU pixel layout (I420 or RGBA).
type PixelFormat = *ffi.MoqVideoPixelFormat

// EncoderBackend selects the encoder backend; build one with moq.AutoEncoder and friends.
type EncoderBackend = ffi.MoqVideoEncoderBackend

// FrameRate is an exact video frame rate in frames per second.
type FrameRate = ffi.MoqVideoFrameRate

// EncoderInput declares the pixel layout, resolution, and framerate of written frames.
type EncoderInput = ffi.MoqVideoEncoderInput

// EncoderOutput configures the codec, bitrate, join, and backend preference; a nil Join keyframes every 2 seconds.
type EncoderOutput = ffi.MoqVideoEncoderOutput

// Frame is one raw picture with its presentation timestamp.
type Frame = ffi.MoqVideoFrame

// Packet is one encoded access unit from an Encoder.
type Packet = ffi.MoqVideoPacket

// DecoderOutput configures an optional resize, a delay, whether frames keep the decoder's surface (macOS only), and where to start.
type DecoderOutput struct {
	Resize *media.Dimensions
	// Delay.Min is the playout delay, where a cold join starts; Delay.Max is how far a stalled
	// group may fall behind before it is skipped. The zero Delay leaves Min unstated, which the
	// decoder starts as zero, and Max zero.
	Delay   moq.Delay
	Surface bool
	// Start is where to begin on a track that already holds groups; zero is media.DecodeStartOldest.
	// A live player sets media.DecodeStartLatest so a reopened decoder skips the cached backlog.
	Start media.DecodeStart
}

func (o DecoderOutput) ffi() (ffi.MoqVideoDecoderOutput, error) {
	// Go's zero value is the native null: the oldest group.
	var start *media.DecodeStart
	if o.Start != 0 {
		start = &o.Start
	}
	delay, err := bridge.Delay(o.Delay)
	return ffi.MoqVideoDecoderOutput{Resize: o.Resize, Delay: &delay, Surface: o.Surface, Start: start}, err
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

// NewProducer opens a video track on the catalog's broadcast and registers its rendition.
func NewProducer(catalog *media.CatalogProducer, options ProducerOptions) (*Producer, error) {
	raw, err := options.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := ffi.NewMoqVideoProducer(bridge.CatalogProducer(catalog), raw)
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
func NewRequestedProducer(catalog *media.CatalogProducer, request *moq.TrackRequest, options ProducerOptions) (*Producer, error) {
	raw, err := options.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqVideoProducerRequested(bridge.CatalogProducer(catalog), bridge.TrackRequest(request), raw)
	if err != nil {
		return nil, err
	}
	return &Producer{inner}, nil
}

func (o ProducerOptions) ffi() (ffi.MoqVideoProducerOptions, error) {
	if err := bridge.NonNegative(o.Output.Join, "join"); err != nil {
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
	return ffi.MoqVideoProducerOptions{Input: o.Input, Output: o.Output, Track: o.Track, Bandwidth: bw, Lower: lower}, nil
}

// Demand returns a watch-only handle to whether the track has subscribers.
func (p *Producer) Demand() (*moq.TrackDemand, error) {
	inner, err := p.inner.Demand()
	if err != nil {
		return nil, err
	}
	return bridge.TrackDemand(inner).(*moq.TrackDemand), nil
}

// Write encodes and publishes one raw picture in the configured input layout.
func (p *Producer) Write(value Frame) error {
	return p.inner.Write(value)
}

// Cut starts a new group at the next written picture.
func (p *Producer) Cut() error { return p.inner.Cut() }

// SetBitrate retunes the live encoder in bits per second.
func (p *Producer) SetBitrate(value uint64) error { return p.inner.SetBitrate(value) }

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
func (p *Producer) Finish() error { return p.inner.Finish() }

// Encoder encodes raw pictures without publishing them.
type Encoder struct{ inner *ffi.MoqVideoEncoder }

// NewEncoder opens a codec-only encoder.
func NewEncoder(input EncoderInput, output EncoderOutput) (*Encoder, error) {
	if err := bridge.NonNegative(output.Join, "join"); err != nil {
		return nil, err
	}
	inner, err := ffi.NewMoqVideoEncoder(input, output)
	if err != nil {
		return nil, err
	}
	return &Encoder{inner}, nil
}

// Encode submits one picture, whose access units Receive returns.
func (e *Encoder) Encode(value Frame) error { return e.inner.Encode(value) }

// Receive pops the oldest ready access unit, or nil while the codec holds the rest; call it until nil.
func (e *Encoder) Receive() (*Packet, error) { return e.inner.Receive() }

// Cut forces the next encoded picture to start a new group.
func (e *Encoder) Cut() error { return e.inner.Cut() }

// SetBitrate retunes the live encoder in bits per second.
func (e *Encoder) SetBitrate(value uint64) error { return e.inner.SetBitrate(value) }

// Flush marks the end of input, so Receive returns every access unit the codec still holds, without closing the encoder.
func (e *Encoder) Flush() error { return e.inner.Flush() }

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
	Frame *moq.VideoDecodedFrame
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
		return ReadFrame{Frame: bridge.VideoDecodedFrame(read.Frame).(*moq.VideoDecodedFrame)}, nil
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
