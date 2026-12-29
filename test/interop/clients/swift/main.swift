import Foundation
import Moq

struct Failure: Error, CustomStringConvertible {
    let description: String
    init(_ message: String) { description = message }
}

// Harness markers must reach the log before either side blocks on a FIFO.
func report(_ line: String) {
    FileHandle.standardOutput.write(Data((line + "\n").utf8))
}

// A blocking stdin read can prevent a task group from unwinding on failure.
func fail(_ session: Session, _ message: String) async -> Never {
    report(message)
    session.cancel(code: 0)
    try? await session.closed()
    exit(1)
}

struct Options {
    let role: String
    let url: String
    let path: String
    let version: String?
    let timeout: Double
    let grant: Bool
    let ack: String?
    let frames: Int?
    let tones: [Double]
    let audioOut: String
    let audioMs: Int

    init() throws {
        var args = CommandLine.arguments.dropFirst().makeIterator()
        guard let role = args.next(), ["publish", "subscribe"].contains(role) else {
            throw Failure("expected publish or subscribe")
        }
        var values = [String: String]()
        while let key = args.next() {
            switch key {
            case "--grant", "--finish": values[key] = ""
            case "--url", "--broadcast", "--version", "--timeout", "--tone", "--audio-out", "--audio-ms", "--frames", "--finish-ack":
                guard let value = args.next() else { throw Failure("missing value for \(key)") }
                values[key] = value
            default: throw Failure("unknown argument \(key)")
            }
        }
        guard let url = values["--url"], let path = values["--broadcast"],
            let timeout = Double(values["--timeout"] ?? "20"), timeout.isFinite, timeout > 0,
            let count = Int(values["--frames"] ?? "10"), count > 0
        else { throw Failure("expected URL, broadcast, positive timeout and frame count") }
        self.role = role
        self.url = url
        self.path = path
        self.timeout = timeout
        version = values["--version"]
        grant = values["--grant"] != nil
        ack = values["--finish-ack"]
        frames = values["--finish"] == nil ? nil : count
        tones = try (values["--tone"] ?? "").split(separator: ",").map {
            guard let hz = Double($0), hz > 0, hz.isFinite else { throw Failure("invalid tone") }
            return hz
        }
        audioOut = values["--audio-out"] ?? ""
        audioMs = Int(values["--audio-ms"] ?? "") ?? 0
        if role == "publish" {
            guard frames == nil, !tones.isEmpty else { throw Failure("publish needs --tone") }
        } else if ack != nil || (frames == nil && (audioOut.isEmpty || audioMs <= 0)) {
            throw Failure("subscribe needs --audio-out and --audio-ms or --finish")
        }
    }
}

// Pace 20 ms batches of interleaved f32 from sample zero, independent of encoder cost.
func tone(_ audio: Audio.Producer, _ tones: [Double]) async throws {
    let start = ContinuousClock.now
    var sample = 0
    while !Task.isCancelled {
        var pcm = [Float]()
        pcm.reserveCapacity(960 * tones.count)
        for i in sample..<(sample + 960) {
            for hz in tones {
                pcm.append(Float(0.5 * sin(2 * .pi * hz * Double(i) / 48_000)))
            }
        }
        try audio.write(.init(timestamp: .init(value: UInt64(sample), scale: 48_000), data: pcm.withUnsafeBytes { Data($0) }))
        sample += 960
        try await Task.sleep(until: start + .milliseconds(sample / 48), clock: .continuous)
    }
}

func publish(_ session: Session, _ options: Options) async throws {
    let route = try session.publish.route(path: options.path, hidden: true)
    defer { route.cancel() }
    let catalog = try Media.CatalogProducer(broadcast: route.broadcast)
    let video = try Media.TrackStreamProducer.video(
        broadcast: route.broadcast, initData: .init(format: .h264(), data: Data()))
    let audio = try Audio.Producer(
        catalog: catalog,
        input: .init(format: .f32(), sampleRate: 48_000, channels: UInt32(options.tones.count)),
        output: .init(codec: .opus(), frameDuration: 0.0025), track: "tone")
    try route.announce()
    await withThrowingTaskGroup(of: Void.self) { group in
        group.addTask { try await tone(audio, options.tones) }
        group.addTask {
            while true {
                let bytes = FileHandle.standardInput.availableData
                if bytes.isEmpty { return }
                try video.write(bytes)
            }
        }
        do {
            try await group.next()
        } catch {
            await fail(session, "publisher: \(error)")
        }
        group.cancelAll()
    }
    try audio.finish()
    try video.finish()
    try catalog.finish()
    guard let ack = options.ack else {
        try route.broadcast.close()
        return
    }
    report("finish ready linger_us=10000000")
    try await Task.sleep(for: .seconds(10))
    try route.broadcast.close()

    let health = try session.publish.route(path: options.path + ".health", hidden: true)
    defer { health.cancel() }
    let live = try health.broadcast.publishTrack(name: "live")
    try live.appendGroup(Data("session-alive".utf8), timestamp: .unscaled(0)).finish(at: 1)
    try live.finish()
    try health.announce()
    let fifo = try FileHandle(forReadingFrom: URL(fileURLWithPath: ack))
    defer { try? fifo.close() }
    guard fifo.availableData == Data("complete\n".utf8), session.state().connects == 1 else {
        throw Failure("missing completion acknowledgement or publisher reconnected")
    }
    report("finish acknowledged")
}

