import AppKit
import MattermostSwift
import UserNotifications

extension Workspace {
    func listen() async {
        var previouslyConnected = false
        do {
            for try await lifecycle in client.liveEventStream().lifecycleEvents() {
                try Task.checkCancellation()
                switch lifecycle {
                case .connecting: connection = "Connecting"
                case .reconnecting:
                    connection = "Reconnecting"
                    do { _ = try await client.currentUser() }
                    catch let MattermostError.httpStatus(code: 401, message: message) {
                        handle(MattermostError.httpStatus(code: 401, message: message))
                        return
                    } catch { /* Reachability is retried by the stream. */ }
                case .connected:
                    connection = "Connected"
                    if previouslyConnected {
                        await refreshSavedPostIDs()
                        await reloadDirectory()
                        if let id = channelID { await backfill(id) }
                    }
                    previouslyConnected = true
                    await reconcilePending()
                case .event(let event): await receive(event)
                }
            }
        } catch is CancellationError {} catch { self.error = error.localizedDescription }
        connection = "Disconnected"
    }

    func backfill(_ id: String) async {
        guard active, !revoked.contains(id) else { return }
        let initial = channelID == id ? messages : cached(id)
        guard let cursor = store.load(Int64.self, key: "cursor." + id) ?? initial.map(\.updated).max() else { return }
        do {
            let page = try await client.postsSince(channelID: id, since: max(0, cursor - 1))
            try Task.checkCancellation()
            guard active, !revoked.contains(id) else { return }
            let changes = page.posts.values.map(Message.init)
            // The server limits a delta to 1,000 updates before ordering it. A timestamp
            // cursor alone cannot prove that intermediate updates were included.
            if page.order.count >= 1_000 {
                try await recoverHistory(id, baseline: initial)
            }
            apply(changes, to: id)
            if active, !revoked.contains(id) {
                let previous = store.load(Int64.self, key: "cursor." + id) ?? 0
                save(max(previous, changes.map(\.updated).max() ?? cursor), "cursor." + id)
            }
            await resolve(changes.map(\.user))
            if let root = threadID, channelID == id { await openThread(root, intent: navigationIntent) }
        } catch { handle(error) }
    }

    private func recoverHistory(_ id: String, baseline: [Message]) async throws {
        let oldest = baseline.first?.created ?? .max
        var seen = Set<String>()
        var before: String?
        repeat {
            try Task.checkCancellation()
            guard active, !revoked.contains(id) else { throw CancellationError() }
            let page = try await client.posts(channelID: id, perPage: 200, before: before)
            let batch = page.posts.values.map(Message.init)
            seen.formUnion(batch.map(\.id))
            apply(batch, to: id)
            if page.order.count < 200 || (page.orderedPosts.last?.createAt ?? 0) < oldest { break }
            guard let next = page.order.last, before != next else { throw ClientError("Channel history did not advance.") }
            before = next
        } while true
        for message in baseline where !message.deleted && !seen.contains(message.id) {
            try Task.checkCancellation()
            guard active, !revoked.contains(id) else { throw CancellationError() }
            do { apply([Message(try await client.post(id: message.id))], to: id) }
            catch MattermostError.httpStatus(code: 404, message: _) { apply([message.tombstone()], to: id) }
        }
    }

    private func receive(_ event: MattermostLiveEvent) async {
        switch event.event {
        case "sidebar_category_created", "sidebar_category_updated", "sidebar_category_deleted", "sidebar_category_order_updated":
            await refreshSidebar(for: event.stringData("team_id") ?? event.broadcast?.teamId ?? teamID)
            return
        default: break
        }
        do {
            switch try event.typedEvent() {
            case .posted(let post):
                if let item = outbox[post.rootId.isEmpty ? post.channelId : post.rootId], item.matches(post, author: account.userID) {
                    try acknowledged(item, post: post)
                }
                let alreadySeen = (channelID == post.channelId ? messages : cached(post.channelId)).contains { $0.id == post.id }
                apply([Message(post)], to: post.channelId)
                await resolve([post.userId])
                guard active, !Task.isCancelled, !alreadySeen, post.userId != account.userID else { return }
                await refreshUnread(post.channelId)
                if channelID == post.channelId, atBottom, conversationIsVisible { scheduleReceipt() }
                else { await notify(post, event: event) }
                if !rooms.contains(where: { $0.id == post.channelId }),
                   let channel = try? await client.channel(id: post.channelId) { rooms.append(Room(channel)) }
            case .postUnread(let change):
                if let id = change.channelID { await refreshUnread(id) }
            case .preferencesChanged(let change): await receivePreferenceChange(change, deleted: false)
            case .preferencesDeleted(let change): await receivePreferenceChange(change, deleted: true)
            case .channelMemberUpdated:
                await refreshUnread()
            case .postEdited(let post): apply([Message(post)], to: post.channelId)
            case .postDeleted(let post):
                if let post { apply([Message(post).tombstone()], to: post.channelId) }
            case .reactionAdded(let value), .reactionRemoved(let value):
                if let value, messages.contains(where: { $0.id == value.postId }) || thread.contains(where: { $0.id == value.postId }) {
                    let post = try await client.post(id: value.postId)
                    apply([Message(post)], to: post.channelId)
                }
            case .channelViewed(let view):
                // A view event can arrive after a subsequent unread mutation.
                if view.userID == account.userID, let id = view.channelID { await refreshUnread(id) }
            case .channelCreated, .channelUpdated, .channelDeleted, .cacheInvalidated:
                await reloadDirectory()
            case .threadUpdated, .threadFollowChanged, .threadReadChanged:
                threadInboxChanged.send()
            default: break
            }
        } catch { handle(error) }
    }

