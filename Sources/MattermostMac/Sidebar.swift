import Foundation
import MattermostSwift

struct SidebarAPI: Sendable {
    let server: URL
    let token: String
    let transport: URLSession
    private struct Failure: Decodable { let message: String? }

    // The pinned SDK's channel type omits last_post_at, which is needed for recent sorting.
    struct JoinedChannel: Decodable, Sendable {
        let channel: MattermostChannel
        let activity: Int64

        private enum CodingKeys: String, CodingKey { case lastPostAt }

        init(from decoder: Decoder) throws {
            channel = try MattermostChannel(from: decoder)
            let fields = try decoder.container(keyedBy: CodingKeys.self)
            activity = max(try fields.decodeIfPresent(Int64.self, forKey: .lastPostAt) ?? 0, channel.createAt ?? 0)
        }
    }

    struct CategoryUpdate: Encodable {
        let id: String
        let userId: String?
        let teamId: String?
        let displayName: String
        let type: String
        let sortOrder: Int?
        let channelIds: [String]
        let sorting: String?
        let muted: Bool?
        let collapsed: Bool?

        init(_ category: MattermostSidebarCategory, channels: [String], sorting: String? = nil) {
            id = category.id
            userId = category.userId
            teamId = category.teamId
            displayName = category.displayName
            type = category.type
            sortOrder = category.sortOrder
            channelIds = channels
            self.sorting = sorting ?? category.sorting
            muted = category.muted
            collapsed = category.collapsed
        }
    }

    func joinedChannels() async throws -> [JoinedChannel] {
        try await send(URLRequest(url: server.appending(path: "api/v4/users/me/channels")))
    }

    func update(team: String, user: String, categories: [CategoryUpdate]) async throws -> [MattermostSidebarCategory] {
        var request = URLRequest(url: server.appending(path: "api/v4/users/\(user)/teams/\(team)/channels/categories"))
        request.httpMethod = "PUT"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        request.httpBody = try encoder.encode(categories)
        return try await send(request)
    }

    private func send<Value: Decodable>(_ request: URLRequest) async throws -> Value {
        var request = request
        request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        let (data, response) = try await transport.data(for: request)
        guard let response = response as? HTTPURLResponse else { throw MattermostError.invalidHTTPResponse }
        guard (200..<300).contains(response.statusCode) else {
            let failure = try? JSONDecoder().decode(Failure.self, from: data)
            throw MattermostError.httpStatus(code: response.statusCode, message: failure?.message)
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Value.self, from: data)
    }
}

struct SidebarSection: Identifiable {
    let id: String
    let title: String
    var rooms: [Room]
}

extension MattermostSidebarCategory {
    var sidebarTitle: String {
        switch type {
        case "favorites": "Favorites"
        case "channels": "Channels"
        case "direct_messages": "Direct messages"
        default: displayName
        }
    }

    var canReorderChannels: Bool {
        sorting == "manual" || (type != "direct_messages" && (sorting ?? "").isEmpty)
    }

    func accepts(_ room: Room) -> Bool {
        switch type {
        case "favorites", "custom": true
        case "channels": !room.direct
        case "direct_messages": room.direct
        default: false
        }
    }
}

extension Workspace {
    var currentCategories: [MattermostSidebarCategory]? { sidebarCategories[teamID] }

    var sidebarSections: [SidebarSection] {
        sections(for: currentCategories ?? [], rooms: visibleRooms)
    }

