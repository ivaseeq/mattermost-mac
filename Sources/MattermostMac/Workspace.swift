import AppKit
import Combine
import MattermostSwift
import SwiftUI
import UserNotifications

@MainActor
final class Workspace: ObservableObject {
    let account: Account
    let client: MattermostClient
    let previews: AttachmentPreviews
    let formatter = MessageFormatter()
    let positions = ReadingPositions()
    let store: LocalStore
    private let snapshotQueue = DispatchQueue(label: "MattermostMac.cache", qos: .utility)
    private let recentHistory = NSCache<NSString, HistorySnapshot>()
    @Published var savedPostIDs: Set<String>?
    var savingPosts = Set<String>()
    var savedRefreshID = UUID()
    let postSender: PostSender
    let transport: URLSession
    let sidebarAPI: SidebarAPI
    @Published var teams: [Team] = []
    @Published var teamID = ""
    @Published var rooms: [Room] = []
    @Published var sidebarCategories: [String: [MattermostSidebarCategory]] = [:]
    @Published var sidebarActivity: [String: Int64] = [:]
    @Published var editingSidebarTeam: String?
    var sidebarRequests: [String: UUID] = [:]
    @Published var channelID: String?
    @Published var messages: [Message] = []
    @Published var threadID: String?
    @Published var followsOpenThread: Bool?
    let threadInboxChanged = PassthroughSubject<Void, Never>()
    @Published var thread: [Message] = []
    @Published var names: [String: String] = [:]
    @Published var unread: [String: Int] = [:]
    @Published var connection = "Connecting"
    @Published var error: String?
    @Published var note: String?
    @Published var loading = false
    // The verified prefix boundary follows server pages even when disk or search
    // has contributed older rows. Paging from messages.first would skip the interval.
    @Published private(set) var historyBoundary: Message?
    var hasIntervening: Bool {
        guard let oldest = messages.first, let historyBoundary else { return false }
        return oldest.created < historyBoundary.created
    }
    @Published var hasEarlier = true
    @Published var fetchingEarlier = false
    @Published var drafts: [String: String] = [:]
    @Published var attachments: [String: [Attachment]] = [:]
    @Published var pending = Set<String>()
    @Published var highlightedID: String?
    @Published var atBottom = false
    var invalidSession: (() -> Void)?
    var revoked = Set<String>()
    private var unreadRules: [String: String] = [:]
    private var directoryRequest = UUID()
    private var directoryTask: Task<Void, Never>?
    private var directoryNeedsRefresh = false
    private var unreadRequest: [String: UUID] = [:]
    private var generation = UUID()
    private(set) var navigationIntent = UUID()
    private var activationTask: Task<Void, Never>?
    private var sidebarTask: Task<Void, Never>?
    private var liveTask: Task<Void, Never>?
    private var receiptTask: Task<Void, Never>?
    private var receiptsInFlight: [String: Task<Void, Never>] = [:]
    private var markingUnread = Set<String>()
    private var manuallyUnread: Set<String>
    private(set) var active = true
    @Published var outbox: [String: OutgoingPost] = [:]
    var room: Room? { rooms.first { $0.id == channelID } }
    var visibleRooms: [Room] { rooms.filter { $0.team == teamID || $0.direct } }

    init(account: Account, client: MattermostClient, transport: URLSession, token: String, storageRoot: URL? = nil) {
        recentHistory.countLimit = 16
        self.account = account
        self.client = client
        self.transport = transport
        sidebarAPI = SidebarAPI(server: account.server, token: token, transport: transport)
        postSender = PostSender(server: account.server, token: token, transport: transport)
        previews = AttachmentPreviews(client: client, connection: postSender)
        store = LocalStore(account: account, root: storageRoot)
        positions.channels = store.load([String: ReadingPositions.Anchor].self, key: "positions") ?? [:]
        outbox = store.load([String: OutgoingPost].self, key: "outbox") ?? [:]
        attachments = store.load([String: [Attachment]].self, key: "attachments") ?? [:]
        teams = store.load([Team].self, key: "teams") ?? []
        rooms = store.load([Room].self, key: "rooms") ?? []
        names = store.load([String: String].self, key: "names") ?? [:]
        manuallyUnread = store.load(Set<String>.self, key: "manually-unread") ?? []
        drafts = store.load([String: String].self, key: "drafts") ?? [:]
        teamID = store.load(String.self, key: "team") ?? teams.first?.id ?? ""
        channelID = store.load(String.self, key: "channel")
        if let channelID { messages = cached(channelID) }
    }

