import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

/// Run against a disposable workspace with two channel members. The fixture owns cleanup.
@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_URL"] != nil,
                "Set the MM_TEST_* disposable Mattermost fixture variables to run live tests."))
@MainActor
struct LiveIntegrationTests {
    private func required(_ name: String) throws -> String {
        let value = try #require(ProcessInfo.processInfo.environment[name], "Missing fixture variable \(name)")
        try #require(!value.isEmpty, "Empty fixture variable \(name)")
        return value
    }

    private func eventually(_ description: String, _ condition: () async throws -> Bool) async throws {
        let timeout = ContinuousClock.now.advanced(by: .seconds(18))
        repeat {
            if try await condition() { return }
            try await Task.sleep(for: .milliseconds(200))
        } while ContinuousClock.now < timeout
        throw ClientError("Timed out waiting for \(description).")
    }

    @Test func twoAccountsExchangeChannelThreadFilesAndLiveUpdates() async throws {
        let server = try Account.normalize(required("MM_TEST_URL"))
        try #require(["localhost", "127.0.0.1", "[::1]"].contains(server.host?.lowercased() ?? ""),
                     "Use a disposable loopback fixture or local port forward.")
        let channel = try required("MM_TEST_CHANNEL")
        let transport = ServerTransport.session()
        let peerTransport = ServerTransport.session()
        defer { peerTransport.invalidateAndCancel() }
        let a = try MattermostClient(serverURL: server, token: required("MM_TEST_TOKEN_A"), urlSession: transport)
        let b = try MattermostClient(serverURL: server, token: required("MM_TEST_TOKEN_B"), urlSession: peerTransport)
        let me = try await a.currentUser()
        let peer = try await b.currentUser()
        try #require(me.id != peer.id)
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let workspace = Workspace(account: Account(server: server, userID: me.id, username: me.username),
                                  client: a, transport: transport, token: try required("MM_TEST_TOKEN_A"), storageRoot: root)
        defer { workspace.stop(); try? FileManager.default.removeItem(at: root) }

        let env = ProcessInfo.processInfo.environment
        if let username = env["MM_TEST_USER_A"], let password = env["MM_TEST_PASSWORD_A"] {
            let login = try await MattermostClient.login(serverURL: server, loginID: username, password: password,
                                                          urlSession: transport)
            #expect(login.user.id == me.id)
        }
        let fixtureTeam = try await a.channel(id: channel).teamId
        if let expected = env["MM_TEST_TEAM"] { #expect(expected == fixtureTeam) }
        await workspace.start()
        try #require(workspace.rooms.contains { $0.id == channel })
        await workspace.select(channel)
        try await eventually("authenticated WebSocket") { workspace.connection == "Connected" }

        let marker = "native" + UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        workspace.setDraft(marker, key: channel)
        await workspace.send(channel: channel, root: nil)
        let sent = try #require(workspace.messages.first { $0.body == marker })
        #expect(workspace.drafts[channel] == nil)
        let fromPeer = try await b.post(id: sent.id)
        #expect(fromPeer.userId == me.id && fromPeer.message == marker)

        await workspace.setPinned(sent, pinned: true)
        #expect(try await b.pinnedPosts(channelID: channel).posts[sent.id] != nil)
        await workspace.setPinned(sent, pinned: false)
        #expect(try await b.pinnedPosts(channelID: channel).posts[sent.id] == nil)

        let upload = try await b.uploadFile(channelID: channel, filename: "hello.txt", data: Data(marker.utf8), contentType: "text/plain")
        let file = try #require(upload.fileInfos.first)
        let incoming = try await b.sendPost(channelID: channel, message: "reply " + marker, rootID: sent.id, fileIDs: [file.id])
        try await eventually("inbound reply without polling history") {
            workspace.messages.contains { $0.id == incoming.id && $0.root == sent.id }
        }
        await workspace.openThread(sent.id)
        #expect(workspace.thread.contains { $0.id == incoming.id })
        let downloaded = try await a.downloadFile(id: file.id)
        #expect(downloaded == Data(marker.utf8))

        _ = try await a.addReaction(postID: incoming.id, userID: me.id, emojiName: "+1")
        let reactions = try await b.reactions(postID: incoming.id)
        #expect(reactions.contains { $0.emojiName == "+1" && $0.userId == me.id })
        _ = try await a.removeReaction(postID: incoming.id, userID: me.id, emojiName: "+1")
        _ = try await b.editPost(id: incoming.id, message: "edited " + marker)
        try await eventually("edited thread reply") { workspace.thread.contains { $0.id == incoming.id && $0.edited } }

        if let team = fixtureTeam {
            try await eventually("search indexing") { try await a.searchPosts(teamID: team, terms: marker).posts[sent.id] != nil }
        }
        let dm = try await a.createDirectChannel(userID: me.id, otherUserID: peer.id)
        let direct = try await b.sendPost(channelID: dm.id, message: "direct " + marker)
        let dmPage = try await a.posts(channelID: dm.id)
        #expect(dmPage.posts[direct.id]?.message == direct.message)
        let receipt = try await a.viewChannel(channelID: dm.id)
        #expect(receipt.isOK)
        let unread = try await a.channelUnread(channelID: dm.id)
        #expect(unread.msgCount == 0)
        _ = try await b.deletePost(id: incoming.id)
        try await eventually("deleted thread reply") { workspace.thread.contains { $0.id == incoming.id && $0.deleted } }
        _ = try await b.deletePost(id: direct.id)
        _ = try await a.deletePost(id: sent.id)
    }

