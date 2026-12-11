import AppKit
import SwiftUI
import MattermostSwift
import Testing
@testable import MattermostMac

struct ThreadInboxTests {
    private func item(_ n: Int, channel: String? = nil) -> MattermostThreadResponse {
        let post = channel.map {
            MattermostPost(id: String(n), createAt: 1, updateAt: 1, editAt: 0, deleteAt: 0, userId: "author",
                           channelId: $0, rootId: "", originalId: nil, message: "private preview", type: "",
                           hashtags: nil, pendingPostId: nil, fileIds: nil, hasReactions: nil)
        }
        return .init(id: String(n), replyCount: 1, lastReplyAt: 1, lastViewedAt: 0, post: post, unreadReplies: 1,
              unreadMentions: 0, isUrgent: false, deleteAt: 0)
    }

    @Test func paginatesWithLastServerIDAndDeduplicatesOverlaps() {
        var page = ThreadInboxPage()
        page.append((0..<30).map { item($0) })
        #expect(page.next == "29")
        page.append((29..<35).map { item($0) })
        #expect(page.threads.map(\.id) == (0..<35).map(String.init))
        #expect(page.next == nil)
    }

    @Test func revocationHidesLoadedRowsAndKeepsPaginationCursor() {
        var page = ThreadInboxPage()
        let rows = (0..<ThreadInboxPage.size).map { item($0, channel: "private") }
        page.append(rows)
        #expect(page.visibleThreads(excluding: []).count == rows.count)
        #expect(page.visibleThreads(excluding: ["private"]).isEmpty)
        #expect(page.next == rows.last?.id)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_URL"] != nil))
    @MainActor func twoUsersFollowReadAndUnfollow() async throws {
        let env = ProcessInfo.processInfo.environment
        let server = try Account.normalize(#require(env["MM_TEST_URL"]))
        try #require(["127.0.0.1", "localhost", "[::1]"].contains(server.host ?? ""))
        let team = try #require(env["MM_TEST_TEAM"])
        let channel = try #require(env["MM_TEST_CHANNEL"])
        let token = try #require(env["MM_TEST_TOKEN_A"])
        let transport = ServerTransport.session()
        defer { transport.invalidateAndCancel() }
        let a = try MattermostClient(serverURL: server, token: token, urlSession: transport)
        let b = try MattermostClient(serverURL: server, token: #require(env["MM_TEST_TOKEN_B"]), urlSession: transport)
        let root = try await b.sendPost(channelID: channel, message: "Thread inbox integration \(UUID())")
        var posts = [root.id]
        do {
            let first = try await b.sendPost(channelID: channel, message: "Initial reply", rootID: root.id)
            posts.append(first.id)
            try await a.setThreadFollowing(teamID: team, threadID: root.id, following: true)
            let latest = try await b.sendPost(channelID: channel, message: "Unread reply", rootID: root.id)
            posts.append(latest.id)
            let all = try await a.userThreads(teamID: team, request: .init(extended: true))
            #expect(all.threads.contains { $0.id == root.id })
            let unread = try await a.userThreads(teamID: team, request: .init(extended: true, unread: true))
            #expect(unread.threads.contains { $0.id == root.id && $0.isUnread })
            let me = try await a.currentUser()
            let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
            let workspace = Workspace(account: Account(server: server, userID: me.id, username: me.username),
                                      client: a, transport: ServerTransport.session(), token: token, storageRoot: directory)
            defer { workspace.stop(); try? FileManager.default.removeItem(at: directory) }
            #expect(await workspace.openPost(root.id, asThread: true))
            #expect(workspace.channelID == channel)
            #expect(workspace.highlightedID == root.id)
            #expect(workspace.followsOpenThread == true)
            #expect(workspace.thread.contains { $0.id == latest.id })
            #expect(!workspace.conversationIsVisible)
            let unseen = try await a.userThread(teamID: team, threadID: root.id, extended: true)
            #expect(unseen.isUnread)
            if env["MM_TEST_FOREGROUND_WINDOW"] == "1" {
                try await readInWindow(workspace, root: root.id, channel: channel, team: team)
            } else {
                try await PostSender(server: server, token: token, transport: transport)
                    .markThreadRead(team: team, root: root.id, through: latest.createAt)
            }
            let state = try await a.userThread(teamID: team, threadID: root.id, extended: true)
            #expect(!state.isUnread)
            #expect(state.lastViewedAt == latest.createAt)
            try await a.setThreadFollowing(teamID: team, threadID: root.id, following: false)
            let after = try await a.userThreads(teamID: team, request: .init(extended: true))
            #expect(!after.threads.contains { $0.id == root.id })
        } catch {
            for id in posts.reversed() { _ = try? await b.deletePost(id: id) }
            throw error
        }
        for id in posts.reversed() { try await b.deletePost(id: id) }
    }

    @MainActor
    private func readInWindow(_ workspace: Workspace, root: String, channel: String, team: String) async throws {
        let window = NSWindow(contentRect: .init(x: 0, y: 0, width: 450, height: 400),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        workspace.readingWindow = window
        let pane = ThreadConversationPane(workspace: workspace, channel: channel, root: root, action: { _, _ in })
        window.contentView = NSHostingView(rootView: pane)
        let originalPolicy = NSApp.activationPolicy()
        defer { NSApp.setActivationPolicy(originalPolicy) }
        NSApp.setActivationPolicy(.regular)
        window.center()
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
        let sheet = NSWindow(contentRect: .init(x: 0, y: 0, width: 250, height: 120),
                             styleMask: [.titled], backing: .buffered, defer: false)
        window.beginSheet(sheet, completionHandler: nil)
        try await Task.sleep(for: .milliseconds(750))
        let covered = try await workspace.client.userThread(teamID: team, threadID: root, extended: true)
        #expect(covered.isUnread)
        window.endSheet(sheet)
        let deadline = ContinuousClock.now.advanced(by: .seconds(8))
        repeat {
            if try await !workspace.client.userThread(teamID: team, threadID: root, extended: true).isUnread { return }
            try await Task.sleep(for: .milliseconds(100))
        } while ContinuousClock.now < deadline
        throw ClientError("Thread receipt timed out (visible \(workspace.conversationIsVisible), active \(NSApp.isActive), key \(window.isKeyWindow), occluded \(!window.occlusionState.contains(.visible)), sheet \(window.attachedSheet != nil), following \(String(describing: workspace.followsOpenThread)), error \(workspace.error ?? "none")).")
    }
}
