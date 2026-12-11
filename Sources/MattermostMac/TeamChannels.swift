import Foundation
import MattermostSwift

enum ChannelVisibility: String, CaseIterable {
    case open = "Public"
    case invitation = "Private"
    var channelType: String { self == .open ? "O" : "P" }
}

struct ChannelDraft {
    var title = ""
    var address = ""
    var visibility = ChannelVisibility.open

    var displayName: String { title.trimmingCharacters(in: .whitespacesAndNewlines) }
    var name: String {
        let explicit = address.trimmingCharacters(in: .whitespacesAndNewlines)
        return explicit.isEmpty ? Self.suggestedName(displayName) : explicit
    }

    static func suggestedName(_ title: String) -> String {
        let latin = (title.applyingTransform(.toLatin, reverse: false) ?? title)
            .folding(options: .diacriticInsensitive, locale: Locale(identifier: "en_US_POSIX")).lowercased()
        let words = latin.components(separatedBy: CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyz0123456789").inverted)
        return String(words.filter { !$0.isEmpty }.joined(separator: "-").prefix(64))
    }

    var validation: String? {
        if displayName.isEmpty { return "Enter a channel display name." }
        if displayName.unicodeScalars.count > 64 { return "Use up to 64 characters for the display name." }
        let letters = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyz0123456789")
        let allowed = letters.union(CharacterSet(charactersIn: "-_"))
        guard let first = name.unicodeScalars.first, letters.contains(first), name.utf8.count <= 64,
              name.unicodeScalars.allSatisfy(allowed.contains) else {
            return "Use up to 64 lowercase letters, numbers, hyphens or underscores in the channel URL. Start with a letter or number."
        }
        return nil
    }
}

struct ChannelPage {
    let rooms: [Room]
    let hasMore: Bool
}

extension Workspace {
    private func checkChannelTeam(_ team: String) throws {
        try Task.checkCancellation()
        guard active, !team.isEmpty, teamID == team else { throw CancellationError() }
    }

    func publicChannels(team: String, term: String, page: Int = 0) async throws -> ChannelPage {
        try checkChannelTeam(team)
        let query = term.trimmingCharacters(in: .whitespacesAndNewlines)
        let result: [MattermostChannel]
        let pageSize = 60
        if query.isEmpty {
            result = try await client.publicChannels(teamID: team, page: page, perPage: pageSize)
        } else {
            result = try await client.searchTeamChannels(teamID: team, term: query)
        }
        try checkChannelTeam(team)
        return ChannelPage(rooms: result.filter { $0.teamId == team && $0.type == "O" && !$0.isDeleted }.map(Room.init),
                           hasMore: query.isEmpty && result.count == pageSize)
    }

    func joinChannel(_ channel: Room, team: String) async throws {
        try checkChannelTeam(team)
        guard channel.team == team, channel.type == "O" else {
            throw ClientError("Only public channels in this team can be joined here.")
        }
        do {
            _ = try await client.addChannelMember(channelID: channel.id, userID: account.userID)
        } catch {
            // A server may have committed the join before the response was lost.
            if case MattermostError.httpStatus(code: 401, message: _) = error { throw error }
            try checkChannelTeam(team)
            guard let member = try? await client.channelMember(channelID: channel.id),
                  member.userId == account.userID else { throw error }
        }
        try await openJoinedChannel(channel, team: team)
    }

    @discardableResult
    func createChannel(_ draft: ChannelDraft, team: String) async throws -> Room {
        try checkChannelTeam(team)
        if let issue = draft.validation { throw ClientError(issue) }
        // Reusing the same team and URL name keeps retries from creating a second channel.
        let channel: Room
        do {
            channel = Room(try await client.createChannel(teamID: team, name: draft.name,
                           displayName: draft.displayName, type: draft.visibility.channelType))
        } catch {
            // A prior attempt might have succeeded. Refresh membership so the user
            // can explicitly open a channel that already owns this URL.
            if case MattermostError.httpStatus(code: 401, message: _) = error { throw error }
            if case MattermostError.httpStatus(code: 403, message: _) = error { throw error }
            await reloadDirectory()
            throw error
        }
        try await openJoinedChannel(channel, team: team)
        return channel
    }

    func openJoinedChannel(_ channel: Room, team: String) async throws {
        await reloadDirectory()
        try checkChannelTeam(team)
        guard channel.team == team, rooms.contains(where: { $0.id == channel.id && $0.team == team }) else {
            throw ClientError("Membership could not be confirmed. Refresh the channel directory to try again.")
        }
        await select(channel.id)
        try checkChannelTeam(team)
    }
}
