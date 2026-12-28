# moq

Python bindings for [Media over QUIC](https://moq.dev): real-time pub/sub with
built-in caching, fan-out, and prioritization over QUIC. This is the API
reference for the ergonomic `moq` wrapper (installed as
[`moq-rs`](https://pypi.org/project/moq-rs/)).

```bash
pip install moq-rs
```

```python
import asyncio
import moq


async def main():
    async with moq.Client("https://cdn.moq.dev/anon") as client:
        async for event in client.announced():
            if isinstance(event, moq.AnnounceEventPresent):
                broadcast = await client.request(event.announce.prefix)
                print(await moq.media.catalog(broadcast))


asyncio.run(main())
```

## Connecting

```{eval-rst}
.. currentmodule:: moq

.. autosummary::
   :toctree: api
   :nosignatures:

   Client
   connect
   ClientTls
   QuicConfig
   WebSocketConfig
   Backoff
   ReconnectMode
   Handover
   Redirect
   Restart
   Server
   Session
   Request
   Transport
   GrantConsumer
   Tokens
   TokenWatch
   TokenStatus
   TokenVerdict
   Grant
```

## Publishing

```{eval-rst}
.. currentmodule:: moq

.. autosummary::
   :toctree: api
   :nosignatures:

   BroadcastProducer
   BroadcastRequests
   BroadcastRequest
   TrackProducer
   DatagramProducer
   DatagramRequests
   DatagramRequest
   TrackDemand
   TrackRequests
   TrackRequest
   GroupProducer
   Fill
```

## Subscribing

```{eval-rst}
.. currentmodule:: moq

.. autosummary::
   :toctree: api
   :nosignatures:

   BroadcastConsumer
   TrackConsumer
   DatagramConsumer
   GroupConsumer
   MetaConsumer
   MetaGroup
```

## Bandwidth

A session's estimates, split among what shares the connection: an `Allocator`
divides the send estimate among tracks, which a `RateControl` turns into each sender's
`RateTarget`, and `Viewers` divides the receive estimate among watched broadcasts,
whose ceilings summed ask the peer to probe for more.

```{eval-rst}
.. currentmodule:: moq

.. autosummary::
   :toctree: api
   :nosignatures:

   Allocator
   Reservation
   RateControl
   RateTarget
   BandwidthConsumer
   Viewers
   Viewer
```

## Native codecs

```{eval-rst}
.. currentmodule:: moq.audio

.. autosummary::
   :toctree: api
   :nosignatures:

   Producer
   Encoder
   Consumer
   Codec
   EncoderInput
   SampleFormat
```

```{eval-rst}
.. currentmodule:: moq.video

.. autosummary::
   :toctree: api
   :nosignatures:

   Producer
   Encoder
   Consumer
   DecodedFrame
   Codec
   PixelFormat
   FrameRate
   EncoderInput
   EncoderOutput
   Backend
   Surface
```

## Media

`moq.media` owns catalogs, encoded-media importers, and container consumers.
Every importer takes a broadcast; single-track imports choose a `Named` or `Requested` target.

```{eval-rst}
.. currentmodule:: moq.media

.. autosummary::
   :toctree: api
   :nosignatures:

   CatalogProducer
   CatalogConsumer
   TrackProducer
   TrackStreamProducer
   ContainerProducer
   ContainerInit
   VideoInit
   Timebase
   TrackConsumer
   GroupConsumer
   Named
   Requested
   MediaFrame
   catalog
```

## JSON tracks

`moq.json` mirrors the `moq-json` crate: each type wraps a track from the
broadcast, and producers advertise it in the catalog.

```{eval-rst}
.. currentmodule:: moq.json

.. autosummary::
   :toctree: api
   :nosignatures:

   SnapshotProducer
   StreamProducer
   SnapshotConsumer
   StreamConsumer
   Timed
```

## Origin and announcements

```{eval-rst}
.. currentmodule:: moq

.. autosummary::
   :toctree: api
   :nosignatures:

   OriginProducer
   OriginConsumer
   Route
   Claim
   AnnounceConsumer
   Following
   Announce
   AnnounceEvent
   AnnounceEventPresent
   AnnounceEventAbsent
   AnnounceEventUnknown
```

## Data types

These records, enums, and objects are re-exported from the native `moq_ffi` bindings; the
wrapper groups them under `moq` and `moq.media`, with owned duration and timestamp records at the boundary. Their fields are defined on the
Rust side ([`moq-ffi`](https://crates.io/crates/moq-ffi)).

```{eval-rst}
.. currentmodule:: moq

.. autosummary::
   :toctree: api
   :nosignatures:

   media.Catalog
   media.Container
   Timestamp
   Frame
   media.MediaFrame
   Datagram
   media.Video
   media.VideoHint
   media.VideoProperties
   media.Dimensions
   media.Audio
   media.AudioFormat
   Subscription
   TrackInfo
   TrackRefresh
   FetchGroupOptions
   RouteInfo
   Identity
   StableIdentity
   ConnectionStats
```

## Helpers

```{eval-rst}
.. currentmodule:: moq

.. autosummary::
   :toctree: api
   :nosignatures:

   Error
   is_auth
   is_shutdown
   protocol_error
   retry
   Retry
   log_level
```

```{toctree}
:hidden:
:maxdepth: 2

self
```
