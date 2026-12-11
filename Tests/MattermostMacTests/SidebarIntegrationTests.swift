import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_URL"] != nil,
                "Use a disposable two-user Mattermost fixture."))
@MainActor
struct SidebarIntegrationTests {
    @Test func sidebarMembershipAndOrderSurviveReloadAndAnotherSession() async throws {
        let env = ProcessInfo.processInfo.environment
        let server = try Account.normalize(#require(env["MM_TEST_URL"]))
        try #require(server.host == "127.0.0.1" && server.scheme == "http")
        let team = try #require(env["MM_TEST_TEAM"])
        let token = try #require(env["MM_TEST_TOKEN_A"])
        let peer = try MattermostClient(serverURL: server, token: #require(env["MM_TEST_TOKEN_B"]))
        let transport = ServerTransport.session()
        let client = try MattermostClient(serverURL: server, token: token, urlSession: transport)
        let user = try await client.currentUser()
        let account = Account(server: server, userID: user.id, username: user.username)
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let first = Workspace(account: account, client: client, transport: transport, token: token,
                              storageRoot: root.appending(path: "first"))
        defer { first.stop(); try? FileManager.default.removeItem(at: root) }
        let secondTransport = ServerTransport.session()
        let secondClient = try MattermostClient(serverURL: server, token: token, urlSession: secondTransport)
        let second = Workspace(account: account, client: secondClient, transport: secondTransport, token: token,
                               storageRoot: root.appending(path: "second"))
        defer { second.stop() }

        let nonce = String(UUID().uuidString.lowercased().prefix(8))
        func create(_ name: String) async throws -> MattermostChannel {
            let slug = name.lowercased().replacingOccurrences(of: " ", with: "-")
            return try await client.createChannel(teamID: team, name: "sidebar-" + nonce + "-" + slug,
                                           displayName: name + " " + nonce, type: "O")
        }
        let zebra = try await create("Zebra")
        let archived = try await create("Archived")
        let alpha = try await create("Alpha")
        let beta = try await create("Beta")
        let source = try await client.createSidebarCategory(teamID: team, displayName: "Source " + nonce,
            channelIDs: [zebra.id, archived.id, alpha.id, beta.id], userID: user.id)
        let target = try await client.createSidebarCategory(teamID: team, displayName: "Target " + nonce, userID: user.id)
        _ = try await client.deleteChannel(id: archived.id)
        let order = try await client.sidebarCategoryOrder(teamID: team)
        let arranged = [target.id, source.id] + order.filter { $0 != source.id && $0 != target.id }
        try await client.updateSidebarCategoryOrder(teamID: team, order: arranged)

        await first.reloadDirectory()
        try #require(first.teamID == team)
        #expect(first.currentCategories?.map(\.id) == arranged)
        #expect(first.sidebarSections.first { $0.id == source.id }?.rooms.map(\.id) == [zebra.id, alpha.id, beta.id])
        let remoteSource = try #require(first.currentCategories?.first { $0.id == source.id })
        let remoteTarget = try #require(first.currentCategories?.first { $0.id == target.id })
        try #require(remoteSource.channelIds == [zebra.id, archived.id, alpha.id, beta.id])

        let remoteOnly = try await create("Remote only")
        _ = try await second.sidebarAPI.update(team: team, user: user.id,
            categories: [.init(remoteTarget, channels: [remoteOnly.id])])
        try #require(first.sidebarSections.first { $0.id == target.id }?.rooms.isEmpty == true)
        let room = try #require(first.rooms.first { $0.id == alpha.id })
        await first.reorderSidebarRoom(room, in: source.id, relativeTo: zebra.id, after: false, team: team)
        #expect(first.sidebarSections.first { $0.id == source.id }?.rooms.map(\.id) == [alpha.id, zebra.id, beta.id])
        #expect(first.currentCategories?.first { $0.id == source.id }?.channelIds == [alpha.id, zebra.id, archived.id, beta.id])

        await first.moveSidebarRoom(room, to: target.id, team: team)
        #expect(first.currentCategories?.first { $0.id == source.id }?.channelIds == [zebra.id, archived.id, beta.id])
        #expect(first.currentCategories?.first { $0.id == target.id }?.channelIds == [alpha.id, remoteOnly.id])

        let favorites = try #require(first.currentCategories?.first { $0.type == "favorites" })
        await first.moveSidebarRoom(room, to: favorites.id, team: team)
        await first.reloadDirectory()
        #expect(first.error == nil)
        #expect(first.sidebarSections.first { $0.id == source.id }?.rooms.map(\.id) == [zebra.id, beta.id])
        #expect(first.sidebarSections.first { $0.id == favorites.id }?.rooms.map(\.id).contains(alpha.id) == true)
        #expect(first.sidebarSections.first { $0.id == target.id }?.rooms.map(\.id) == [remoteOnly.id])

        await second.start()
        #expect(second.currentCategories?.map(\.id) == arranged)
        #expect(second.sidebarSections.first { $0.id == favorites.id }?.rooms.map(\.id).contains(alpha.id) == true)
        #expect(second.currentCategories?.first { $0.id == source.id }?.channelIds == [zebra.id, archived.id, beta.id])
        #expect(second.sidebarSections.first { $0.id == source.id }?.rooms.map(\.id) == [zebra.id, beta.id])
        #expect(try await peer.sidebarCategories(teamID: team).allSatisfy { !$0.channelIds.contains(alpha.id) })

        let deadline = ContinuousClock.now.advanced(by: .seconds(12))
        while second.connection != "Connected", ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(100))
        }
        try #require(second.connection == "Connected")
        let channels = try #require(first.currentCategories?.first { $0.type == "channels" })
        await first.moveSidebarRoom(room, to: channels.id, team: team)
        let syncDeadline = ContinuousClock.now.advanced(by: .seconds(12))
        while second.currentCategories?.first(where: { $0.id == channels.id })?.channelIds.contains(alpha.id) != true,
              ContinuousClock.now < syncDeadline {
            try await Task.sleep(for: .milliseconds(100))
        }
        #expect(second.currentCategories?.first { $0.id == channels.id }?.channelIds.contains(alpha.id) == true)
        #expect(second.currentCategories?.first { $0.id == favorites.id }?.channelIds.contains(alpha.id) == false)

        try await client.deleteSidebarCategory(teamID: team, categoryID: source.id, userID: user.id)
        try await client.deleteSidebarCategory(teamID: team, categoryID: target.id, userID: user.id)
        for channel in [zebra, alpha, beta, remoteOnly] { _ = try await client.deleteChannel(id: channel.id) }
    }
}