    func save<T: Encodable>(_ value: T, _ key: String) {
        guard active else { return }
        do { try store.save(value, key: key) } catch { handle(error) }
    }

    /// Writes execute in submission order. Acknowledgements and logout drain them before editing the same files.
    func persistSnapshot<T: Encodable & Sendable>(_ value: T, key: String) {
        guard active else { return }
        let store = self.store
        snapshotQueue.async { [weak self] in
            do { try store.save(value, key: key) }
            catch { Task { @MainActor [weak self] in self?.handle(error) } }
        }
    }

    func flushSnapshots() { snapshotQueue.sync {} }

    func saveReadingPosition() {
        guard active, let id = channelID, !revoked.contains(id) else { return }
        let snapshot = positions.snapshot(messages, channel: id)
        recentHistory.setObject(HistorySnapshot(snapshot), forKey: id as NSString)
        persistSnapshot(snapshot, key: "messages." + id)
        persistSnapshot(positions.channels, key: "positions")
    }

    func start() async {
        guard liveTask == nil else { return }
        liveTask = Task { [weak self] in await self?.listen() }
        let intent = navigationIntent
        await reloadDirectory()
        if isCurrentNavigation(intent), let channel = channelID ?? visibleRooms.first?.id { await select(channel, intent: intent) }
    }

    func stop() {
        saveReadingPosition()
        active = false
        flushSnapshots()
        liveTask?.cancel()
        directoryTask?.cancel()
        receiptTask?.cancel()
        sidebarTask?.cancel()
        activationTask?.cancel()
        // A canceled task may still be queued on the main actor. Creating a task
        // on an invalidated URLSession raises an Objective-C exception on macOS.
        transport.getAllTasks { tasks in tasks.forEach { $0.cancel() } }
    }

    deinit { transport.finishTasksAndInvalidate() }

    func resume() {
        scheduleReceipt()
        guard active, liveTask != nil, activationTask == nil else { return }
        activationTask = Task {
            defer { activationTask = nil }
            do {
                let profile = try await client.currentUser()
                guard active, !Task.isCancelled else { return }
                guard profile.id == account.userID else { invalidSession?(); return }
                await reloadDirectory()
                if let id = channelID { await backfill(id) }
                await reconcilePending()
            } catch { handle(error) }
        }
    }

    func handle(_ failure: Error) {
        guard active, !Task.isCancelled, !(failure is CancellationError) else { return }
        if case MattermostError.httpStatus(code: 401, message: _) = failure { invalidSession?() }
        else { error = failure.localizedDescription }
    }

    func reloadDirectory() async {
        guard active else { return }
        if let directoryTask {
            directoryNeedsRefresh = true
            await directoryTask.value
            return
        }
        let task = Task { [weak self] in
            guard let self else { return }
            repeat {
                directoryNeedsRefresh = false
                await fetchDirectory()
            } while active && directoryNeedsRefresh && !Task.isCancelled
            directoryTask = nil
        }
        directoryTask = task
        await task.value
    }

