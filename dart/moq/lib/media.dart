/// Catalogs, media imports, and container consumers.
library;

import 'package:moq_ffi/moq_ffi.dart';

// The variants of [Producer] and [Container], which have no aliases.
export 'package:moq_ffi/moq_ffi.dart'
    show
        CmafMoqContainer,
        CtsMoqContainer,
        LegacyMoqContainer,
        LocMoqContainer,
        RawMoqContainer,
        StreamMoqMediaProducer,
        TrackMoqMediaProducer,
        UnknownMoqContainer;

/// The write side of a media track; discontinuity() marks a break between pre-framed payloads.
typedef TrackProducer = MoqMediaTrackProducer;

/// The write side of a media track fed a raw byte stream, with frame boundaries inferred.
typedef TrackStreamProducer = MoqMediaTrackStreamProducer;

/// A single-track producer of either kind, such as a video rendition's `lower`.
typedef Producer = MoqMediaProducer;

/// The write side of a container, which publishes each track it describes.
typedef ContainerProducer = MoqMediaContainerProducer;

/// The read side of a media track: yields frames with codec metadata in decode order.
typedef TrackConsumer = MoqMediaTrackConsumer;

/// A finite fetched media group: yields container-decoded frames until the group ends.
typedef GroupConsumer = MoqMediaGroupConsumer;

/// The read side of a broadcast's catalog: yields updates as the set of tracks changes.
typedef CatalogConsumer = MoqMediaCatalogConsumer;

/// A broadcast's catalog: its tracks and their properties, plus any application sections.
typedef Catalog = MoqCatalog;

/// A media frame whose keyframe flag marks group starts or video keyframes; audio flags only group starts.
typedef MediaFrame = MoqMediaFrame;

/// One encoded frame, a gap, an encoder end, or an unknown read.
typedef Read = MoqMediaRead;

/// An encoded frame and its container metadata.
typedef ReadFrame = FrameMoqMediaRead;

/// Lost media; what follows does not continue it.
typedef ReadGap = GapMoqMediaRead;

/// Where a stopped encoder's media stops.
typedef ReadEnd = EndMoqMediaRead;

/// A read kind this version cannot name yet, carrying no media: read past it.
typedef ReadUnknown = UnknownMoqMediaRead;

/// The catalog description of a video track, including whether it is enabled (a disabled one has no frames coming).
typedef Video = MoqVideo;

/// Caller-provided catalog fields for a video track.
typedef VideoHint = MoqVideoHint;

/// A video codec, optional init bytes, a label, and catalog hints.
typedef VideoInit = MoqVideoInit;

/// Catalog properties shared by every video rendition; absent fields clear those properties.
typedef VideoProperties = MoqVideoProperties;

/// A single video codec an importer can parse.
typedef VideoFormat = MoqVideoFormat;

/// The catalog description of an audio track: codec, sample rate, channels, whether it is enabled, and container.
typedef Audio = MoqAudio;

/// An audio codec, its required init bytes, and an optional label.
typedef AudioInit = MoqAudioInit;

/// A single audio codec an importer can parse.
typedef AudioFormat = MoqAudioFormat;

/// A container that publishes its own tracks.
typedef ContainerFormat = MoqContainerFormat;

/// A shared source timestamp offset that does not keep its broadcast open.
typedef Timebase = MoqMediaTimebase;

/// A container format, its leading bytes, and an optional shared source timebase.
typedef ContainerInit = MoqContainerInit;

/// A width and height pair, in pixels.
typedef Dimensions = MoqDimensions;

/// Where an audio or video decoder starts on a track that already holds groups: `latest` for a live player.
typedef DecodeStart = MoqDecodeStart;

/// A weak catalog handle that closes with its broadcast.
typedef CatalogProducer = MoqMediaCatalogProducer;

/// A named or requested track target for an importer.
typedef Target = MoqMediaTarget;

/// A new track with a chosen or format-derived name.
typedef Named = NamedMoqMediaTarget;

/// A subscriber-requested track.
typedef Requested = RequestedMoqMediaTarget;

/// A catalog rendition: its ID (catalog key) and its video or audio config.
typedef Rendition = MoqRendition;

/// A catalog video rendition.
typedef VideoRendition = VideoMoqRendition;

/// A catalog audio rendition.
typedef AudioRendition = AudioMoqRendition;

/// A catalog rendition and live delivery options.
typedef TrackConfig = MoqMediaTrackConfig;

/// A catalog rendition's group start and fetch delivery options.
typedef GroupConfig = MoqMediaGroupConfig;

/// The packaging advertised for a media track.
typedef Container = MoqContainer;
