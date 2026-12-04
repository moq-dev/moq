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

// SampleFormat is a raw PCM sample layout, mirroring WebCodecs AudioData.format.
type SampleFormat = ffi.MoqAudioSampleFormat

// SampleFormat values.
const (
	// SampleFormatU8 is unsigned 8-bit interleaved PCM.
	SampleFormatU8 = ffi.MoqAudioSampleFormatU8
	// SampleFormatS16 is signed 16-bit interleaved PCM.
	SampleFormatS16 = ffi.MoqAudioSampleFormatS16
	// SampleFormatS32 is signed 32-bit interleaved PCM.
	SampleFormatS32 = ffi.MoqAudioSampleFormatS32
	// SampleFormatF32 is 32-bit float interleaved PCM.
	SampleFormatF32 = ffi.MoqAudioSampleFormatF32
	// SampleFormatU8Planar is unsigned 8-bit planar PCM, one buffer per channel.
	SampleFormatU8Planar = ffi.MoqAudioSampleFormatU8Planar
	// SampleFormatS16Planar is signed 16-bit planar PCM, one buffer per channel.
	SampleFormatS16Planar = ffi.MoqAudioSampleFormatS16Planar
	// SampleFormatS32Planar is signed 32-bit planar PCM, one buffer per channel.
	SampleFormatS32Planar = ffi.MoqAudioSampleFormatS32Planar
	// SampleFormatF32Planar is 32-bit float planar PCM, one buffer per channel.
	SampleFormatF32Planar = ffi.MoqAudioSampleFormatF32Planar
)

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
	Bitrate       *uint32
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
	// Start is where to begin on a track that already holds groups; zero is media.DecodeStartOldest.
	// A live player sets media.DecodeStartLatest, which skips the cached backlog but reaches back by
	// the playout delay plus the warmup, as far as the max delay and the track's max age keep groups,
	// so a player switching renditions trims at the last media it played.
	Start media.DecodeStart
}

func (o DecoderOutput) ffi() (ffi.MoqAudioDecoderOutput, error) {
	delay, err := bridge.Delay(o.Delay)
	if err != nil {
		return ffi.MoqAudioDecoderOutput{}, err
	}
	// Go's zero value is the native null: the oldest group.
	var start *media.DecodeStart
	if o.Start != 0 {
		start = &o.Start
	}
	estimate := o.Estimate == nil || *o.Estimate
	return ffi.MoqAudioDecoderOutput{Format: o.Format, SampleRate: o.SampleRate, Channels: o.Channels, Delay: &delay, Estimate: estimate, Start: start}, nil
}

// Frame is interleaved PCM with its presentation timestamp.
type Frame = ffi.MoqAudioFrame

// Read is one item a Consumer reads, in delivery order: a ReadFrame, ReadGap, or ReadEnd.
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

func (ReadFrame) read() {}
func (ReadGap) read()   {}
func (ReadEnd) read()   {}

func audioRead(raw ffi.MoqAudioRead) (Read, error) {
	switch read := raw.(type) {
	case ffi.MoqAudioReadFrame:
		return ReadFrame{Frame: read.Frame}, nil
	case ffi.MoqAudioReadGap:
		return ReadGap{Timestamp: read.Timestamp, Duration: read.Duration}, nil
	case ffi.MoqAudioReadEnd:
		return ReadEnd{End: read.End}, nil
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
// request for it while a request handler is live. The producer is unusable afterwards.
func (p *Producer) Close() { p.inner.Destroy() }

// Finish flushes pending samples and ends the track.
func (p *Producer) Finish() error { return p.inner.Finish() }

// Encoder encodes PCM without publishing it.
type Encoder struct{ inner *ffi.MoqAudioEncoder }

// NewEncoder opens a codec-only encoder.
func NewEncoder(output EncoderOutput) (*Encoder, error) {
	raw, err := output.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := ffi.NewMoqAudioEncoder(raw)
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
func (e *Encoder) SetBitrate(value uint64) error { return e.inner.SetBitrate(value) }

// Encode submits one codec-sized interleaved f32 frame, whose packet Receive returns.
func (e *Encoder) Encode(pcm []float32) error { return e.inner.Encode(pcm) }

// Receive pops the oldest ready packet, or nil while the codec holds the rest; call it until nil.
func (e *Encoder) Receive() (*Packet, error) { return e.inner.Receive() }

// Flush marks the end of input, so Receive returns every packet the codec still holds, without closing the encoder.
func (e *Encoder) Flush() error { return e.inner.Flush() }

// Finish pads an optional partial frame, drains the codec, and closes the encoder.
func (e *Encoder) Finish(pcm []float32) (EncoderFinish, error) { return e.inner.Finish(pcm) }

// Consumer subscribes to an audio rendition and yields decoded PCM.
type Consumer struct{ inner *ffi.MoqAudioConsumer }

// Subscribe subscribes to the catalog rendition id, following its broadcast and track.
func Subscribe(ctx context.Context, broadcast *moq.BroadcastConsumer, id string, rendition media.Audio, output DecoderOutput) (*Consumer, error) {
	if err := bridge.Audio(rendition); err != nil {
		return nil, err
	}
	out, err := output.ffi()
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqAudioConsumerSubscribe(ctx, bridge.BroadcastConsumer(broadcast), id, rendition, out)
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

// Delay is the playout delay to hold ahead of the playhead: the fixed one, or the estimate from every frame read so far.
// The estimate measures when Next returns, so call it again as soon as the previous frame is handled.
func (d *Consumer) Delay() time.Duration {
	return d.inner.Delay()
}

// Cancel stops the stream.
func (d *Consumer) Cancel() { d.inner.Cancel() }
