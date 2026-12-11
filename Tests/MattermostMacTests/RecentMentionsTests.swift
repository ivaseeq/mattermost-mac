import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

struct RecentMentionsTests {
    @Test func profileUsesPersonalKeysAndFirstNamePreference() throws {
        let data = Data(#"{"username":"linden","first_name":"Lin","notify_props":{"mention_keys":"lindy, @all, @channel, @here, @linden-alt, @linden","first_name":"true","channel":"true"}}"#.utf8)
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        #expect(try decoder.decode(RecentMentionProfile.self, from: data).terms == #""lindy" "@linden-alt" "@linden" "Lin""#)
        #expect(RecentMentionProfile(username: "linden", firstName: "Lin", notifyProps: ["first_name": "false"]).terms == #""@linden""#)
        #expect(RecentMentionProfile(username: "linden", firstName: nil, notifyProps: nil).terms == #""@linden""#)
    }
}

@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_URL"] != nil))
@MainActor
struct RecentMentionsLiveTests {
    @Test func globalSearchOmitsPrivateAndBroadcastPostsAndOpensOriginals() async throws {
        let env = ProcessInfo.processInfo.environment
        let server = try Account.normalize(#require(env["MM_TEST_URL"]))
        try #require(["localhost", "127.0.0.1", "[::1]"].contains(server.host?.lowercased() ?? ""))
        let channel = try #require(env["MM_TEST_CHANNEL"])
        let team = try #require(env["MM_TEST_TEAM"])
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
        let peerSearch = PostSender(server: server, token: tokenB, transport: peerTransport)
        let marker = "mentions-" + UUID().uuidString.lowercased()
        let hidden = try await b.createChannel(teamID: team, name: marker, displayName: marker, type: "P")
        var created: [String] = []
        var archived = false
        do {
            let root = try await b.sendPost(channelID: channel, message: "@\(me.username) \(marker)")
            created.append(root.id)
            let reply = try await b.sendPost(channelID: channel, message: "@\(me.username) \(marker) reply", rootID: root.id)
            created.append(reply.id)
            let broadcast = try await b.sendPost(channelID: channel, message: "@channel \(marker)")
            created.append(broadcast.id)
            let privatePost = try await b.sendPost(channelID: hidden.id, message: "@\(me.username) \(marker)")
            created.append(privatePost.id)
            let terms = try await workspace.postSender.recentMentionTerms()
            let peerTerms = try await peerSearch.recentMentionTerms()
            let peerIDs = try await peerSearch.recentMentions(terms: terms, page: 0, perPage: 100).order
            try #require(peerIDs.contains(privatePost.id))
            let mine = try await workspace.postSender.recentMentions(terms: terms, page: 0, perPage: 100)
            #expect(mine.order.contains(root.id) && mine.order.contains(reply.id))
            #expect(!mine.order.contains(privatePost.id) && !mine.order.contains(broadcast.id))
            let theirs = try await peerSearch.recentMentions(terms: peerTerms, page: 0, perPage: 100)
            #expect(Set(theirs.order).isDisjoint(with: created))
            #expect(try await a.recentMentionChannel(hidden.id) == .inaccessible)
            _ = try await b.addChannelMember(channelID: hidden.id, userID: me.id)
            _ = try await b.deleteChannel(id: hidden.id)
            archived = true
            let withArchived = try await workspace.postSender.recentMentions(terms: terms, page: 0, perPage: 20)
            #expect(withArchived.order.contains(privatePost.id))
            #expect(try await a.recentMentionChannel(hidden.id) == .archived(Room(hidden)))
            await workspace.reloadDirectory()
            #expect(await workspace.openPost(root.id))
            #expect(workspace.channelID == channel && workspace.threadID == nil && workspace.highlightedID == root.id)
            #expect(await workspace.openPost(reply.id))
            #expect(workspace.channelID == channel && workspace.threadID == root.id && workspace.highlightedID == reply.id)
        } catch {
            if archived { _ = try? await a.restoreChannel(id: hidden.id) }
            for id in created.reversed() { _ = try? await b.deletePost(id: id) }
            _ = try? await b.deleteChannel(id: hidden.id)
            throw error
        }
        if archived { _ = try await a.restoreChannel(id: hidden.id) }
        for id in created.reversed() { _ = try await b.deletePost(id: id) }
        _ = try await b.deleteChannel(id: hidden.id)
    }
}
