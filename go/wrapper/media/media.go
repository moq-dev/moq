// Package media owns catalogs, encoded media imports, and container consumers.
package media

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"iter"
	"time"

	"moq.dev/moq"
	ffi "moq.dev/moq-ffi/moq"
	"moq.dev/moq/internal/bridge"
)

func init() {
	bridge.CatalogProducer = func(v any) *ffi.MoqMediaCatalogProducer { return v.(*CatalogProducer).inner }
}

type (
	// Audio describes one audio rendition in a broadcast catalog: codec, sample rate, channel count, and container.
	Audio = ffi.MoqAudio
	// Catalog is a broadcast's manifest: its video and audio renditions plus display metadata.
	Catalog = ffi.MoqCatalog
	// Dimensions is a width and height in pixels.
	Dimensions = ffi.MoqDimensions
	// DecodeStart is where an audio or video decoder starts on a track that already holds groups.
	DecodeStart = ffi.MoqDecodeStart
	// Video describes one catalog rendition, including whether the publisher recommends temporarily avoiding it.
	Video = ffi.MoqVideo
	// VideoHint supplies catalog fields a video stream can't reveal itself, such as bitrate, filling only the gaps.
	VideoHint = ffi.MoqVideoHint
	// AudioFormat is a single audio codec an importer can parse.
	AudioFormat = ffi.MoqAudioFormat
	// VideoFormat is a single video codec an importer can parse. The two H.26x pairs
	// differ by framing, not codec: Avc1/Hvc1 are length-prefixed with an out-of-band
	// config record, H264/H265 are a raw Annex B elementary stream with the parameter
	// sets inline.
	VideoFormat = ffi.MoqVideoFormat
	// ContainerFormat is a container that publishes its own tracks.
	ContainerFormat = ffi.MoqContainerFormat
	// VideoProperties holds catalog properties shared by every video rendition; nil fields clear those properties.
	VideoProperties = ffi.MoqVideoProperties
	// Container selects how subscribed media frames are demuxed. Build one with
	// LegacyContainer, CmafContainer, LocContainer, RawContainer, or CtsContainer; raw and
	// CTS need a timed track. A catalog reports ContainerUnknown
	// for a container this version cannot name yet, which a subscription refuses.
	Container = ffi.MoqContainer
	// ContainerLegacy is the legacy hang container variant of Container; build one with LegacyContainer.
	ContainerLegacy = ffi.MoqContainerLegacy
	// ContainerCmaf is the CMAF (fMP4) container variant of Container, carrying its init segment; build one with CmafContainer.
	ContainerCmaf = ffi.MoqContainerCmaf
	// ContainerLoc is the low-overhead container variant of Container; build one with LocContainer.
	ContainerLoc = ffi.MoqContainerLoc
	// ContainerRaw is the zero-overhead raw container variant of Container; build one with RawContainer.
	ContainerRaw = ffi.MoqContainerRaw
	// ContainerCts is the CTS-varint container variant of Container; build one with CtsContainer.
	ContainerCts = ffi.MoqContainerCts
	// ContainerUnknown is a container this version of the bindings cannot name yet.
	ContainerUnknown = ffi.MoqContainerUnknown
	// Rendition is a catalog rendition: its ID (catalog key) and config. Build one with VideoRendition or AudioRendition.
	Rendition = ffi.MoqRendition
	// RenditionVideo is the video variant of Rendition; build one with VideoRendition.
	RenditionVideo = ffi.MoqRenditionVideo
	// RenditionAudio is the audio variant of Rendition; build one with AudioRendition.
	RenditionAudio = ffi.MoqRenditionAudio

	// AudioInit describes an audio codec and its initialization bytes.
	AudioInit = ffi.MoqAudioInit
)

// VideoInit describes a video codec, initialization bytes, and hints.
type VideoInit struct {
	// Format selects the video codec.
	Format *VideoFormat
	// Data supplies codec init bytes (an avcC, an hvcC, ...); may be empty for a format that resolves in band.
	Data []byte
	// Label is a human-readable rendition name for a track picker.
	Label *string
	// Hint carries catalog fields the stream cannot reveal itself.
	Hint *VideoHint
	// Lower is the next lower rendition of the same source, a *TrackProducer or a
	// *TrackStreamProducer: this track then sits one priority below it, so a bandwidth
	// allocator funds that one first.
	Lower Producer
}

