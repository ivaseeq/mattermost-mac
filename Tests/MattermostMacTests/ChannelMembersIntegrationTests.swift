import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_URL"] != nil,
                "Set the disposable Mattermost fixture variables to run live tests."))
@MainActor
struct ChannelMembersIntegrationTests {
    @Test func searchAddAndRemovePrivateMemberWithServerPermissions() async throws {
        let environment = ProcessInfo.processInfo.environment
        let server = try Account.normalize(try #require(environment["MM_TEST_URL"]))
        try #require(["127.0.0.1", "localhost", "[::1]"].contains(server.host ?? ""))
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }

        func connect(_ variable: String) async throws -> Workspace {
            let token = try #require(environment[variable])
            let transport = ServerTransport.session()
            let client = try MattermostClient(serverURL: server, token: token, urlSession: transport)
            let user = try await client.currentUser()
            return Workspace(account: Account(server: server, userID: user.id, username: user.username),
                             client: client, transport: transport, token: token, storageRoot: directory)
        }

        let owner = try await connect("MM_TEST_TOKEN_A")
        let peer = try await connect("MM_TEST_TOKEN_B")
        defer { owner.stop(); peer.stop() }
        await owner.reloadDirectory()
        await peer.start()
        let fixtureChannel = try #require(environment["MM_TEST_CHANNEL"])
        let team = try #require(try await owner.client.channel(id: fixtureChannel).teamId)
        try await waitUntil("the second account to connect") { peer.connection == "Connected" }
        if owner.teamID != team { await owner.selectTeam(team) }
        if peer.teamID != team { await peer.selectTeam(team) }
        let slug = "members-" + UUID().uuidString.lowercased().prefix(8)
        let room = try await owner.createChannel(ChannelDraft(title: "Private roster " + slug, visibility: .invitation), team: team)
        let peerID = peer.account.userID
        let peerName = peer.account.username
        let ownerID = owner.account.userID

        let initial = try await owner.roster(in: room, matching: "")
        #expect(initial.entries.map(\.id) == [ownerID])
        #expect(initial.entries.first?.administrator == true)
        #expect(!peer.rooms.contains { $0.id == room.id })
        let candidates = try await owner.prospectiveMembers(in: room, matching: peerName)
        try #require(candidates.contains { $0.id == peerID })
        try await owner.addMember(peerID, to: room)

        try await waitUntil("the added private channel to appear for the second account") {
            peer.rooms.contains { $0.id == room.id }
        }
        await peer.select(room.id)
        let matching = try await owner.roster(in: room, matching: peerName)
        #expect(matching.entries.map(\.id) == [peerID])
        #expect(matching.entries.first?.administrator == false)
        #expect(!(try await owner.prospectiveMembers(in: room, matching: peerName)).contains { $0.id == peerID })

        let first = try await owner.client.sendPost(channelID: room.id, message: "Private fixture " + slug)
        await peer.select(room.id)
        #expect(peer.cached(room.id).contains { $0.id == first.id })
        // Some installations grant channel_user permission to manage members by default.
        // Enable this assertion on a disposable stand with that permission removed.
        if environment["MM_TEST_RESTRICT_MEMBER_MANAGEMENT"] == "1" {
            do {
                try await peer.removeMember(ownerID, from: room)
                Issue.record("The restricted member removed the channel administrator.")
            } catch let MattermostError.httpStatus(code, _) {
                #expect(code == 403)
            }
            #expect(peer.channelID == room.id)
            #expect(peer.cached(room.id).contains { $0.id == first.id })
        }
        #expect(try await owner.client.channelMember(channelID: room.id).userId == ownerID)
        try await owner.removeMember(peerID, from: room)

        try await waitUntil("the removed private channel to disappear for the second account") {
            peer.channelID != room.id && !peer.rooms.contains { $0.id == room.id }
        }
        #expect(peer.cached(room.id).isEmpty)
        #expect(peer.messages.allSatisfy { $0.channel != room.id })
        #expect(peer.store.load(String.self, key: "channel") != room.id)
        let remaining = try await owner.roster(in: room, matching: "")
        #expect(remaining.entries.map(\.id) == [ownerID])
        do {
            _ = try await peer.client.posts(channelID: room.id)
            Issue.record("The removed account could still read the private channel.")
        } catch let MattermostError.httpStatus(code, _) {
            #expect([403, 404].contains(code))
        }
        _ = try await owner.client.deleteChannel(id: room.id)
    }

    private func waitUntil(_ description: String, condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now.advanced(by: .seconds(15))
        while !condition() {
            guard ContinuousClock.now < deadline else { throw ClientError("Timed out waiting for " + description) }
            try await Task.sleep(for: .milliseconds(100))
        }
    }
}
