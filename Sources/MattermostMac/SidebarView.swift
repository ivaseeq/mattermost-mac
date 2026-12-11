import MattermostSwift
import SwiftUI

struct SidebarConversations: View {
    @ObservedObject var workspace: Workspace
    let unreadOnly: Bool

    var body: some View {
        let sections = workspace.sidebarSections
        let team = workspace.teamID
        let categories = workspace.currentCategories ?? []
        VStack(alignment: .leading, spacing: 0) {
            List(selection: Binding(get: { workspace.channelID }, set: { id in
                guard let id, id != workspace.channelID else { return }
                Task { await workspace.select(id) }
            })) {
                if unreadOnly, let room = workspace.room, !includes(room) {
                    Section("Current conversation") { row(room, sections: sections, categories: categories, team: team) }
                }
                if unreadOnly && !workspace.visibleRooms.contains(where: includes) {
                    Text("No unread conversations").font(.callout).foregroundStyle(.secondary)
                }
                ForEach(sections) { section in
                    let rooms = section.rooms.filter(includes)
                    if !rooms.isEmpty {
                        Section(section.title) {
                            ForEach(rooms) { room in row(room, sections: sections, categories: categories, team: team) }
                        }
                    }
                }
            }
            if let room = workspace.room, !categories.isEmpty {
                Menu {
                    actions(room, sections: sections, categories: categories, team: team)
                } label: {
                    Label("Organize Conversation", systemImage: "folder")
                }
                .accessibilityIdentifier("sidebar-conversation-options")
                .menuStyle(.borderlessButton)
                .padding(.horizontal, 12).padding(.vertical, 6)
            }
        }
        .task(id: team) {
            if workspace.currentCategories == nil { await workspace.refreshSidebar(for: team) }
        }
    }

    private func includes(_ room: Room) -> Bool {
        !unreadOnly || workspace.unread[room.id, default: 0] > 0
    }

    private func row(_ room: Room, sections: [SidebarSection], categories: [MattermostSidebarCategory], team: String) -> some View {
        HStack {
            Label(workspace.title(room), systemImage: room.icon)
            if workspace.drafts[room.id] != nil || !(workspace.attachments[room.id] ?? []).isEmpty {
                Image(systemName: "pencil").font(.caption).foregroundStyle(.secondary)
                    .accessibilityLabel("Unsent draft").help("Unsent draft")
            }
        }
        .badge(workspace.unread[room.id, default: 0])
        .accessibilityIdentifier("room-" + room.id)
        .tag(room.id)
        .contextMenu {
            actions(room, sections: sections, categories: categories, team: team)
        }
    }

    @ViewBuilder
    private func actions(_ room: Room, sections: [SidebarSection], categories: [MattermostSidebarCategory], team: String) -> some View {
        let section = sections.first { $0.rooms.contains { $0.id == room.id } }
        let current = categories.first { $0.id == section?.id }
        let favorites = categories.first { $0.type == "favorites" }
        let defaultType = room.direct ? "direct_messages" : "channels"
        let destinations = categories.filter { $0.id != current?.id && $0.accepts(room) }
        let busy = workspace.editingSidebarTeam != nil
        if let favorites, current?.id != favorites.id {
            Button("Add to Favorites", systemImage: "star") {
                Task { await workspace.moveSidebarRoom(room, to: favorites.id, team: team) }
            }.disabled(busy)
        } else if let favorites, current?.id == favorites.id,
                  let normal = categories.first(where: { $0.type == defaultType }) {
            Button("Remove from Favorites", systemImage: "star.slash") {
                Task { await workspace.moveSidebarRoom(room, to: normal.id, team: team) }
            }.disabled(busy)
        }
        if !destinations.isEmpty {
            Menu("Move to Category", systemImage: "folder") {
                ForEach(destinations) { destination in
                    Button(destination.sidebarTitle) {
                        Task { await workspace.moveSidebarRoom(room, to: destination.id, team: team) }
                    }
                }
            }.disabled(busy)
        }
        if let section, let current, current.canReorderChannels,
           let index = section.rooms.firstIndex(where: { $0.id == room.id }),
           current.channelIds.contains(room.id) {
            if index > 0 {
                let anchor = section.rooms[index - 1].id
                Button("Move Up", systemImage: "arrow.up") {
                    Task { await workspace.reorderSidebarRoom(room, in: current.id, relativeTo: anchor, after: false, team: team) }
                }.disabled(busy || !current.channelIds.contains(anchor))
            }
            if index + 1 < section.rooms.count {
                let anchor = section.rooms[index + 1].id
                Button("Move Down", systemImage: "arrow.down") {
                    Task { await workspace.reorderSidebarRoom(room, in: current.id, relativeTo: anchor, after: true, team: team) }
                }.disabled(busy || !current.channelIds.contains(anchor))
            }
        }
    }
}
