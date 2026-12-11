import Foundation
import MattermostSwift

struct Message: Codable, Identifiable, Equatable {
    let id: String
    let channel: String
    let user: String
    let root: String
    let created: Int64
    let updated: Int64
    private(set) var deleted: Bool
    let pinned: Bool?
    let edited: Bool
    private(set) var body: String
    private(set) var files: [String]
    let replies: Int64
    private(set) var reactions: [String: Int]

    init(_ post: MattermostPost) {
        id = post.id
        channel = post.channelId
        user = post.userId
        root = post.rootId
        created = post.createAt
        updated = post.cacheTimestamp
        pinned = post.isPinned
        deleted = post.isDeleted
        edited = post.isEdited
        body = deleted ? "" : post.message
        files = deleted ? [] : post.fileIds ?? []
        replies = post.replyCount
        var counts = [String: Int]()
        if case let .array(items) = post.metadata?["reactions"] {
            for item in items {
                if case let .object(fields) = item, let name = fields["emoji_name"]?.stringValue {
                    counts[name, default: 0] += 1
                }
            }
        }
        reactions = counts
    }

    func tombstone() -> Message {
        var copy = self
        copy.deleted = true
        copy.body = ""
        copy.files = []
        copy.reactions = [:]
        return copy
    }

    var threadID: String { root.isEmpty ? id : root }
    var date: Date { Date(timeIntervalSince1970: Double(created) / 1000) }

    /// Tombstones prevent an overlapping history request from resurrecting deleted posts.
    static func merge(_ current: [Message], _ incoming: [Message]) -> [Message] {
        var indexed = Dictionary(uniqueKeysWithValues: current.map { ($0.id, $0) })
        for message in incoming {
            if let old = indexed[message.id], old.deleted || (!message.deleted && old.updated > message.updated) { continue }
            indexed[message.id] = message
        }
        return indexed.values.sorted { ($0.created, $0.id) < ($1.created, $1.id) }
    }
}

final class HistorySnapshot {
    let messages: [Message]
    init(_ messages: [Message]) { self.messages = messages }
}

struct LocalStore: Sendable {
    let directory: URL

    init(account: Account, root: URL? = nil) {
        let base = root ?? URL.applicationSupportDirectory.appending(path: "MattermostMac/Accounts")
        directory = base.appending(path: account.scope, directoryHint: .isDirectory)
    }

    private func file(_ key: String) -> URL {
        let encoded = Data(key.utf8).base64EncodedString().replacingOccurrences(of: "/", with: "_")
        return directory.appending(path: encoded + ".json")
    }

    func load<T: Decodable>(_ type: T.Type, key: String) -> T? {
        guard let data = try? Data(contentsOf: file(key)) else { return nil }
        return try? JSONDecoder().decode(type, from: data)
    }

    func save<T: Encodable>(_ value: T, key: String) throws {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        let data = try JSONEncoder().encode(value)
        try data.write(to: file(key), options: .atomic)
    }

    func remove(_ key: String) throws {
        let url = file(key)
        if FileManager.default.fileExists(atPath: url.path) { try FileManager.default.removeItem(at: url) }
    }

    func erase() throws {
        if FileManager.default.fileExists(atPath: directory.path) {
            try FileManager.default.removeItem(at: directory)
        }
    }
}