// Producer is a single-track producer of either kind, *TrackProducer or
// *TrackStreamProducer, such as a video rendition's Lower.
type Producer interface {
	// producer is nil for a nil pointer, which means no producer, as a nil Lower does.
	producer() ffi.MoqMediaProducer
}

func (init VideoInit) ffi() ffi.MoqVideoInit {
	var lower *ffi.MoqMediaProducer
	if init.Lower != nil {
		if producer := init.Lower.producer(); producer != nil {
			lower = &producer
		}
	}
	return ffi.MoqVideoInit{Format: init.Format, Data: init.Data, Label: init.Label, Hint: init.Hint, Lower: lower}
}

// Timebase shares a source's timestamp offset without keeping its broadcast open.
type Timebase struct{ inner *ffi.MoqMediaTimebase }

// NewTimebase creates a shared source timebase owned by broadcast.
func NewTimebase(broadcast *moq.BroadcastProducer) (*Timebase, error) {
	inner, err := ffi.NewMoqMediaTimebase(bridge.BroadcastProducer(broadcast))
	if err != nil {
		return nil, err
	}
	return &Timebase{inner: inner}, nil
}

// Close releases this timebase handle on the calling goroutine; existing imports keep their offset.
func (t *Timebase) Close() { t.inner.Destroy() }

// ContainerInit describes a container, its leading bytes and an optional shared timebase.
type ContainerInit struct {
	// Format selects the container parser.
	Format *ContainerFormat
	// Data supplies the leading container bytes.
	Data []byte
	// Timebase shares a source offset, or nil for an independent offset.
	Timebase *Timebase
}

// MediaFrame is a container-decoded payload, presentation timestamp, and keyframe flag.
type MediaFrame = ffi.MoqMediaFrame

// Target is the named or requested track an importer publishes.
type Target interface{ target() }

// Named publishes a new track with a chosen name, or a format-derived unique name.
type Named struct{ Name *string }

func (Named) target() {}

// Requested publishes a subscriber's pending track request.
type Requested struct{ Request *moq.TrackRequest }

func (Requested) target() {}

func targetFFI(target Target) (ffi.MoqMediaTarget, error) {
	switch target := target.(type) {
	case Named:
		return ffi.MoqMediaTargetNamed{Name: target.Name}, nil
	case Requested:
		if target.Request != nil {
			return ffi.MoqMediaTargetRequested{Request: bridge.TrackRequest(target.Request)}, nil
		}
	case *Named:
		if target != nil {
			return targetFFI(*target)
		}
	case *Requested:
		if target != nil {
			return targetFFI(*target)
		}
	}
	return nil, errors.New("media: a named target or a non-nil requested track is required")
}

// CatalogProducer updates a catalog without keeping its broadcast open.
type CatalogProducer struct{ inner *ffi.MoqMediaCatalogProducer }

// NewCatalogProducer creates a weak catalog handle for broadcast.
func NewCatalogProducer(broadcast *moq.BroadcastProducer) (*CatalogProducer, error) {
	inner, err := ffi.NewMoqMediaCatalogProducer(bridge.BroadcastProducer(broadcast))
	if err != nil {
		return nil, err
	}
	return &CatalogProducer{inner: inner}, nil
}

// Now reads the broadcast clock, fixing it for subsequent media producers.
func (c *CatalogProducer) Now() (moq.Timestamp, error) {
	return c.inner.Now()
}

// SetVideoProperties replaces the video properties shared by all renditions.
func (c *CatalogProducer) SetVideoProperties(properties VideoProperties) error {
	return c.inner.SetVideoProperties(properties)
}

// SetSection publishes an application catalog section from a JSON-serializable value.
func (c *CatalogProducer) SetSection(name string, value any) error {
	data, err := json.Marshal(value)
	if err != nil {
		return err
	}
	return c.inner.SetSection(name, string(data))
}

// RemoveSection removes an application catalog section if present.
func (c *CatalogProducer) RemoveSection(name string) error { return c.inner.RemoveSection(name) }