    func enableNotifications() async {
        guard Bundle.main.bundleURL.pathExtension == "app" else {
            error = "Open the packaged app to enable macOS notifications."
            return
        }
        do {
            let allowed = try await UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge])
            note = allowed ? "Notifications enabled for mentions and direct messages." : "Allow notifications in System Settings."
        } catch { self.error = error.localizedDescription }
    }

    private func notify(_ post: MattermostPost, event: MattermostLiveEvent) async {
        guard Bundle.main.bundleURL.pathExtension == "app" else { return }
        let mentions = event.stringData("mentions").flatMap { try? JSONDecoder().decode([String].self, from: Data($0.utf8)) } ?? []
        let room = rooms.first { $0.id == post.channelId }
        guard room?.direct == true || ["D", "G"].contains(event.stringData("channel_type") ?? "")
                || mentions.contains(account.userID) else { return }
        let center = UNUserNotificationCenter.current()
        guard await center.notificationSettings().authorizationStatus == .authorized, active, !Task.isCancelled else { return }
        let content = UNMutableNotificationContent()
        content.title = names[post.userId] ?? "Mattermost"
        content.subtitle = room.map(title) ?? ""
        content.body = String(post.message.prefix(300))
        content.sound = .default
        content.userInfo = ["post": post.id, "account": account.scope]
        try? await center.add(UNNotificationRequest(identifier: account.scope + post.id, content: content, trigger: nil))
    }

    func setPinned(_ message: Message, pinned: Bool) async {
        guard active, !revoked.contains(message.channel) else { return }
        do {
            if pinned { _ = try await client.pinPost(id: message.id) }
            else { _ = try await client.unpinPost(id: message.id) }
            apply([Message(try await client.post(id: message.id))], to: message.channel)
        } catch { handle(error) }
    }

    @discardableResult
    func openPost(_ id: String, intent: UUID? = nil, asThread: Bool = false) async -> Bool {
        guard active, !Task.isCancelled else { return false }
        let intent = intent ?? beginNavigation()
        guard isCurrentNavigation(intent) else { return false }
        do {
            let post = try await client.post(id: id)
            guard isCurrentNavigation(intent) else { return false }
            return await jump(to: Message(post), intent: intent, asThread: asThread)
        } catch {
            if isCurrentNavigation(intent) { handle(error) }
            return false
        }
    }

    func openLink(_ link: URL) async {
        guard let target = DeepLink(link, server: account.server) else {
            error = "Open a channel or post link from the signed-in server."
            return
        }
        switch target {
        case .post(let id): await openPost(id)
        case .channel(let team, let name):
            guard active, !Task.isCancelled else { return }
            let intent = beginNavigation()
            do {
                let channel = Room(try await client.channel(teamName: team, channelName: name))
                guard isCurrentNavigation(intent), !revoked.contains(channel.id) else { return }
                if !rooms.contains(channel) { rooms.append(channel) }
                teamID = channel.team
                save(teamID, "team")
                await select(channel.id, intent: intent)
            } catch { if isCurrentNavigation(intent) { handle(error) } }
        }
    }
}

enum DeepLink: Equatable {
    case post(String)
    case channel(String, String)

    init?(_ link: URL, server: URL) {
        guard var parts = URLComponents(url: link, resolvingAgainstBaseURL: false),
              parts.user == nil, parts.password == nil else { return nil }
        if ["mattermost", "mattermostmac"].contains(parts.scheme) { parts.scheme = server.scheme }
        guard parts.scheme == server.scheme, parts.host?.lowercased() == server.host?.lowercased(),
              (parts.port ?? (parts.scheme == "https" ? 443 : 80)) == (server.port ?? (server.scheme == "https" ? 443 : 80))
        else { return nil }
        let base = server.path.split(separator: "/")
        let path = parts.path.split(separator: "/")
        guard path.starts(with: base) else { return nil }
        let tail = Array(path.dropFirst(base.count)).map(String.init)
        let safe = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_.")
        guard tail.count == 3, tail.allSatisfy({ !$0.isEmpty && $0 != "." && $0 != ".." && $0.unicodeScalars.allSatisfy(safe.contains) }) else { return nil }
        switch tail[1] {
        case "pl": self = .post(tail[2])
        case "channels": self = .channel(tail[0], tail[2])
        default: return nil
        }
    }
}
