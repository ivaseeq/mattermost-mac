import AppKit
import MattermostSwift
import SwiftUI
import UserNotifications

@MainActor
final class Workspace: ObservableObject {
    let account: Account
    let client: MattermostClient
    let store: LocalStore
    let transport: URLSession
    @Published var teams: [Team] = []
    @Published var teamID = ""
    @Published var rooms: [Room] = []
    @Published var channelID: String?
    @Published var messages: [Message] = []
    @Published var threadID: String?
    @Published var thread: [Message] = []
    @Published var names: [String: String] = [:]
    @Published var unread: [String: Int] = [:]
    @Published var connection = "Connecting"
    @Published var error: String?
    @Published var note: String?
    @Published var loading = false
    @Published var hasEarlier = true
    @Published var fetchingEarlier = false
    @Published var drafts: [String: String] = [:]
    @Published var attachments: [String: [Attachment]] = [:]
    @Published var pending = Set<String>()
    @Published var highlightedID: String?
    @Published var atBottom = false
    private var generation = UUID()
    private var liveTask: Task<Void, Never>?
    private var receiptTask: Task<Void, Never>?
    private var active = true
    var room: Room? { rooms.first { $0.id == channelID } }
    var visibleRooms: [Room] { rooms.filter { $0.team == teamID || $0.direct } }

    init(account: Account, client: MattermostClient, transport: URLSession, storageRoot: URL? = nil) {
        self.account = account
        self.client = client
        self.transport = transport
        store = LocalStore(account: account, root: storageRoot)
        teams = store.load([Team].self, key: "teams") ?? []
        rooms = store.load([Room].self, key: "rooms") ?? []
        names = store.load([String: String].self, key: "names") ?? [:]
        drafts = store.load([String: String].self, key: "drafts") ?? [:]
        teamID = store.load(String.self, key: "team") ?? teams.first?.id ?? ""
        channelID = store.load(String.self, key: "channel")
        if let channelID { messages = cached(channelID) }
    }

    func save<T: Encodable>(_ value: T, _ key: String) {
        guard active else { return }
        do { try store.save(value, key: key) } catch { self.error = error.localizedDescription }
    }

    func start() async {
        guard liveTask == nil else { return }
        liveTask = Task { [weak self] in await self?.listen() }
        await reloadDirectory()
        if let channel = channelID ?? visibleRooms.first?.id { await select(channel) }
    }

    func stop() {
        active = false
        liveTask?.cancel()
        receiptTask?.cancel()
        transport.invalidateAndCancel()
    }

    func reloadDirectory() async {
        do {
            async let teamList = client.teams()
            async let roomList = client.joinedChannelsAcrossTeams()
            let (teamResult, roomResult) = try await (teamList, roomList)
            guard active else { return }
            teams = teamResult.map(Team.init)
            rooms = roomResult.filter { !$0.isDeleted }.map(Room.init)
            if !teams.contains(where: { $0.id == teamID }) { teamID = teams.first?.id ?? "" }
            if let id = channelID, !visibleRooms.contains(where: { $0.id == id }) {
                channelID = nil
                messages = []
                closeThread()
            }
            save(teams, "teams")
            save(rooms, "rooms")
            let ids = rooms.filter { $0.type == "D" }.flatMap { $0.name.components(separatedBy: "__") }
            await resolve(ids)
            await refreshUnread()
        } catch { if active { self.error = error.localizedDescription } }
    }

    func title(_ room: Room) -> String {
        if room.type == "D", let peer = room.name.components(separatedBy: "__").first(where: { $0 != account.userID }) {
            return names[peer].map { "@" + $0 } ?? (room.title.isEmpty ? "Direct message" : room.title)
        }
        return room.title.isEmpty ? room.name : room.title
    }

    func resolve(_ ids: [String]) async {
        let missing = Array(Set(ids.filter { !$0.isEmpty && names[$0] == nil }))
        for offset in stride(from: 0, to: missing.count, by: 100) {
            let batch = Array(missing[offset..<min(offset + 100, missing.count)])
            guard let users = try? await client.users(ids: batch), active else { return }
            for user in users { names[user.id] = user.username }
        }
        if !missing.isEmpty { save(names, "names") }
    }

    func refreshUnread() async {
        let ids = visibleRooms.map(\.id)
        // Bound concurrent reads even in workspaces with hundreds of channels.
        for start in stride(from: 0, to: ids.count, by: 8) {
            guard active, !Task.isCancelled else { return }
            let batch = ids[start..<min(start + 8, ids.count)]
            await withTaskGroup(of: MattermostChannelUnread?.self) { group in
                for id in batch { group.addTask { [client] in try? await client.channelUnread(channelID: id) } }
                for await value in group {
                    if let value { unread[value.channelId] = max(value.msgCount, value.mentionCount) }
                }
            }
        }
    }

    func selectTeam(_ id: String) async {
        teamID = id
        save(id, "team")
        if let first = visibleRooms.first { await select(first.id) }
        else { channelID = nil; messages = []; closeThread() }
        await refreshUnread()
    }

    func cached(_ id: String) -> [Message] { store.load([Message].self, key: "messages." + id) ?? [] }

