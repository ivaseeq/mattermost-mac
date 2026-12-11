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
}