// Finish finishes the catalog, which ends the broadcast's content.
//
// Finish every track first. The broadcast stays announced and keeps serving its
// finished tracks to late subscribers until [moq.BroadcastProducer.Close] takes it
// offline; how long to keep it up is yours to decide.
func (c *CatalogProducer) Finish() error { return c.inner.Finish() }

// NewAudioTrackProducer imports encoded audio frames on target.
func NewAudioTrackProducer(broadcast *moq.BroadcastProducer, target Target, init AudioInit) (*TrackProducer, error) {
	resolved, err := targetFFI(target)
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqMediaTrackProducerAudio(bridge.BroadcastProducer(broadcast), resolved, init)
	if err != nil {
		return nil, err
	}
	return &TrackProducer{inner: inner}, nil
}

// NewVideoTrackProducer imports encoded video frames on target.
func NewVideoTrackProducer(broadcast *moq.BroadcastProducer, target Target, init VideoInit) (*TrackProducer, error) {
	resolved, err := targetFFI(target)
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqMediaTrackProducerVideo(bridge.BroadcastProducer(broadcast), resolved, init.ffi())
	if err != nil {
		return nil, err
	}
	return &TrackProducer{inner: inner}, nil
}

// NewVideoTrackStreamProducer imports a video byte stream on target.
func NewVideoTrackStreamProducer(broadcast *moq.BroadcastProducer, target Target, init VideoInit) (*TrackStreamProducer, error) {
	resolved, err := targetFFI(target)
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqMediaTrackStreamProducerVideo(bridge.BroadcastProducer(broadcast), resolved, init.ffi())
	if err != nil {
		return nil, err
	}
	return &TrackStreamProducer{inner: inner}, nil
}

// NewContainerProducer imports a container from chunks split anywhere, such as a byte stream.
func NewContainerProducer(broadcast *moq.BroadcastProducer, init ContainerInit) (*ContainerProducer, error) {
	var timebase **ffi.MoqMediaTimebase
	if init.Timebase != nil {
		timebase = &init.Timebase.inner
	}
	inner, err := ffi.NewMoqMediaContainerProducer(bridge.BroadcastProducer(broadcast), ffi.MoqContainerInit{Format: init.Format, Data: init.Data, Timebase: timebase})
	if err != nil {
		return nil, err
	}
	return &ContainerProducer{inner: inner}, nil
}

// NewCatalogConsumer subscribes to broadcast's catalog updates, for a reader playing delay
// behind the live edge. A zero delay reads only the newest catalog, for a reader that applies
// each on arrival. A reader that holds each update until its media reaches the update's
// Timestamp passes its playout delay instead, and reads in order every update it may still
// need: one stays deliverable until it falls delay behind the live edge.
func NewCatalogConsumer(ctx context.Context, broadcast *moq.BroadcastConsumer, delay time.Duration) (*CatalogConsumer, error) {
	if err := bridge.NonNegative(&delay, "catalog delay"); err != nil {
		return nil, err
	}
	inner, err := ffi.MoqMediaCatalogConsumerSubscribe(ctx, bridge.BroadcastConsumer(broadcast), delay)
	if err != nil {
		return nil, err
	}
	return &CatalogConsumer{inner: inner}, nil
}

// TrackConfig names a catalog rendition and live delivery options.
type TrackConfig struct {
	Rendition    Rendition
	Subscription *moq.Subscription
}

// NewTrackConsumer subscribes to and decodes a catalog rendition, following its broadcast and track.
func NewTrackConsumer(ctx context.Context, broadcast *moq.BroadcastConsumer, config TrackConfig) (*TrackConsumer, error) {
	if err := bridge.Rendition(config.Rendition); err != nil {
		return nil, err
	}
	sub, err := bridge.Subscription(config.Subscription)
	if err != nil {
		return nil, err
	}
	inner, err := ffi.MoqMediaTrackConsumerSubscribe(ctx, bridge.BroadcastConsumer(broadcast), ffi.MoqMediaTrackConfig{Rendition: config.Rendition, Subscription: sub})
	if err != nil {
		return nil, err
	}
	return &TrackConsumer{inner: inner}, nil
}

