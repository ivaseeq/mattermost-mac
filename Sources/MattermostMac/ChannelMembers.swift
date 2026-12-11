import Foundation
import MattermostSwift

struct ChannelRosterEntry: Identifiable {
    let user: MattermostUser
    let administrator: Bool
    var id: String { user.id }

    var fullName: String {
        [user.firstName, user.lastName].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " ")
    }
}

struct ChannelRosterPage {
    let entries: [ChannelRosterEntry]
    let hasMore: Bool
}

extension Workspace {
    func canViewChannelMembers(_ room: Room) -> Bool {
        active && !room.direct && !revoked.contains(room.id) && channelID == room.id
            && teamID == room.team && rooms.contains(where: { $0.id == room.id })
    }

    private func checkRosterChannel(_ room: Room) throws {
        try Task.checkCancellation()
        guard canViewChannelMembers(room) else { throw CancellationError() }
    }

    func roster(in room: Room, matching query: String, page: Int = 0) async throws -> ChannelRosterPage {
        try checkRosterChannel(room)
        let pageSize = 60
        let users: [MattermostUser]
        if query.isEmpty {
            users = try await client.users(channelID: room.id, page: page, perPage: pageSize)
        } else {
            users = try await client.searchUsers(term: query, teamID: room.team, inChannelID: room.id, limit: pageSize)
        }
        try checkRosterChannel(room)
        guard !users.isEmpty else { return ChannelRosterPage(entries: [], hasMore: false) }
        let memberships = try await client.channelMembers(channelID: room.id, userIDs: users.map(\.id))
        try checkRosterChannel(room)
        let members = Dictionary(memberships.map { ($0.userId, $0) }, uniquingKeysWith: { current, _ in current })
        let entries = users.compactMap { user -> ChannelRosterEntry? in
            guard let membership = members[user.id] else { return nil }
            let roles = membership.roles?.split(separator: " ") ?? []
            return ChannelRosterEntry(user: user, administrator: roles.contains("channel_admin"))
        }
        return ChannelRosterPage(entries: entries, hasMore: query.isEmpty && users.count == pageSize)
    }

    func prospectiveMembers(in room: Room, matching query: String) async throws -> [ChannelRosterEntry] {
        try checkRosterChannel(room)
        guard !query.isEmpty else { return [] }
        let users = try await client.searchUsers(term: query, teamID: room.team, notInChannelID: room.id, limit: 60)
        try checkRosterChannel(room)
        return users.filter { $0.id != account.userID }.map { ChannelRosterEntry(user: $0, administrator: false) }
    }

    func addMember(_ id: String, to room: Room) async throws {
        try checkRosterChannel(room)
        // Mattermost evaluates the team's configured permissions on every write.
        _ = try await client.addChannelMember(channelID: room.id, userID: id)
        try checkRosterChannel(room)
    }

    func removeMember(_ id: String, from room: Room) async throws {
        try checkRosterChannel(room)
        guard id != account.userID else { throw ClientError("You can only remove other members here.") }
        _ = try await client.removeChannelMember(channelID: room.id, userID: id)
        try checkRosterChannel(room)
    }
}