    private func fetchDirectory() async {
        let request = UUID()
        directoryRequest = request
        do {
            async let teamList = client.teams()
            async let roomList = sidebarAPI.joinedChannels()
            let (teamResult, joinedChannels) = try await (teamList, roomList)
            guard active, !Task.isCancelled, directoryRequest == request else { return }
            let roomResult = joinedChannels.map(\.channel)
            let joined = Set(roomResult.filter { !$0.isDeleted }.map(\.id))
            let removed = Set(rooms.map(\.id)).subtracting(joined)
            revoked.formUnion(removed)
            revoked.subtract(joined)
            if !removed.isEmpty { flushSnapshots() }
            if !manuallyUnread.isDisjoint(with: removed) {
                manuallyUnread.subtract(removed)
                save(manuallyUnread, "manually-unread")
            }
            for id in removed {
                positions.channels.removeValue(forKey: id)
                recentHistory.removeObject(forKey: id as NSString)
                try store.remove("messages." + id)
                try store.remove("cursor." + id)
                unread[id] = nil
            }
            teams = teamResult.map(Team.init)
            rooms = roomResult.filter { !$0.isDeleted }.map(Room.init)
            sidebarActivity = Dictionary(joinedChannels.filter { !$0.channel.isDeleted }.map { entry in
                (entry.channel.id, max(entry.activity, sidebarActivity[entry.channel.id, default: 0]))
            }, uniquingKeysWith: max)
            if !teams.contains(where: { $0.id == teamID }) { teamID = teams.first?.id ?? "" }
            if let id = channelID, !visibleRooms.contains(where: { $0.id == id }) {
                generation = UUID()
                receiptTask?.cancel()
                channelID = nil
                try store.remove("channel")
                messages = []
                clearThread()
            }
            save(teams, "teams")
            save(rooms, "rooms")
            let ids = rooms.filter { $0.type == "D" }.flatMap { $0.name.components(separatedBy: "__") }
            sidebarTask?.cancel()
            sidebarTask = Task {
                await resolve(ids)
                if directoryRequest == request && !Task.isCancelled { await refreshUnread() }
            }
            await refreshSidebar(for: teamID)
        } catch { handle(error) }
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
            guard active, !Task.isCancelled else { return }
            guard let users = try? await client.users(ids: batch), active else { return }
            for user in users { names[user.id] = user.username }
        }
        if !missing.isEmpty { save(names, "names") }
    }

    func refreshUnread() async {
        let team = teamID
        guard !team.isEmpty, active else { return }
        do {
            let members = try await client.channelMembersForUser(teamID: team)
            guard active, team == teamID else { return }
            for member in members { unreadRules[member.channelId] = member.channelNotifyProps.markUnread }
        } catch { handle(error); return }
        let ids = visibleRooms.map(\.id)
        for start in stride(from: 0, to: ids.count, by: 8) {
            guard active, team == teamID, !Task.isCancelled else { return }
            await withTaskGroup(of: Void.self) { group in
                for id in ids[start..<min(start + 8, ids.count)] {
                    group.addTask { await self.refreshUnread(id) }
                }
            }
        }
    }

    func refreshUnread(_ id: String) async {
        guard active, !Task.isCancelled, !revoked.contains(id), !markingUnread.contains(id) else { return }
        let request = UUID()
        unreadRequest[id] = request
        do {
            let count = try await client.channelUnread(channelID: id)
            guard active, unreadRequest[id] == request, !revoked.contains(id) else { return }
            let total = max(count.msgCount, count.mentionCount)
            if total == 0, manuallyUnread.remove(id) != nil { save(manuallyUnread, "manually-unread") }
            unread[id] = unreadRules[id] == "mention" && !manuallyUnread.contains(id) ? count.mentionCount : total
        } catch { if !revoked.contains(id) { handle(error) } }
    }

    @discardableResult
    func beginNavigation() -> UUID {
        navigationIntent = UUID()
        return navigationIntent
    }

    func isCurrentNavigation(_ intent: UUID) -> Bool {
        active && !Task.isCancelled && intent == navigationIntent
    }

    func selectTeam(_ id: String) async {
        guard active, !Task.isCancelled else { return }
        let intent = beginNavigation()
        teamID = id
        save(id, "team")
        if let first = visibleRooms.first { await select(first.id, intent: intent) }
        else {
            generation = UUID()
            receiptTask?.cancel()
            saveReadingPosition()
            channelID = nil
            messages = []
            loading = false
            fetchingEarlier = false
            historyBoundary = nil
            hasEarlier = false
            atBottom = false
            highlightedID = nil
            clearThread()
            try? store.remove("channel")
        }
        if isCurrentNavigation(intent) { await refreshUnread() }
    }

    func cached(_ id: String) -> [Message] {
        if let snapshot = recentHistory.object(forKey: id as NSString) { return snapshot.messages }
        flushSnapshots()
        let rows = store.load([Message].self, key: "messages." + id) ?? []
        recentHistory.setObject(HistorySnapshot(rows), forKey: id as NSString)
        return rows
    }

    func select(_ id: String, intent: UUID? = nil) async {
        guard active, !Task.isCancelled, !revoked.contains(id) else { return }
        let intent = intent ?? beginNavigation()
        guard isCurrentNavigation(intent) else { return }
        activateChannel(id)
        let token = generation
        loading = true
        defer { if generation == token { loading = false; scheduleReceipt() } }
        do {
            if !messages.isEmpty { await backfill(id) }
            guard active, generation == token else { return }
            let fresh = try await client.posts(channelID: id, perPage: 60)
            guard active, generation == token, !Task.isCancelled else { return }
            installFirstPage(fresh, channel: id)
            await resolve(fresh.posts.values.map(\.userId))
        } catch { if generation == token { handle(error) } }
    }

    private func activateChannel(_ id: String) {
        generation = UUID()
        let changed = channelID != id
        if changed { saveReadingPosition() }
        // A deliberate return to this channel resumes automatic reading. Restoring
        // the selected channel on launch keeps the explicit unread marker.
        if changed, manuallyUnread.remove(id) != nil { save(manuallyUnread, "manually-unread") }
        channelID = id
        if changed { clearThread(); highlightedID = nil; atBottom = false }
        messages = cached(id)
        save(id, "channel")
        historyBoundary = nil
        hasEarlier = true
        fetchingEarlier = false
    }

    private func installFirstPage(_ fresh: MattermostPostList, channel id: String) {
        apply(fresh.posts.values.map(Message.init), to: id)
        if store.load(Int64.self, key: "cursor." + id) == nil, let latest = fresh.posts.values.map(\.cacheTimestamp).max() { save(latest, "cursor." + id) }
        historyBoundary = fresh.orderedPosts.last.map(Message.init)
        hasEarlier = fresh.order.count >= 60
    }

    func apply(_ incoming: [Message], to id: String) {
        guard active, !revoked.contains(id), !incoming.isEmpty else { return }
        if let latest = incoming.map(\.created).max(), latest > sidebarActivity[id, default: 0] {
            sidebarActivity[id] = latest
        }
        let merged = Message.merge(channelID == id ? messages : cached(id), incoming)
        if channelID == id {
            messages = merged
            if let root = threadID {
                thread = Message.merge(thread, incoming.filter { $0.threadID == root })
            }
        }
        let snapshot = positions.snapshot(merged, channel: id)
        recentHistory.setObject(HistorySnapshot(snapshot), forKey: id as NSString)
        persistSnapshot(snapshot, key: "messages." + id)
    }

    func earlier() async {
        guard let id = channelID, let first = historyBoundary, hasEarlier, !fetchingEarlier else { return }
        let current = generation
        fetchingEarlier = true
        defer { if current == generation { fetchingEarlier = false } }
        do {
            let page = try await client.posts(channelID: id, perPage: 60, before: first.id)
            guard current == generation else { return }
            apply(page.posts.values.map(Message.init), to: id)
            historyBoundary = page.orderedPosts.last.map(Message.init)
            hasEarlier = page.order.count >= 60 && historyBoundary?.id != first.id
            await resolve(page.posts.values.map(\.userId))
        } catch { handle(error) }
    }

    func openThread(_ id: String, intent: UUID? = nil) async {
        guard active, !Task.isCancelled else { return }
        let intent = intent ?? beginNavigation()
        guard isCurrentNavigation(intent) else { return }
        let current = generation
        followsOpenThread = nil
        threadID = id
        thread = messages.filter { $0.threadID == id }
        do {
            let result = try await client.thread(postID: id, collapsedThreads: true)
            guard isCurrentNavigation(intent), generation == current, threadID == id else { return }
            followsOpenThread = result.posts[id]?.isFollowing ?? false
            thread = Message.merge(thread, result.posts.values.map(Message.init))
            await resolve(thread.map(\.user))
        } catch { if isCurrentNavigation(intent) { handle(error) } }
    }

    func closeThread() {
        beginNavigation()
        clearThread()
    }

    private func clearThread() {
        threadID = nil
        thread = []
        followsOpenThread = nil
    }

    weak var readingWindow: NSWindow?
    var routingNotification = false { didSet { scheduleReceipt() } }

    var conversationIsVisible: Bool {
        guard active, !routingNotification, let window = readingWindow else { return false }
        return NSApp.isActive && window.isKeyWindow && !window.isMiniaturized
            && window.occlusionState.contains(.visible) && window.attachedSheet == nil
    }

    func scheduleReceipt() {
        receiptTask?.cancel()
        // AppKit sends key-window and sheet notifications before their transitions settle.
        // Check visibility at delivery, after the debounce, so dismissal can start a receipt.
        guard let id = channelID, atBottom, !loading, !routingNotification, permitsReceipt(id) else { return }
        receiptTask = Task {
            do { try await Task.sleep(for: .milliseconds(350)) } catch { return }
            await receiptsInFlight[id]?.value
            guard !Task.isCancelled, !loading, atBottom, channelID == id, conversationIsVisible,
                  permitsReceipt(id), receiptsInFlight[id] == nil else { return }
            // The debounce may be cancelled. Once a request starts, let it finish so
            // an explicit unread mutation can reliably run after it on the server.
            receiptsInFlight[id] = Task {
                defer { receiptsInFlight[id] = nil }
                do { _ = try await client.viewChannel(channelID: id) }
                catch { handle(error); return }
                await refreshUnread(id)
            }
        }
    }

    private func permitsReceipt(_ id: String) -> Bool {
        active && !revoked.contains(id) && !manuallyUnread.contains(id)
            && !markingUnread.contains(id)
    }

    func markUnread(from message: Message) async {
        let id = message.channel
        guard active, !message.deleted, rooms.contains(where: { $0.id == id }),
              !revoked.contains(id), markingUnread.insert(id).inserted else { return }
        if channelID == id { receiptTask?.cancel() }
        unreadRequest[id] = nil
        await receiptsInFlight[id]?.value
        do {
            guard active, !revoked.contains(id) else { throw CancellationError() }
            try await postSender.markUnread(postID: message.id, userID: account.userID)
            if active, !revoked.contains(id), manuallyUnread.insert(id).inserted {
                save(manuallyUnread, "manually-unread")
            }
        } catch { handle(error) }
        markingUnread.remove(id)
        await refreshUnread(id)
    }

    func setDraft(_ text: String, key: String) {
        guard text != (drafts[key] ?? "") else { return }
        drafts[key] = text.isEmpty ? nil : text
        persistSnapshot(drafts, key: "drafts")
    }

    func upload(_ url: URL, channel: String, key: String) async {
        guard !pending.contains(key) else { return }
        pending.insert(key)
        defer { pending.remove(key) }
        do {
            let data = try await Task.detached { try Data(contentsOf: url, options: .mappedIfSafe) }.value
            guard active, !Task.isCancelled else { return }
            let result = try await client.uploadFile(channelID: channel, filename: url.lastPathComponent, data: data)
            guard active, !Task.isCancelled else { return }
            attachments[key, default: []].append(contentsOf: result.fileInfos.map { Attachment(id: $0.id, name: $0.name) })
            save(attachments, "attachments")
        } catch { handle(error) }
    }

    @discardableResult
    func jump(to post: Message, intent: UUID? = nil, asThread: Bool = false) async -> Bool {
        guard active, !Task.isCancelled, !revoked.contains(post.channel) else { return false }
        let intent = intent ?? beginNavigation()
        guard isCurrentNavigation(intent) else { return false }
        do {
            let target: Room
            if let known = rooms.first(where: { $0.id == post.channel }) { target = known }
            else { target = Room(try await client.channel(id: post.channel)) }
            guard isCurrentNavigation(intent) else { return false }
            let switching = channelID != post.channel
            if switching, !cached(post.channel).isEmpty { await backfill(post.channel) }
            guard isCurrentNavigation(intent) else { return false }
            let fresh = switching ? try await client.posts(channelID: post.channel, perPage: 60) : nil
            guard isCurrentNavigation(intent) else { return false }
            var context = [post]
            let existing = switching ? cached(post.channel) : messages
            if fresh?.posts[post.id] == nil, !existing.contains(where: { $0.id == post.id }) {
                async let before = client.posts(channelID: post.channel, perPage: 30, before: post.id)
                async let after = client.posts(channelID: post.channel, perPage: 30, after: post.id)
                let (earlier, later) = try await (before, after)
                context += (Array(earlier.posts.values) + Array(later.posts.values)).map(Message.init)
            }
            guard isCurrentNavigation(intent) else { return false }
            let root = asThread ? post.threadID : post.root
            let replies = root.isEmpty ? nil : try await client.thread(postID: root, collapsedThreads: true)
            guard isCurrentNavigation(intent), !revoked.contains(post.channel) else { return false }

            // Commit the visible route together, after every cancellable lookup has finished.
            if !rooms.contains(where: { $0.id == target.id }) { rooms.append(target) }
            if !target.team.isEmpty { teamID = target.team; save(teamID, "team") }
            if let fresh {
                activateChannel(post.channel)
                installFirstPage(fresh, channel: post.channel)
                loading = false
                scheduleReceipt()
            }
            apply(context, to: post.channel)
            highlightedID = post.id
            if let replies {
                threadID = root
                followsOpenThread = replies.posts[root]?.isFollowing ?? false
                thread = Message.merge(messages.filter { $0.threadID == root }, replies.posts.values.map(Message.init))
            } else { clearThread() }
            let authors = context.map(\.user) + thread.map(\.user) + (fresh?.posts.values.map(\.userId) ?? [])
            Task { [weak self] in await self?.resolve(authors) }
            return true
        } catch {
            if isCurrentNavigation(intent) { handle(error) }
            return false
        }
    }
}