func decode(_ broadcast: BroadcastConsumer, _ id: String, _ audio: Media.Audio, _ options: Options) async throws {
    let output = Audio.DecoderOutput(format: .f32(), delay: .init(min: 5, max: 5))
    let reader = try await Audio.Consumer.subscribe(
        broadcast: broadcast, config: .init(id: id, rendition: audio, output: output))
    defer { reader.cancel() }
    guard let codec = audio.codec.split(separator: ".").first else { throw Failure("missing codec") }
    let base = options.audioOut + "." + codec
    var log = "\(audio.sampleRate) \(audio.channelCount)\n"
    var pcm = Data()
    let stride = 4 * Int(audio.channelCount)
    while pcm.count / stride * 1000 < options.audioMs * Int(audio.sampleRate) {
        guard case .frame(let frame) = try await reader.next() else { throw Failure("audio gap or early end") }
        let (seconds, attoseconds) = try frame.timestamp.duration.components
        log += "\(seconds * 1_000_000 + attoseconds / 1_000_000_000_000) \(frame.data.count / stride)\n"
        pcm.append(frame.data)
    }
    try Data(log.utf8).write(to: URL(fileURLWithPath: base + ".txt"), options: .withoutOverwriting)
    try pcm.write(to: URL(fileURLWithPath: base + ".pcm"), options: .withoutOverwriting)
}

func subscribe(_ session: Session, _ options: Options) async throws {
    let origin = session.consume
    let announcements = options.frames == nil ? nil : try origin.announced(prefix: options.path)
    defer { announcements?.cancel() }
    let following = try origin.follow(path: options.path)
    defer { following.cancel() }
    guard let broadcast = try await following.available() else { throw Failure("offline") }
    let catalogs = try await Media.CatalogConsumer.subscribe(broadcast: broadcast)
    defer { catalogs.cancel() }
    // A lazy publisher can add the renditions in different snapshots.
    while true {
        guard let catalog = try await catalogs.next() else { throw Failure("catalog ended before media") }
        guard let (id, video) = catalog.video.first, options.frames != nil || !catalog.audio.isEmpty else { continue }
        try await withThrowingTaskGroup(of: Void.self) { group in
            if options.frames == nil {
                for (key, audio) in catalog.audio {
                    group.addTask { try await decode(broadcast, key, audio, options) }
                }
            }
            let config = Media.TrackConfig(
                rendition: .video(id: id, config: video), subscription: .init(delay: .init(min: nil, max: 5)))
            let media = try await Media.TrackConsumer.subscribe(broadcast: broadcast, config: config)
            defer { media.cancel() }
            var count = 0
            while let item = try await media.next() {
                if case .gap = item { throw Failure("video gap") }
                guard case .frame(let frame) = item, !frame.payload.isEmpty else { continue }
                count += 1
                guard let frames = options.frames else { break }
                if count > frames { throw Failure("extra video frame") }
            }
            guard count == (options.frames ?? 1) else { throw Failure("received \(count) video frames") }
            try await group.waitForAll()
        }
        break
    }
    guard let frames = options.frames, let announcements else { return }
    while try await catalogs.next() != nil {}  // Require natural EOF.
    var present = false
    events: while true {
        guard let event = try await announcements.next() else { throw Failure("missing withdrawal") }
        switch event {
        case .present(let a) where a.prefix == options.path: present = true
        case .absent(let a) where a.prefix == options.path:
            guard present else { throw Failure("missing announcement") }
            break events
        default: continue
        }
    }
    let health = try origin.follow(path: options.path + ".health")
    guard let source = try await health.available() else { throw Failure("health offline") }
    let live = try await source.subscribeTrack(name: "live")
    var seen = false
    for try await group in live {
        for try await frame in group {
            guard !seen, frame.payload == Data("session-alive".utf8) else { throw Failure("bad health frame") }
            seen = true
        }
    }
    guard seen, session.state().connects == 1 else { throw Failure("missing health or subscriber reconnected") }
    report("finish clean frames=\(frames) catalog=eof announce=end health=ok")
}

func run(_ options: Options) async throws {
    try logLevel("warn")
    let finish = options.frames != nil || options.ack != nil
    let client = try Client(
        versions: options.version.map { [$0] } ?? [], timeout: options.timeout, tls: .init(trust: .insecure),
        websocket: finish ? .disabled : .enabled(delay: nil))
    let session = try await client.connect(to: options.url)
    defer { session.cancel(code: 0) }

    // UniFFI waits and the stdin barrier don't all respond to Task cancellation.
    // Close the session explicitly before a subscriber times out.
    func deadline() -> Task<Void, Error> {
        Task {
            try await Task.sleep(for: .seconds(options.timeout))
            await fail(session, "timed out")
        }
    }
    let setup = deadline()
    defer { setup.cancel() }
    if options.grant {
        let grants = session.grants()
        defer { grants.cancel() }
        var current = grants.grant()
        while current == nil { current = try await grants.changed() }
        guard let grant = current else { throw Failure("missing grant") }
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        let publish = String(decoding: try encoder.encode(grant.publish), as: UTF8.self)
        let subscribe = String(decoding: try encoder.encode(grant.subscribe), as: UTF8.self)
        report("auth granted publish=\(publish) subscribe=\(subscribe)")
    }
    if options.role == "publish" {
        setup.cancel()
        try await publish(session, options)
    } else {
        if options.frames != nil {
            report("finish reader ready")
            guard readLine() == "read" else { throw Failure("expected read command") }
        }
        setup.cancel()
        let read = deadline()
        defer { read.cancel() }
        try await subscribe(session, options)
    }
    // A process exit immediately after cancellation can strand the relay until idle timeout.
    session.shutdown()
    try await session.closed()
}

do {
    try await run(Options())
} catch {
    report("interop: \(error)")
    exit(1)
}