    @Test func restartReconcilesCommittedSendWithoutDuplicatingText() async throws {
        let server = try Account.normalize(required("MM_TEST_URL"))
        try #require(["localhost", "127.0.0.1", "[::1]"].contains(server.host?.lowercased() ?? ""))
        let channel = try required("MM_TEST_CHANNEL")
        let token = try required("MM_TEST_TOKEN_A")
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let transport = ServerTransport.session()
        let client = try MattermostClient(serverURL: server, token: token, urlSession: transport)
        let me = try await client.currentUser()
        let account = Account(server: server, userID: me.id, username: me.username)
        let item = OutgoingPost(id: UUID().uuidString.lowercased(), channel: channel, root: nil,
                                body: "crash-recovery-" + UUID().uuidString, files: [],
                                previousPost: try await client.posts(channelID: channel, perPage: 1).order.first)
        let initial = Workspace(account: account, client: client, transport: transport, token: token, storageRoot: root)
        initial.setDraft(item.body, key: channel)
        try initial.record(item, key: channel)
        let sent = try await initial.postSender.create(item)
        // Simulate process death after the server committed but before the local acknowledgement.
        initial.stop()
        let nextTransport = ServerTransport.session()
        let nextClient = try MattermostClient(serverURL: server, token: token, urlSession: nextTransport)
        let restored = Workspace(account: account, client: nextClient, transport: nextTransport, token: token, storageRoot: root)
        defer { restored.stop() }
        try #require(restored.outbox[channel] == item)
        await restored.send(channel: channel, root: nil)
        #expect(restored.outbox[channel] == nil)
        #expect(restored.drafts[channel] == nil)
        let posts = try await nextClient.posts(channelID: channel, perPage: 100).orderedPosts
        #expect(posts.filter { $0.message == item.body }.map(\.id) == [sent.id])
        _ = try await nextClient.deletePost(id: sent.id)
    }

    @Test func losingMembershipPurgesCachedPrivateHistory() async throws {
        let server = try Account.normalize(required("MM_TEST_URL"))
        try #require(["localhost", "127.0.0.1", "[::1]"].contains(server.host?.lowercased() ?? ""))
        let transport = ServerTransport.session()
        let peerTransport = ServerTransport.session()
        defer { transport.invalidateAndCancel() }
        let owner = try MattermostClient(serverURL: server, token: required("MM_TEST_TOKEN_A"), urlSession: transport)
        let token = try required("MM_TEST_TOKEN_B")
        let peer = try MattermostClient(serverURL: server, token: token, urlSession: peerTransport)
        let team = try #require(try await owner.channel(id: required("MM_TEST_CHANNEL")).teamId)
        let id = String(UUID().uuidString.lowercased().prefix(12))
        let room = try await owner.createChannel(teamID: team, name: "private-" + id, displayName: "Private " + id, type: "P")
        let me = try await peer.currentUser()
        _ = try await owner.addChannelMember(channelID: room.id, userID: me.id)
        let message = try await owner.sendPost(channelID: room.id, message: "private synthetic message")
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let account = Account(server: server, userID: me.id, username: me.username)
        let workspace = Workspace(account: account, client: peer, transport: peerTransport, token: token, storageRoot: root)
        defer { workspace.stop() }
        await workspace.reloadDirectory()
        await workspace.select(room.id)
        try #require(workspace.cached(room.id).contains { $0.id == message.id })
        _ = try await owner.removeChannelMember(channelID: room.id, userID: me.id)
        await workspace.reloadDirectory()
        #expect(workspace.channelID == nil)
        #expect(workspace.messages.isEmpty)
        #expect(workspace.cached(room.id).isEmpty)
        #expect(workspace.store.load(String.self, key: "channel") == nil)
        _ = try await owner.deleteChannel(id: room.id)
    }
}
