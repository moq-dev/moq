// Package audio owns native audio encoding, publication, and decoding.
package audio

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

// Codec selects the audio codec; build one with OpusCodec or AacCodec.
type Codec = *ffi.MoqAudioCodec

// OpusCodec selects Opus (RFC 6716).
func OpusCodec() Codec { return ffi.MoqAudioCodecOpus() }

// AacCodec selects AAC-LC through the platform's encoder; a host without one refuses it.
// Leave FrameDuration at 0 for AAC's own frame.
func AacCodec() Codec { return ffi.MoqAudioCodecAac() }

// SampleFormat is a raw PCM sample layout, mirroring WebCodecs AudioData.format; build one
// with F32SampleFormat and the like, and compare a received one with Eq or by Name.
type SampleFormat = *ffi.MoqAudioSampleFormat

// U8SampleFormat is unsigned 8-bit interleaved PCM.
func U8SampleFormat() SampleFormat { return ffi.MoqAudioSampleFormatU8() }

// S16SampleFormat is signed 16-bit interleaved PCM.
func S16SampleFormat() SampleFormat { return ffi.MoqAudioSampleFormatS16() }

// S32SampleFormat is signed 32-bit interleaved PCM.
func S32SampleFormat() SampleFormat { return ffi.MoqAudioSampleFormatS32() }

// F32SampleFormat is 32-bit float interleaved PCM.
func F32SampleFormat() SampleFormat { return ffi.MoqAudioSampleFormatF32() }

// U8PlanarSampleFormat is unsigned 8-bit planar PCM, one buffer per channel.
func U8PlanarSampleFormat() SampleFormat { return ffi.MoqAudioSampleFormatU8Planar() }

// S16PlanarSampleFormat is signed 16-bit planar PCM, one buffer per channel.
func S16PlanarSampleFormat() SampleFormat { return ffi.MoqAudioSampleFormatS16Planar() }

// S32PlanarSampleFormat is signed 32-bit planar PCM, one buffer per channel.
func S32PlanarSampleFormat() SampleFormat { return ffi.MoqAudioSampleFormatS32Planar() }

// F32PlanarSampleFormat is 32-bit float planar PCM, one buffer per channel.
func F32PlanarSampleFormat() SampleFormat { return ffi.MoqAudioSampleFormatF32Planar() }

// EncoderInput declares the PCM layout written to a Producer.
type EncoderInput = ffi.MoqAudioEncoderInput

// Packet is one encoded payload from an Encoder.
type Packet = ffi.MoqAudioPacket

// EncoderFinish holds the packets Encoder.Finish drains and the padded samples to discard.
type EncoderFinish = ffi.MoqAudioEncoderFinished

// EncoderOutput configures the codec side: codec, rate, channels, bitrate, and frame duration (0 takes the codec's own frame; 10 ms Opus halves the packetization delay).
type EncoderOutput struct {
	Codec         Codec
	SampleRate    *uint32
	Channels      *uint32
	Bitrate       *uint64
	FrameDuration time.Duration
}

func (o EncoderOutput) ffi() (ffi.MoqAudioEncoderOutput, error) {
	// Go's zero value is the native null: the codec's own frame.
	var frame *time.Duration
	if o.FrameDuration != 0 {
		frame = &o.FrameDuration
	}
	return ffi.MoqAudioEncoderOutput{Codec: o.Codec, SampleRate: o.SampleRate, Channels: o.Channels, Bitrate: o.Bitrate, FrameDuration: frame}, bridge.NonNegative(frame, "audio frame duration")
}

// DecoderOutput configures the PCM a Consumer delivers, how stale a group may get before it is skipped, and the playout delay.
type DecoderOutput struct {
	Format     SampleFormat
	SampleRate *uint32
	Channels   *uint32
	// Delay.Min is the jitter buffer to hold ahead of the playhead, and where a cold join starts;
	// Delay.Max bounds how stale a group may get before it is skipped, and adds no buffering. The
	// zero Delay leaves Min unstated, which the decoder starts as zero, or with Estimate at the
	// estimator's cold start, and Max zero.
	Delay moq.Delay
	// Estimate measures the playout delay from arrival timing, never below Delay.Min; false holds
	// exactly Delay.Min. nil estimates.
	Estimate *bool
	// Start defaults to media.DecodeStartOldest, reaching back by Delay.Max plus audio warmup.
	// To decode every cached group, set Delay.MaxUnlimited and leave Delay.Min nil.
	// A live player sets media.DecodeStartLatest, which skips the cached backlog but reaches back by
	// the playout delay plus the warmup, as far as the max delay and the track's max age keep groups,
	// so a player switching renditions trims at the last media it played.
	Start media.DecodeStart
}

