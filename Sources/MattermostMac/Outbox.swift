import Foundation
import MattermostSwift

/// The server deduplicates pending_post_id for a short time. The post property survives that window.
struct OutgoingPost: Codable, Equatable {
    static let property = "mattermost_mac_client_id"
    let id: String
    let channel: String
    let root: String?
    let body: String
    let files: [Attachment]
    let previousPost: String?
    var key: String { root ?? channel }

    func matches(_ post: MattermostPost, author: String) -> Bool {
        post.channelId == channel && post.userId == author && post.rootId == (root ?? "")
            && (post.props?[Self.property]?.stringValue == id || post.pendingPostId == id)
    }

    func request(server: URL, token: String) throws -> URLRequest {
        var request = URLRequest(url: server.appending(path: "api/v4/posts"))
        request.httpMethod = "POST"
        request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONSerialization.data(withJSONObject: [
            "message": body, "channel_id": channel, "root_id": root ?? "", "file_ids": files.map(\.id),
            "pending_post_id": id, "props": [Self.property: id]
        ])
        return request
    }
}

struct PostSender {
    let server: URL
    let token: String
    let transport: URLSession

    func create(_ item: OutgoingPost) async throws -> MattermostPost {
        let (data, response) = try await transport.data(for: item.request(server: server, token: token))
        guard let http = response as? HTTPURLResponse else { throw MattermostError.invalidHTTPResponse }
        guard (200..<300).contains(http.statusCode) else {
            struct Failure: Decodable { let message: String? }
            let failure = try? JSONDecoder().decode(Failure.self, from: data)
            throw MattermostError.httpStatus(code: http.statusCode, message: failure?.message)
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(MattermostPost.self, from: data)
    }
}

extension Workspace {
    func reconcile(_ item: OutgoingPost) async throws -> Bool {
        var before: String?
        while true {
            try Task.checkCancellation()
            guard active else { throw CancellationError() }
            let page = try await client.posts(channelID: item.channel, perPage: 100, before: before)
            if let post = page.posts.values.first(where: { item.matches($0, author: account.userID) }) {
                try acknowledged(item, post: post)
                return true
            }
            if page.order.contains(where: { $0 == item.previousPost }) || page.order.count < 100 { return false }
            guard let next = page.order.last, next != before else {
                throw ClientError("Could not check the previous send. Refresh the conversation and try again.")
            }
            before = next
        }
    }

    func acknowledged(_ item: OutgoingPost, post: MattermostPost) throws {
        guard active, outbox[item.key]?.id == item.id else { return }
        apply([Message(post)], to: post.channelId)
        // Persist draft/attachment removal first. Recovery can repeat this acknowledgement after a crash.
        if drafts[item.key] == item.body { drafts.removeValue(forKey: item.key) }
        attachments[item.key]?.removeAll { item.files.contains($0) }
        flushSnapshots()
        try store.save(drafts, key: "drafts")
        try store.save(attachments, key: "attachments")
        try record(nil, key: item.key)
    }

    func record(_ item: OutgoingPost?, key: String) throws {
        guard active else { throw CancellationError() }
        var next = outbox
        next[key] = item
        try store.save(next, key: "outbox")
        outbox = next
    }

    func reconcilePending() async {
        for item in Array(outbox.values) where !pending.contains(item.key) {
            guard active, !Task.isCancelled else { return }
            pending.insert(item.key)
            do { _ = try await reconcile(item) }
            catch { if active && !Task.isCancelled { self.error = error.localizedDescription } }
            pending.remove(item.key)
        }
    }

    func send(channel: String, root: String?) async {
        let key = root ?? channel
        let body = drafts[key] ?? ""
        let files = attachments[key] ?? []
        guard active, !pending.contains(key), outbox[key] != nil || !files.isEmpty
                || !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        pending.insert(key)
        defer { pending.remove(key) }
        var creatingID: String?
        do {
            let item: OutgoingPost
            if let existing = outbox[key] {
                if try await reconcile(existing) { return }
                guard drafts[key] ?? "" == existing.body, files == existing.files else {
                    throw ClientError("An earlier send is unconfirmed. Restore its text and attachments to retry it, or discard that send.")
                }
                item = existing
            } else {
                let recent = try await client.posts(channelID: channel, perPage: 1)
                item = OutgoingPost(id: UUID().uuidString.lowercased(), channel: channel, root: root,
                                    body: body, files: files, previousPost: recent.order.first)
                try record(item, key: key)
            }
            guard active else { throw CancellationError() }
            creatingID = item.id
            let result = try await postSender.create(item)
            try acknowledged(item, post: result)
        } catch {
            guard active, !Task.isCancelled else { return }
            // A client error rejects the mutation. Transport errors and 5xx leave its outcome unknown.
            if let creatingID, outbox[key]?.id == creatingID, case let MattermostError.httpStatus(code, _) = error, (400..<500).contains(code), code != 408 && code != 409 {
                do { try record(nil, key: key) } catch { self.error = error.localizedDescription; return }
            }
            handle(error)
        }
    }

    func discardUnconfirmed(key: String) {
        guard !pending.contains(key) else { return }
        do { try record(nil, key: key) } catch { self.error = error.localizedDescription }
    }

    func removeAttachment(key: String, id: String) {
        attachments[key]?.removeAll { $0.id == id }
        save(attachments, "attachments")
    }
}
