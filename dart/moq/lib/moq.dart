/// Idiomatic Dart and Flutter client for Media over QUIC.
///
/// Codecs live in `package:moq/audio.dart` and `package:moq/video.dart`,
/// catalogs and containers in `package:moq/media.dart`, and JSON tracks in
/// `package:moq/json.dart`.
library;

// Only what this package's API needs and has no alias for: the error and its
// variants, the types whose unprefixed name collides (see aliases.dart), the
// generated records reads return behind the constructor-adding extension
// types, rate target variants, and the cancellable future every native call
// returns.
export 'package:moq_ffi/moq_ffi.dart'
    show
        MoqException,
        AlreadyCommittedMoqException,
        AlreadyRespondedMoqException,
        AudioMoqException,
        BindMoqException,
        BusyMoqException,
        CancelledMoqException,
        ClosedMoqException,
        CodecMoqException,
        ConfigMoqException,
        ConnectMoqException,
        DroppedMoqException,
        ExpiredMoqException,
        ForbiddenMoqException,
        InternalMoqException,
        InvalidIdentityMoqException,
        InvalidPrefixMoqException,
        JsonMoqException,
        JsonTrackMoqException,
        LogLevelMoqException,
        LogMoqException,
        MediaMoqException,
        MuxMoqException,
        NotFoundMoqException,
        OutOfRangeMoqException,
        ProtocolMoqException,
        RefusedMoqException,
        TaskMoqException,
        TimeOverflowMoqException,
        TransportMoqException,
        UnauthorizedMoqException,
        UnresolvableBroadcastMoqException,
        UnsupportedCatalogMoqException,
        UnsupportedConfigMoqException,
        UnsupportedMoqException,
        UrlMoqException,
        VideoMoqException,
        DisabledMoqRateTarget,
        EnabledMoqRateTarget,
        MoqDelay,
        MoqRoute,
        MoqServer,
        MoqSubscription,
        MoqTimestamp,
        MoqTrackInfo,
        MoqTrackRefresh,
        UniffiCancelledException,
        UniffiRustFuture;

export 'src/aliases.dart';
export 'src/client.dart';
export 'src/errors.dart';
export 'src/server.dart';
export 'src/timestamp.dart';
