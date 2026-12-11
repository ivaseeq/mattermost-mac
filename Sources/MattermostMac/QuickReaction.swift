struct QuickReaction: Identifiable {
    let id: String
    let symbol: String
    let label: String

    static let common = [
        Self(id: "+1", symbol: "👍", label: "thumbs up"),
        Self(id: "heart", symbol: "❤️", label: "heart"),
        Self(id: "eyes", symbol: "👀", label: "eyes"),
        Self(id: "tada", symbol: "🎉", label: "celebration"),
        Self(id: "white_check_mark", symbol: "✅", label: "check mark")
    ]

    static func display(_ name: String) -> String {
        common.first { $0.id == name }?.symbol ?? ":\(name):"
    }
}