func (o DecoderOutput) ffi() (ffi.MoqAudioDecoderOutput, error) {
	if o.Format == nil {
		return ffi.MoqAudioDecoderOutput{}, fmt.Errorf("audio decoder output needs a Format")
	}
	delay, err := bridge.Delay(o.Delay)
	if err != nil {
		return ffi.MoqAudioDecoderOutput{}, err
	}
	// Go's zero value maps to the native default, DecodeStartOldest.
	var start *media.DecodeStart
	if o.Start != 0 {
		start = &o.Start
	}
	estimate := o.Estimate == nil || *o.Estimate
	return ffi.MoqAudioDecoderOutput{Format: o.Format, SampleRate: o.SampleRate, Channels: o.Channels, Delay: &delay, Estimate: estimate, Start: start}, nil
}

// Frame is interleaved PCM with its presentation timestamp.
type Frame = ffi.MoqAudioFrame

// Read is one item a Consumer reads, in delivery order: a ReadFrame, ReadGap, ReadEnd, or
// ReadUnknown.
type Read interface{ read() }

// ReadFrame is decoded PCM.
type ReadFrame struct {
	Frame Frame
}

// ReadGap is media lost after what was already read: what follows does not continue it.
type ReadGap struct {
	// Timestamp is the furthest presentation point already read.
	Timestamp moq.Timestamp
	// Duration is an upper bound on how long until the next frame resumes.
	Duration time.Duration
}

// ReadEnd is where the publisher stopped its encoder: it paused, switched source, or finished.
// Frames that follow and start before End are its remaining media; the first at or past End
// comes from a fresh encoder.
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

func audioRead(raw ffi.MoqAudioRead) (Read, error) {
	switch read := raw.(type) {
	case ffi.MoqAudioReadFrame:
		return ReadFrame{Frame: read.Frame}, nil
	case ffi.MoqAudioReadGap:
		return ReadGap{Timestamp: read.Timestamp, Duration: read.Duration}, nil
	case ffi.MoqAudioReadEnd:
		return ReadEnd{End: read.End}, nil
	case ffi.MoqAudioReadUnknown:
		return ReadUnknown{}, nil
	}
	return nil, fmt.Errorf("unknown audio read: %T", raw)
}

// Producer encodes PCM and publishes it as a track in a broadcast's catalog.
type Producer struct{ inner *ffi.MoqAudioProducer }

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
}

// NewProducer opens an audio track on the catalog's broadcast and registers its rendition.
func NewProducer(catalog *media.CatalogProducer, options ProducerOptions) (*Producer, error) {
	raw, err := options.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := ffi.NewMoqAudioProducer(bridge.CatalogProducer(catalog), raw)
	if err != nil {
		return nil, err
	}
	return &Producer{inner}, nil
}

// NewRequestedProducer opens an audio track on the track a subscriber's request asks for, which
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
	inner, err := ffi.MoqAudioProducerRequested(bridge.CatalogProducer(catalog), bridge.TrackRequest(request), raw)
	if err != nil {
		return nil, err
	}
	return &Producer{inner}, nil
}

func (o ProducerOptions) ffi() (ffi.MoqAudioProducerOptions, error) {
	if o.Input.Format == nil {
		return ffi.MoqAudioProducerOptions{}, fmt.Errorf("audio encoder input needs a Format")
	}
	out, err := o.Output.ffi()
	if err != nil {
		return ffi.MoqAudioProducerOptions{}, err
	}
	var bw **ffi.MoqAllocator
	if o.Bandwidth != nil {
		raw := bridge.Allocator(o.Bandwidth)
		bw = &raw
	}
	return ffi.MoqAudioProducerOptions{Input: o.Input, Output: out, Track: o.Track, Bandwidth: bw}, nil
}

// Demand returns a watch-only handle to whether the track has subscribers.
func (p *Producer) Demand() (*moq.TrackDemand, error) {
	inner, err := p.inner.Demand()
	if err != nil {
		return nil, err
	}
	return bridge.TrackDemand(inner).(*moq.TrackDemand), nil
}

// Reanchor re-anchors the timeline to the next frame after an idle gap.
func (p *Producer) Reanchor() error { return p.inner.Reanchor() }

