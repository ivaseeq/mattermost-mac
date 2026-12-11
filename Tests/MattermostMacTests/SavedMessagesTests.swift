import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_URL"] != nil))
@MainActor
struct SavedMessagesTests {
    @Test func savesArePrivatePagedAndOpenTheOriginalReply() async throws {
        let env = ProcessInfo.processInfo.environment
        let server = try Account.normalize(#require(env["MM_TEST_URL"]))
        try #require(["localhost", "127.0.0.1", "[::1]"].contains(server.host?.lowercased() ?? ""))
        let channel = try #require(env["MM_TEST_CHANNEL"])
        let tokenA = try #require(env["MM_TEST_TOKEN_A"])
        let tokenB = try #require(env["MM_TEST_TOKEN_B"])
        let transport = ServerTransport.session()
        let peerTransport = ServerTransport.session()
        defer { peerTransport.invalidateAndCancel() }
        let a = try MattermostClient(serverURL: server, token: tokenA, urlSession: transport)
        let b = try MattermostClient(serverURL: server, token: tokenB, urlSession: peerTransport)
        let me = try await a.currentUser()
        let peer = try await b.currentUser()
        try #require(me.id != peer.id)
        let storage = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let workspace = Workspace(account: Account(server: server, userID: me.id, username: me.username),
                                  client: a, transport: transport, token: tokenA, storageRoot: storage)
        defer { workspace.stop(); try? FileManager.default.removeItem(at: storage) }
        let marker = "saved-" + UUID().uuidString
        var created: [String] = []
        do {
            let root = try await b.sendPost(channelID: channel, message: marker)
            created.append(root.id)
            let reply = try await b.sendPost(channelID: channel, message: marker + "-reply", rootID: root.id)
            created.append(reply.id)
            await workspace.refreshSavedPostIDs()
            #expect(workspace.savedPostIDs?.contains(root.id) == false)
            try #require(await workspace.setSaved(root.id, saved: true))
            try #require(await workspace.setSaved(reply.id, saved: true))
            let fetched = try await a.preferences(category: "flagged_post")
            #expect(fetched.contains { $0.name == root.id && $0.userId == me.id })
            let first = try await workspace.postSender.savedPosts(page: 0, perPage: 1)
            let second = try await workspace.postSender.savedPosts(page: 1, perPage: 1)
            #expect(Set(first.order + second.order) == Set(created))
            // B authored both messages. A's private saves must never appear in B's list.
            let peerSender = PostSender(server: server, token: tokenB, transport: peerTransport)
            let theirs = try await peerSender.savedPosts(page: 0)
            #expect(Set(theirs.order).isDisjoint(with: created))
            await workspace.start()
            let deadline = ContinuousClock.now.advanced(by: .seconds(15))
            while workspace.connection != "Connected", ContinuousClock.now < deadline {
                try await Task.sleep(for: .milliseconds(100))
            }
            try #require(workspace.connection == "Connected")
            // A separate client for the same account changes the personal list.
            let preference = MattermostPreference(userId: me.id, category: "flagged_post", name: reply.id, value: "true")
            try await a.deletePreferences([preference])
            let changeDeadline = ContinuousClock.now.advanced(by: .seconds(15))
            while workspace.savedPostIDs?.contains(reply.id) == true, ContinuousClock.now < changeDeadline {
                try await Task.sleep(for: .milliseconds(100))
            }
            try #require(workspace.savedPostIDs?.contains(reply.id) == false)
            try #require(await workspace.setSaved(reply.id, saved: true))
            #expect(await workspace.openPost(reply.id))
            #expect(workspace.channelID == channel && workspace.threadID == root.id && workspace.highlightedID == reply.id)
            try #require(await workspace.setSaved(reply.id, saved: false))
            await workspace.refreshSavedPostIDs()
            #expect(workspace.savedPostIDs?.contains(reply.id) == false)
            let remaining = try await workspace.postSender.savedPosts(page: 0)
            #expect(remaining.order.contains(root.id) && !remaining.order.contains(reply.id))
        } catch {
            for id in created.reversed() {
                _ = await workspace.setSaved(id, saved: false)
                _ = try? await b.deletePost(id: id)
            }
            throw error
        }
        for id in created.reversed() {
            try #require(await workspace.setSaved(id, saved: false))
            _ = try await b.deletePost(id: id)
        }
    }
}
