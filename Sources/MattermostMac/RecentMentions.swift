import MattermostSwift
import SwiftUI

struct RecentMentionProfile: Decodable {
    let username: String
    let firstName: String?
    let notifyProps: [String: String]?

    var terms: String {
        var keys = (notifyProps?["mention_keys"] ?? "").split(separator: ",").map {
            $0.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if notifyProps?["first_name"] == "true", let firstName {
            keys.append(firstName)
        }
        let usernameKey = "@" + username
        if !keys.contains(usernameKey) { keys.append(usernameKey) }
        let broadcasts = ["@all", "@channel", "@here"]
        return keys.filter { !broadcasts.contains($0.lowercased()) }
            .joined(separator: " ").split(separator: " ")
            .filter { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
            .map { "\"\($0)\"" }.joined(separator: " ")
    }
}

extension PostSender {
    func recentMentionTerms() async throws -> String {
        let request = URLRequest(url: server.appending(path: "api/v4/users/me"))
        let profile: RecentMentionProfile = try await mentionResponse(for: request)
        return profile.terms
    }

    func recentMentions(terms: String, page: Int, perPage: Int) async throws -> MattermostPostSearchResults {
        struct Query: Encodable {
            let terms: String
            let page: Int
            let perPage: Int
            let isOrSearch = true
            let includeDeletedChannels = true
        }
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        var request = URLRequest(url: server.appending(path: "api/v4/posts/search"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try encoder.encode(Query(terms: terms, page: page, perPage: perPage))
        return try await mentionResponse(for: request)
    }

    private func mentionResponse<Value: Decodable>(for request: URLRequest) async throws -> Value {
        var request = request
        request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        let (data, response) = try await transport.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw MattermostError.invalidHTTPResponse }
        guard (200..<300).contains(http.statusCode) else {
            throw MattermostError.httpStatus(code: http.statusCode, message: nil)
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Value.self, from: data)
    }
}

enum RecentMentionChannel: Equatable {
    case active(Room)
    case archived(Room)
    case inaccessible

    var room: Room? {
        switch self {
        case .active(let room), .archived(let room): room
        case .inaccessible: nil
        }
    }
}

extension MattermostClient {
    func recentMentionChannel(_ id: String) async throws -> RecentMentionChannel {
        do {
            let channel = try await channel(id: id)
            let room = Room(channel)
            // Channel metadata can be available to administrators without a matching membership.
            _ = try await channelMember(channelID: id)
            return channel.isDeleted ? .archived(room) : .active(room)
        } catch MattermostError.httpStatus(code: let code, message: _) where code == 403 || code == 404 {
            return .inaccessible
        }
    }
}

struct RecentMentionsButton: View {
    @ObservedObject var workspace: Workspace
    @State private var showing = false

    var body: some View {
        Button { showing = true } label: {
            Label("Recent Mentions", systemImage: "at")
                .frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
        }
        .buttonStyle(.plain).padding(.horizontal, 14).padding(.vertical, 5)
        .sheet(isPresented: $showing) { RecentMentionsPanel(workspace: workspace) }
    }
}

private struct RecentMentionsPanel: View {
    @ObservedObject var workspace: Workspace
    @Environment(\.dismiss) private var dismiss
    @State private var terms: String?
    @State private var rows: [Message] = []
    @State private var channelAccess: [String: RecentMentionChannel] = [:]
    @State private var visibleCount = 40
    @State private var nextPage = 0
    @State private var hasMore = false
    @State private var loading = true
    @State private var loadFailed = false
    @State private var attempt = 0
    @State private var opening: Message?
    @State private var openFailed = false
    private let pageSize = 20

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Recent Mentions").font(.title2.weight(.semibold))
                Spacer()
                Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            let visible = rows.filter { post in
                if case .archived = channelAccess[post.channel] { return true }
                return !workspace.revoked.contains(post.channel) && channelAccess[post.channel] != .inaccessible
            }
            if !visible.isEmpty {
                List(visible.prefix(visibleCount)) { post in
                    if case .archived = channelAccess[post.channel] {
                        mentionRow(post)
                    } else {
                        Button {
                            openFailed = false
                            opening = post
                        } label: { mentionRow(post) }
                        .buttonStyle(.plain).disabled(opening != nil).help("Open original message")
                    }
                }
            } else if !loading, !loadFailed {
                ContentUnavailableView("No recent mentions", systemImage: "at")
            }
            if loading { ProgressView("Loading mentions…").controlSize(.small) }
            if openFailed { Text("Couldn’t open the message.").foregroundStyle(.secondary) }
            if loadFailed {
                Text("Couldn’t load recent mentions.").foregroundStyle(.secondary)
                Button("Retry", action: loadAgain)
            } else if !loading, visible.count > visibleCount {
                Button("Load More") { visibleCount += 40 }
            } else if hasMore, !loading {
                Button("Load More", action: loadAgain)
            }
            Spacer(minLength: 0)
        }
        .padding(20).frame(minWidth: 430, idealWidth: 520, minHeight: 320, idealHeight: 420)
        .task(id: attempt) { await loadPage() }
        .task(id: opening?.id) {
            guard let opening else { return }
            let opened = await workspace.openPost(opening.id)
            guard !Task.isCancelled else { return }
            if opened { dismiss() }
            else { openFailed = true; self.opening = nil }
        }
    }

    private func mentionRow(_ post: Message) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(workspace.names[post.user] ?? "Message").fontWeight(.semibold)
                if let room = workspace.rooms.first(where: { $0.id == post.channel }) ?? channelAccess[post.channel]?.room {
                    Text(workspace.title(room)).lineLimit(1)
                }
                Spacer()
                Text(post.date, format: .dateTime.month().day().hour().minute())
            }.font(.caption)
            Text(post.body.isEmpty ? "Attachment" : post.body).lineLimit(3)
            if case .archived = channelAccess[post.channel] {
                Text("Archived channel · Preview only").font(.caption).foregroundStyle(.secondary)
            }
        }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
    }

    private func loadAgain() {
        loading = true
        loadFailed = false
        attempt += 1
    }

    private func loadPage() async {
        guard workspace.active, !Task.isCancelled else { return }
        do {
            let query: String
            if let terms { query = terms }
            else { query = try await workspace.postSender.recentMentionTerms() }
            try Task.checkCancellation()
            guard !query.isEmpty else { loading = false; return }
            let result = try await workspace.postSender.recentMentions(terms: query, page: nextPage, perPage: pageSize)
            guard workspace.active, !Task.isCancelled else { return }
            let existing = Set(rows.map(\.id))
            let posts = result.orderedPosts.map(Message.init).filter { !$0.deleted && !existing.contains($0.id) }
            let unknownChannels = Set(posts.map(\.channel)).subtracting(workspace.rooms.map(\.id))
            let client = workspace.client
            let checked = try await withThrowingTaskGroup(of: (String, RecentMentionChannel).self) { group in
                for id in unknownChannels {
                    group.addTask { (id, try await client.recentMentionChannel(id)) }
                }
                var checked: [String: RecentMentionChannel] = [:]
                for try await (id, access) in group { checked[id] = access }
                return checked
            }
            guard workspace.active, !Task.isCancelled else { return }
            terms = query
            channelAccess.merge(checked) { _, current in current }
            if nextPage > 0 { visibleCount = rows.count + 40 }
            let accessible = posts.filter { channelAccess[$0.channel] != .inaccessible }
            rows.append(contentsOf: accessible)
            // PostgreSQL may return up to 100 rows even when requesting 20.
            hasMore = (result.order.count >= pageSize && !posts.isEmpty) ||
                !(result.nextPostId ?? "").isEmpty
            nextPage += 1
            loading = false
            await workspace.resolve(accessible.map(\.user))
        } catch {
            guard workspace.active, !Task.isCancelled else { return }
            if case MattermostError.httpStatus(code: 401, message: _) = error { workspace.handle(error) }
            loadFailed = true
            loading = false
        }
    }
}