// GroupConfig names a catalog rendition's group and fetch delivery options.
type GroupConfig struct {
	Rendition Rendition
	Start     uint64
	Options   *moq.FetchGroupOptions
}

// FetchGroup fetches and decodes exactly one group of a catalog rendition, following its broadcast and track.
func FetchGroup(ctx context.Context, broadcast *moq.BroadcastConsumer, config GroupConfig) (*GroupConsumer, error) {
	if err := bridge.Rendition(config.Rendition); err != nil {
		return nil, err
	}
	inner, err := ffi.MoqMediaGroupConsumerFetch(ctx, bridge.BroadcastConsumer(broadcast), ffi.MoqMediaGroupConfig{Rendition: config.Rendition, Start: config.Start, Options: config.Options})
	if err != nil {
		return nil, err
	}
	return &GroupConsumer{inner: inner}, nil
}

// NewGroupConsumer decodes a raw group with the catalog rendition's container and media role, as each frame lands.
//
// Only the rendition's role and container are used, since group is already the track's; the role
// tells a video or audio endpoint marker from a frame. Pair it with moq.TrackConsumer.RecvGroup to
// read media in arrival order: frame timestamps are container media time, not the transport's.
// Which groups arrive, and how long a stalled one stays readable, is the subscription's Delay.Max.
// Takes over group, whose handle is closed afterward; errors if it has already read a frame.
func NewGroupConsumer(group *moq.GroupConsumer, rendition Rendition) (*GroupConsumer, error) {
	if err := bridge.Rendition(rendition); err != nil {
		return nil, err
	}
	inner, err := ffi.NewMoqMediaGroupConsumer(bridge.GroupConsumer(group), rendition)
	if err != nil {
		return nil, err
	}
	return &GroupConsumer{inner: inner}, nil
}

// Resolve returns the broadcast serving rendition. The rendition's Broadcast reference, nil or
// empty, names broadcast itself; anything else names a sibling relative to it (e.g. "./source").
// Call it on a rendition that carries a reference before moq.BroadcastConsumer.SubscribeTrack or
// FetchGroup, which take a track name rather than a rendition: the rendition's Track, or its ID
// when nil. NewTrackConsumer, FetchGroup, audio.Subscribe, and video.Subscribe resolve it
// themselves.
//
// Errors if broadcast came from a local producer rather than an origin, since a standalone
// broadcast has no sibling to name.
func Resolve(ctx context.Context, broadcast *moq.BroadcastConsumer, rendition Rendition) (*moq.BroadcastConsumer, error) {
	if err := bridge.Rendition(rendition); err != nil {
		return nil, err
	}
	inner, err := bridge.BroadcastConsumer(broadcast).Resolve(ctx, rendition)
	if err != nil {
		return nil, err
	}
	return bridge.NewBroadcastConsumer(inner).(*moq.BroadcastConsumer), nil
}

// VideoRendition selects the video rendition the catalog lists under id.
func VideoRendition(id string, config Video) Rendition {
	return RenditionVideo{Id: id, Config: config}
}

// AudioRendition selects the audio rendition the catalog lists under id.
func AudioRendition(id string, config Audio) Rendition {
	return RenditionAudio{Id: id, Config: config}
}

// LegacyContainer selects the legacy hang container for a media subscription.
func LegacyContainer() Container {
	return ContainerLegacy{}
}

// CmafContainer selects the CMAF (fMP4) container for a media subscription,
// initialized from the given init segment.
func CmafContainer(init []byte) Container {
	return ContainerCmaf{Init: init}
}

// LocContainer selects the low-overhead container for a media subscription.
func LocContainer() Container {
	return ContainerLoc{}
}

// RawContainer selects the zero-overhead raw container for a media subscription.
func RawContainer() Container {
	return ContainerRaw{}
}

// CtsContainer selects the CTS-varint container for a media subscription.
func CtsContainer() Container {
	return ContainerCts{}
}

// AacAudioFormat selects Advanced Audio Coding, configured by an AudioSpecificConfig.
func AacAudioFormat() *AudioFormat {
	return ffi.MoqAudioFormatAac()
}

// OpusAudioFormat selects Opus, configured by an OpusHead.
func OpusAudioFormat() *AudioFormat {
	return ffi.MoqAudioFormatOpus()
}

