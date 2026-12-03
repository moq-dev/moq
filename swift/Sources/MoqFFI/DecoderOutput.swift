// UniFFI skips Swift conformance synthesis for records containing objects.
extension MoqVideoDecoderOutput: Hashable {
    public static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.resize == rhs.resize
            && lhs.delay == rhs.delay
            && lhs.surface == rhs.surface
            && lhs.start == rhs.start
            && lhs.backend == rhs.backend
    }

    public func hash(into hasher: inout Hasher) {
        hasher.combine(resize)
        hasher.combine(delay)
        hasher.combine(surface)
        hasher.combine(start)
        hasher.combine(backend)
    }
}