    func select(_ id: String) async {
        let token = UUID()
        generation = token
        let changed = channelID != id
        channelID = id
        if changed { closeThread(); highlightedID = nil; atBottom = false }
        messages = cached(id)
        save(id, "channel")
        hasEarlier = true
        fetchingEarlier = false
        loading = true
        defer { if generation == token { loading = false; scheduleReceipt() } }
        do {
            let fresh = try await client.posts(channelID: id, perPage: 60)
            guard active, generation == token else { return }
            apply(fresh.posts.values.map(Message.init), to: id)
            hasEarlier = fresh.order.count >= 60 || messages.count > fresh.order.count
            await resolve(fresh.posts.values.map(\.userId))
        } catch { if generation == token { self.error = error.localizedDescription } }
    }

    func apply(_ incoming: [Message], to id: String) {
        guard active, !incoming.isEmpty else { return }
        let merged = Message.merge(channelID == id ? messages : cached(id), incoming)
        if channelID == id {
            messages = merged
            if let root = threadID {
                thread = Message.merge(thread, incoming.filter { $0.threadID == root })
            }
        }
        save(Array(merged.suffix(240)), "messages." + id)
    }

    func earlier() async {
        guard let id = channelID, let first = messages.first, hasEarlier, !fetchingEarlier else { return }
        let current = generation
        fetchingEarlier = true
        defer { if current == generation { fetchingEarlier = false } }
        do {
            let page = try await client.posts(channelID: id, perPage: 60, before: first.id)
            guard current == generation else { return }
            apply(page.posts.values.map(Message.init), to: id)
            hasEarlier = page.order.count >= 60 && messages.first?.id != first.id
            await resolve(page.posts.values.map(\.userId))
        } catch { self.error = error.localizedDescription }
    }

    func openThread(_ id: String) async {
        let current = generation
        threadID = id
        thread = messages.filter { $0.threadID == id }
        do {
            let result = try await client.thread(postID: id)
            guard generation == current, threadID == id else { return }
            thread = Message.merge(thread, result.posts.values.map(Message.init))
            await resolve(thread.map(\.user))
        } catch { self.error = error.localizedDescription }
    }

    func closeThread() { threadID = nil; thread = [] }

    func scheduleReceipt() {
        receiptTask?.cancel()
        guard atBottom, !loading, let id = channelID, NSApp.isActive, NSApp.keyWindow != nil else { return }
        receiptTask = Task {
            do {
                try await Task.sleep(for: .milliseconds(350))
                guard atBottom, channelID == id, NSApp.isActive, NSApp.keyWindow != nil else { return }
                _ = try await client.viewChannel(channelID: id)
                if !Task.isCancelled { unread[id] = 0 }
            } catch is CancellationError {} catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }

    func setDraft(_ text: String, key: String) {
        drafts[key] = text.isEmpty ? nil : text
        save(drafts, "drafts")
    }

    func send(channel: String, root: String?) async {
        let key = root ?? channel
        let body = drafts[key] ?? ""
        let files = attachments[key] ?? []
        guard !pending.contains(key), !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !files.isEmpty else { return }
        pending.insert(key)
        defer { pending.remove(key) }
        do {
            let result = try await client.sendPost(channelID: channel, message: body, rootID: root, fileIDs: files.map(\.id))
            apply([Message(result)], to: channel)
            if drafts[key] == body { setDraft("", key: key) }
            attachments[key]?.removeAll { files.contains($0) }
        } catch { self.error = error.localizedDescription }
    }

    func upload(_ url: URL, channel: String, key: String) async {
        guard !pending.contains(key) else { return }
        pending.insert(key)
        defer { pending.remove(key) }
        do {
            let data = try await Task.detached { try Data(contentsOf: url, options: .mappedIfSafe) }.value
            let result = try await client.uploadFile(channelID: channel, filename: url.lastPathComponent, data: data)
            attachments[key, default: []].append(contentsOf: result.fileInfos.map { Attachment(id: $0.id, name: $0.name) })
        } catch { self.error = error.localizedDescription }
    }

    func jump(to post: Message) async {
        if !rooms.contains(where: { $0.id == post.channel }),
           let channel = try? await client.channel(id: post.channel) { rooms.append(Room(channel)) }
        if let target = rooms.first(where: { $0.id == post.channel }), !target.team.isEmpty {
            teamID = target.team
            save(teamID, "team")
        }
        if channelID != post.channel { await select(post.channel) }
        guard channelID == post.channel else { return }
        if !messages.contains(where: { $0.id == post.id }) {
            do {
                async let before = client.posts(channelID: post.channel, perPage: 30, before: post.id)
                async let after = client.posts(channelID: post.channel, perPage: 30, after: post.id)
                let (earlier, later) = try await (before, after)
                guard channelID == post.channel else { return }
                apply([post] + (Array(earlier.posts.values) + Array(later.posts.values)).map(Message.init), to: post.channel)
            } catch { self.error = error.localizedDescription }
        }
        highlightedID = post.id
        if !post.root.isEmpty { await openThread(post.root) }
    }
}