// FlacAudioFormat selects FLAC, configured by its STREAMINFO block.
func FlacAudioFormat() *AudioFormat {
	return ffi.MoqAudioFormatFlac()
}

// Mp3AudioFormat selects MPEG-1/2 Audio Layer III.
func Mp3AudioFormat() *AudioFormat {
	return ffi.MoqAudioFormatMp3()
}

// Avc1VideoFormat selects H.264 with length-prefixed NALUs and an out-of-band avcC.
func Avc1VideoFormat() *VideoFormat {
	return ffi.MoqVideoFormatAvc1()
}

// H264VideoFormat selects H.264 as a raw Annex B elementary stream with inline SPS/PPS.
func H264VideoFormat() *VideoFormat {
	return ffi.MoqVideoFormatH264()
}

// Hvc1VideoFormat selects H.265 with length-prefixed NALUs and an out-of-band hvcC.
func Hvc1VideoFormat() *VideoFormat {
	return ffi.MoqVideoFormatHvc1()
}

// H265VideoFormat selects H.265 as a raw Annex B elementary stream with inline parameter sets.
func H265VideoFormat() *VideoFormat {
	return ffi.MoqVideoFormatH265()
}

// Av01VideoFormat selects AV1.
func Av01VideoFormat() *VideoFormat {
	return ffi.MoqVideoFormatAv01()
}

// Vp8VideoFormat selects VP8.
func Vp8VideoFormat() *VideoFormat {
	return ffi.MoqVideoFormatVp8()
}

// Vp9VideoFormat selects VP9.
func Vp9VideoFormat() *VideoFormat {
	return ffi.MoqVideoFormatVp9()
}

// Fmp4ContainerFormat selects fragmented MP4 / CMAF, split into one frame per sample.
func Fmp4ContainerFormat() *ContainerFormat {
	return ffi.MoqContainerFormatFmp4()
}

// Mp4ContainerFormat selects a regular MP4, its moov before or after its media, or a fragmented
// one, split into one frame per sample.
func Mp4ContainerFormat() *ContainerFormat {
	return ffi.MoqContainerFormatMp4()
}

// MkvContainerFormat selects Matroska / WebM.
func MkvContainerFormat() *ContainerFormat {
	return ffi.MoqContainerFormatMkv()
}

// TsContainerFormat selects an MPEG-2 transport stream.
func TsContainerFormat() *ContainerFormat {
	return ffi.MoqContainerFormatTs()
}

// FlvContainerFormat selects Flash Video, as used by RTMP.
func FlvContainerFormat() *ContainerFormat {
	return ffi.MoqContainerFormatFlv()
}

// DecodeStart values. A decoder's zero value starts at the oldest group.
const (
	// DecodeStartOldest decodes everything the track still holds: what a recorder, an export, or anything reading a finished track wants.
	DecodeStartOldest = ffi.MoqDecodeStartOldest
	// DecodeStartLatest joins at the group covering the live edge less the playout delay (plus an audio track's warmup), as far back as the max delay and the track's max age keep groups, and skips the older cached backlog: what a live player wants. A reopened decoder reaches back over media it may already have played, which a player switching renditions trims at what it played last.
	DecodeStartLatest = ffi.MoqDecodeStartLatest
)

// TrackProducer writes timestamped frames into a media track.
type TrackProducer struct {
	inner *ffi.MoqMediaTrackProducer
}

// Demand returns a watch-only handle to whether the track has subscribers.
func (m *TrackProducer) Demand() (*moq.TrackDemand, error) {
	inner, err := m.inner.Demand()
	if err != nil {
		return nil, err
	}
	return bridge.TrackDemand(inner).(*moq.TrackDemand), nil
}

// WriteFrame appends frame to the media track. The importer derives keyframe status from
// the bitstream, so a Frame carries only the payload and its timestamp.
func (m *TrackProducer) WriteFrame(frame moq.Frame) error {
	return m.inner.WriteFrame(frame)
}

// Discontinuity marks a timeline break, preserving the advertised jitter and delay.
func (m *TrackProducer) Discontinuity() error {
	return m.inner.Discontinuity()
}

