import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

struct ThreadInboxTests {
    private func item(_ n: Int) -> MattermostThreadResponse {
        .init(id: String(n), replyCount: 1, lastReplyAt: 1, lastViewedAt: 0, unreadReplies: 1,
              unreadMentions: 0, isUrgent: false, deleteAt: 0)
    }

    @Test func paginatesWithLastServerIDAndDeduplicatesOverlaps() {
        var page = ThreadInboxPage()
        page.append((0..<30).map(item))
        #expect(page.next == "29")
        page.append((29..<35).map(item))
        #expect(page.threads.map(\.id) == (0..<35).map(String.init))
        #expect(page.next == nil)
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
            #expect(await workspace.openFollowedThread(root.id))
            #expect(workspace.channelID == channel)
            #expect(workspace.highlightedID == root.id)
            #expect(workspace.followsOpenThread == true)
            #expect(workspace.thread.contains { $0.id == latest.id })
            #expect(!workspace.conversationIsVisible)
            let unseen = try await a.userThread(teamID: team, threadID: root.id, extended: true)
            #expect(unseen.isUnread)
            try await PostSender(server: server, token: token, transport: transport)
                .markThreadRead(team: team, root: root.id, through: latest.createAt)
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
}