    func sections(for categories: [MattermostSidebarCategory], rooms: [Room]) -> [SidebarSection] {
        let byID = Dictionary(rooms.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        var assigned = Set<String>()
        var sections = categories.map { category in
            let members = category.channelIds.compactMap { id -> Room? in
                guard let room = byID[id], assigned.insert(id).inserted else { return nil }
                return room
            }
            return SidebarSection(id: category.id, title: category.sidebarTitle, rooms: sort(members, in: category))
        }
        // A new or reopened conversation can arrive before its matching category update.
        let unassigned = rooms.filter { !assigned.contains($0.id) }
        for type in ["channels", "direct_messages"] {
            let remaining = unassigned.filter { $0.direct == (type == "direct_messages") }
            guard !remaining.isEmpty else { continue }
            if let index = categories.firstIndex(where: { $0.type == type }) {
                let category = categories[index]
                sections[index].rooms = sort(sections[index].rooms + alphabetized(remaining), in: category)
            } else {
                let title = type == "channels" ? "Channels" : "Direct messages"
                sections.append(SidebarSection(id: type, title: title, rooms: alphabetized(remaining)))
            }
        }
        return sections
    }

    private func alphabetized(_ rooms: [Room]) -> [Room] {
        rooms.sorted { first, second in
            let comparison = title(first).compare(title(second), options: [.caseInsensitive, .numeric], locale: .current)
            return comparison == .orderedSame ? first.id < second.id : comparison == .orderedAscending
        }
    }

    private func sort(_ rooms: [Room], in category: MattermostSidebarCategory) -> [Room] {
        switch category.sorting ?? "" {
        case "", "alpha": return alphabetized(rooms)
        case "recent":
            return rooms.sorted { sidebarActivity[$0.id, default: 0] > sidebarActivity[$1.id, default: 0] }
        default: return rooms
        }
    }

    func refreshSidebar(for team: String) async {
        guard active, !team.isEmpty, editingSidebarTeam != team else { return }
        let request = UUID()
        sidebarRequests[team] = request
        do {
            let categories = try await client.sidebarCategories(teamID: team)
            guard active, !Task.isCancelled, sidebarRequests[team] == request else { return }
            sidebarCategories[team] = categories
        } catch {
            guard sidebarRequests[team] == request else { return }
            if case MattermostError.httpStatus(code: 404, message: _) = error { return }
            handle(error)
        }
    }

    func moveSidebarRoom(_ room: Room, to destinationID: String, team: String) async {
        await updateSidebar(team: team) { categories in
            guard self.visibleRooms.contains(where: { $0.id == room.id }),
                  let destination = categories.first(where: { $0.id == destinationID && $0.accepts(room) })
            else { throw ClientError("The conversation or destination category is no longer available.") }
            guard !destination.channelIds.contains(room.id) else { return [] }
            let sources = categories.filter { $0.id != destination.id && $0.accepts(room) && $0.channelIds.contains(room.id) }
            return [SidebarAPI.CategoryUpdate(destination, channels: [room.id] + destination.channelIds)]
                + sources.map { SidebarAPI.CategoryUpdate($0, channels: $0.channelIds.filter { $0 != room.id }) }
        }
    }

    func reorderSidebarRoom(_ room: Room, in categoryID: String, relativeTo anchor: String, after: Bool, team: String) async {
        await updateSidebar(team: team) { categories in
            guard let category = categories.first(where: { $0.id == categoryID && $0.canReorderChannels }),
                  room.id != anchor,
                  category.channelIds.contains(room.id), category.channelIds.contains(anchor)
            else { throw ClientError("The category changed. Check the sidebar and try again.") }

            var channels = category.channelIds
            if (category.sorting ?? "").isEmpty {
                // Turn the currently displayed alphabetical order into manual order while keeping
                // entries missing from the local directory in their existing slots.
                let byID = Dictionary(self.visibleRooms.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
                var sorted = self.alphabetized(channels.compactMap { byID[$0] }).map(\.id).makeIterator()
                channels = channels.map { byID[$0] == nil ? $0 : sorted.next() ?? $0 }
            }
            channels.removeAll { $0 == room.id }
            guard let index = channels.firstIndex(of: anchor) else { return [] }
            channels.insert(room.id, at: index + (after ? 1 : 0))
            return [SidebarAPI.CategoryUpdate(category, channels: channels, sorting: "manual")]
        }
    }

    private func updateSidebar(team: String, changes: ([MattermostSidebarCategory]) throws -> [SidebarAPI.CategoryUpdate]) async {
        guard active, !team.isEmpty, team == teamID, editingSidebarTeam == nil else { return }
        editingSidebarTeam = team
        sidebarRequests[team] = nil
        do {
            let current = try await client.sidebarCategories(teamID: team)
            try Task.checkCancellation()
            guard active, team == teamID else { throw CancellationError() }
            let updates = try changes(current)
            if !updates.isEmpty { _ = try await sidebarAPI.update(team: team, user: account.userID, categories: updates) }
        } catch { handle(error) }
        editingSidebarTeam = nil
        // Refresh even after a transport error: the server may already have committed the change.
        await refreshSidebar(for: team)
    }
}