// SetEnabled advertises whether this video rendition is being produced, as its catalog
// enabled flag. Disable it when its sender stops for lack of bandwidth and mark a
// Discontinuity; enable it again just before the keyframe that resumes it. An audio
// track refuses.
func (m *TrackProducer) SetEnabled(enabled bool) error {
	return m.inner.SetEnabled(enabled)
}

// Cut draws a group boundary here.
//
// Audio closes a group (one QUIC stream) on its own once it holds about 100 ms, and video at
// its keyframes, so this only closes one early, such as at a segment boundary.
func (m *TrackProducer) Cut() error {
	return m.inner.Cut()
}

// Close releases the producer on the calling goroutine without finishing its track: a
// track nobody wants ends cleanly, and a reader that joined since is served by the next
// request for it while a request handler is live. The producer is unusable afterwards.
func (m *TrackProducer) Close() { m.inner.Destroy() }

// Finish closes the media track.
func (m *TrackProducer) Finish() error {
	return m.inner.Finish()
}

func (m *TrackProducer) producer() ffi.MoqMediaProducer {
	if m == nil {
		return nil
	}
	return ffi.MoqMediaProducerTrack{Producer: m.inner}
}

// ContainerProducer publishes a container, which demuxes and publishes its own
// tracks. Unlike TrackProducer there is no per-frame timestamp: a container
// carries its tracks' timing itself.
type ContainerProducer struct {
	inner *ffi.MoqMediaContainerProducer
}

// Write pushes container bytes; the container recovers its own framing.
func (c *ContainerProducer) Write(payload []byte) error {
	return c.inner.Write(payload)
}

// Cut declares that the next chunk starts a new segment, rolling a group on
// every track. An fMP4 source carrying styp atoms declares its own, so this is
// only needed when it doesn't; MP4, MKV, TS, and FLV ignore it.
func (c *ContainerProducer) Cut() error {
	return c.inner.Cut()
}

// Finish finishes every track this container publishes.
func (c *ContainerProducer) Finish() error {
	return c.inner.Finish()
}

// TrackStreamProducer feeds a raw encoder byte stream; whole frames are emitted
// as they complete.
type TrackStreamProducer struct {
	inner *ffi.MoqMediaTrackStreamProducer
}

// Demand watches whether this track has subscribers.
func (m *TrackStreamProducer) Demand() (*moq.TrackDemand, error) {
	inner, err := m.inner.Demand()
	if err != nil {
		return nil, err
	}
	return bridge.TrackDemand(inner).(*moq.TrackDemand), nil
}

// Write pushes raw stream bytes.
func (m *TrackStreamProducer) Write(payload []byte) error {
	return m.inner.Write(payload)
}

// SetEnabled stops or resumes publishing this rendition, advertised as its catalog
// enabled flag. Disable it when its sender stops for lack of bandwidth: this marks a
// discontinuity and drops everything written until it is enabled again, so the stream
// may keep flowing. Enabled again, it resumes, and advertises itself enabled, at the
// next keyframe in the stream.
func (m *TrackStreamProducer) SetEnabled(enabled bool) error {
	return m.inner.SetEnabled(enabled)
}

// Close releases the producer on the calling goroutine without finishing its track: a
// track nobody wants ends cleanly, and a reader that joined since is served by the next
// request for it while a request handler is live. The producer is unusable afterwards.
func (m *TrackStreamProducer) Close() { m.inner.Destroy() }

// Finish closes the stream.
func (m *TrackStreamProducer) Finish() error {
	return m.inner.Finish()
}

func (m *TrackStreamProducer) producer() ffi.MoqMediaProducer {
	if m == nil {
		return nil
	}
	return ffi.MoqMediaProducerStream{Producer: m.inner}
}

// Read is one encoded frame, a ReadGap, a ReadEnd, or a ReadUnknown, in delivery order.
type Read interface{ read() }

// ReadFrame is an encoded frame and its container metadata.
type ReadFrame struct{ Frame MediaFrame }

// ReadGap is lost media; what follows does not continue it.
type ReadGap struct {
	Timestamp moq.Timestamp
	Duration  time.Duration
}