// Write encodes and publishes one PCM frame in the configured input layout.
func (p *Producer) Write(value Frame) error {
	return p.inner.Write(value)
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
// request for it while a request handler is live. Later calls fail with moq.ErrClosed;
// closing again does nothing.
func (p *Producer) Close() { p.inner.Close() }

// Finish flushes pending samples and ends the track.
func (p *Producer) Finish() error { return p.inner.Finish() }

// Encoder encodes PCM without publishing it.
//
// AAC starts with the encoder's priming, which the AudioSpecificConfig cannot declare: 2112
// samples on AudioToolbox (macOS and iOS), none on Media Foundation (Windows), and 1024 from the
// software encoder elsewhere. Stamp packet n at origin + n*1024 - priming samples, as Producer
// does, or the audio decodes that much late. Producer picks an origin at least the priming past
// zero and past the previous stream's end, so no packet stamps negative or overlaps it.
type Encoder struct{ inner *ffi.MoqAudioEncoder }

// NewEncoder opens a codec-only encoder, blocking while it starts.
func NewEncoder(ctx context.Context, output EncoderOutput) (*Encoder, error) {
	raw, err := output.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := bridge.Call(ctx, nil, func(ctx context.Context) (*ffi.MoqAudioEncoder, error) {
		return ffi.MoqAudioEncoderOpen(ctx, raw)
	})
	if err != nil {
		return nil, err
	}
	return &Encoder{inner}, nil
}

// FrameSize is the samples per channel each Encode call takes.
func (e *Encoder) FrameSize() (uint64, error) { return e.inner.FrameSize() }

// TrackInit is the OpusHead or AudioSpecificConfig that publishes these packets via media.NewAudioTrackProducer.
func (e *Encoder) TrackInit() (media.AudioInit, error) { return e.inner.TrackInit() }

// SetBitrate retunes the live encoder in bits per second.
func (e *Encoder) SetBitrate(ctx context.Context, value uint64) error {
	return bridge.CallErr(ctx, nil, func(ctx context.Context) error { return e.inner.SetBitrate(ctx, value) })
}

// Encode submits one codec-sized interleaved f32 frame, whose packet Receive returns,
// blocking until the codec takes it.
func (e *Encoder) Encode(ctx context.Context, pcm []float32) error {
	return bridge.CallErr(ctx, nil, func(ctx context.Context) error { return e.inner.Encode(ctx, pcm) })
}

// Receive pops the oldest ready packet, or nil while the codec holds the rest; call it until nil.
func (e *Encoder) Receive() (*Packet, error) { return e.inner.Receive() }

// Flush marks the end of input, so Receive returns every packet the codec still holds, without closing the encoder.
//
// Nothing is padded, so the input the codec's lookahead still holds never comes out: AAC drops
// its priming's worth, the last 2112 samples on AudioToolbox (44 ms at 48 kHz) or 1024 from the
// software encoder, and primes again from the next frame. Media Foundation's AAC, Opus, and PCM
// drop nothing. End a stream with Finish instead.
func (e *Encoder) Flush(ctx context.Context) error { return bridge.CallErr(ctx, nil, e.inner.Flush) }

// Finish pads an optional partial frame, drains the codec, and closes the encoder.
//
// ctx is checked only before the drain starts: the drain closes the encoder, so its packets are
// returned even if ctx ends meanwhile, since nothing could recover them afterward.
func (e *Encoder) Finish(ctx context.Context, pcm []float32) (EncoderFinish, error) {
	if err := ctx.Err(); err != nil {
		return EncoderFinish{}, err
	}
	return bridge.Call(context.WithoutCancel(ctx), nil, func(ctx context.Context) (EncoderFinish, error) {
		return e.inner.Finish(ctx, pcm)
	})
}

// Close releases the encoder, dropping any packet not yet received. Later calls fail with
// moq.ErrClosed; closing again does nothing.
func (e *Encoder) Close() { e.inner.Close() }

// Consumer subscribes to an audio rendition and yields decoded PCM.
type Consumer struct{ inner *ffi.MoqAudioConsumer }

// TrackConfig names a catalog rendition and how to decode it.
type TrackConfig struct {
	// ID is the rendition's key in the catalog.
	ID string
	// Rendition is the rendition configuration, from the catalog.
	Rendition media.Audio
	// Output is the PCM layout and playout to decode to.
	Output DecoderOutput
}

// Subscribe subscribes to and decodes a catalog rendition, following its broadcast and track.
func Subscribe(ctx context.Context, broadcast *moq.BroadcastConsumer, config TrackConfig) (*Consumer, error) {
	if err := bridge.Audio(config.Rendition); err != nil {
		return nil, err
	}
	out, err := config.Output.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqAudioConsumerSubscribe(ctx, bridge.BroadcastConsumer(broadcast), ffi.MoqAudioTrackConfig{Id: config.ID, Rendition: config.Rendition, Output: out})
	if err != nil {
		return nil, err
	}
	return &Consumer{inner}, nil
}

// Next returns the next decoded frame, gap, or encoder end, or (nil, nil) when the track ends.
func (d *Consumer) Next(ctx context.Context) (Read, error) {
	raw, err := bridge.Call(ctx, nil, d.inner.Next)
	if err != nil || raw == nil {
		return nil, err
	}
	return audioRead(*raw)
}

// All ranges over every read until the track ends or the loop breaks.
func (d *Consumer) All(ctx context.Context) iter.Seq2[Read, error] {
	return bridge.Seq(ctx, d.inner.Cancel, d.Next)
}

// SampleRate returns the delivered PCM sample rate in Hz after resampling.
func (d *Consumer) SampleRate() uint32 { return d.inner.SampleRate() }

// Channels returns the delivered PCM channel count after remixing.
func (d *Consumer) Channels() uint32 { return d.inner.Channels() }

// Delay is the playout delay to hold ahead of the playhead: the fixed one, or the estimate from every frame read so far.
// The estimate measures when Next returns, so call it again as soon as the previous frame is handled.
func (d *Consumer) Delay() time.Duration {
	return d.inner.Delay()
}

// Cancel stops the stream.
func (d *Consumer) Cancel() { d.inner.Cancel() }