// ReadEnd is where a stopped encoder's media stops. Following frames before End
// are its remaining media; the first at or past End comes from a fresh encoder.
type ReadEnd struct{ End moq.Timestamp }

// ReadUnknown is a read this version of the package cannot name yet; skip it.
type ReadUnknown struct{}

func (ReadFrame) read()   {}
func (ReadGap) read()     {}
func (ReadEnd) read()     {}
func (ReadUnknown) read() {}

func mediaRead(raw ffi.MoqMediaRead) (Read, error) {
	switch read := raw.(type) {
	case ffi.MoqMediaReadFrame:
		return ReadFrame{Frame: read.Frame}, nil
	case ffi.MoqMediaReadGap:
		return ReadGap{Timestamp: read.Timestamp, Duration: read.Duration}, nil
	case ffi.MoqMediaReadEnd:
		return ReadEnd{End: read.End}, nil
	case ffi.MoqMediaReadUnknown:
		return ReadUnknown{}, nil
	}
	return nil, fmt.Errorf("unknown media read: %T", raw)
}

// TrackConsumer is a stream of encoded frames, gaps, and encoder ends.
type TrackConsumer struct {
	inner *ffi.MoqMediaTrackConsumer
}

// Next returns the next read, or (nil, nil) once the track ends.
func (m *TrackConsumer) Next(ctx context.Context) (Read, error) {
	raw, err := bridge.Call(ctx, nil, m.inner.Next)
	if err != nil || raw == nil {
		return nil, err
	}
	return mediaRead(*raw)
}

// All ranges over reads until the track ends or the loop breaks.
func (m *TrackConsumer) All(ctx context.Context) iter.Seq2[Read, error] {
	return bridge.Seq(ctx, m.inner.Cancel, m.Next)
}

// Cancel stops the stream.
func (m *TrackConsumer) Cancel() {
	m.inner.Cancel()
}

// GroupConsumer is a finite stream of decoded media frames from one group,
// fetched or decoded from a raw group. It ends after the group's last frame.
type GroupConsumer struct {
	inner *ffi.MoqMediaGroupConsumer
}

// Start is this group's start within the track.
func (m *GroupConsumer) Start() uint64 {
	return m.inner.Start()
}

// Next returns the next decoded frame, or (nil, nil) when the group ends.
func (m *GroupConsumer) Next(ctx context.Context) (*MediaFrame, error) {
	return bridge.Call(ctx, nil, m.inner.Next)
}

// All ranges over decoded frames until the group ends or the loop breaks.
func (m *GroupConsumer) All(ctx context.Context) iter.Seq2[*MediaFrame, error] {
	return bridge.Seq(ctx, m.inner.Cancel, m.Next)
}

// Cancel stops the stream.
func (m *GroupConsumer) Cancel() {
	m.inner.Cancel()
}

// CatalogConsumer is a stream of catalog updates.
type CatalogConsumer struct {
	inner *ffi.MoqMediaCatalogConsumer
}

// Next returns the next catalog, or (nil, nil) when the track ends. The catalog takes
// effect at its Timestamp on the broadcast's media timeline: hold one read before the media
// reaches it, and apply one read late, or the first one read, at once.
func (c *CatalogConsumer) Next(ctx context.Context) (*Catalog, error) {
	return bridge.Call(ctx, nil, c.inner.Next)
}

// All ranges over catalog updates until the track ends or the loop breaks.
func (c *CatalogConsumer) All(ctx context.Context) iter.Seq2[*Catalog, error] {
	return bridge.Seq(ctx, c.inner.Cancel, c.Next)
}

// Cancel stops the stream.
func (c *CatalogConsumer) Cancel() {
	c.inner.Cancel()
}

// CatalogSnapshot reads the first catalog snapshot and releases its subscription.
func CatalogSnapshot(ctx context.Context, broadcast *moq.BroadcastConsumer) (*Catalog, error) {
	consumer, err := NewCatalogConsumer(ctx, broadcast, 0)
	if err != nil {
		return nil, err
	}
	defer consumer.Cancel()
	snapshot, err := consumer.Next(ctx)
	if err == nil && snapshot == nil {
		err = ffi.NewMoqErrorClosed()
	}
	return snapshot, err
}
