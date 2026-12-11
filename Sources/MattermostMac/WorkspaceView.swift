import AppKit
import SwiftUI
import MattermostSwift

enum Panel: Identifiable {
    case search, switcher, people, link
    case browseChannels(Team), createChannel(Team), channelMembers(Room)
    case edit(Message), react(Message), delete(Message), pins(Room)

    var id: String {
        switch self {
        case .channelMembers(let room): "members-" + room.id
        case .browseChannels(let team): "browse-" + team.id
        case .createChannel(let team): "create-" + team.id
        case .search: "search"
        case .switcher: "switch"
        case .people: "people"
        case .link: "link"
        case .pins(let room): "pins-" + room.id
        case .edit(let post): "edit" + post.id
        case .react(let post): "react" + post.id
        case .delete(let post): "delete" + post.id
        }
    }
}

struct WorkspaceView: View {
    @ObservedObject var workspace: Workspace
    let signOut: () -> Void
    @State private var panel: Panel?
    @State private var jumpToLatest = 0
    @State private var unreadOnly = false

    var body: some View {
        NavigationSplitView {
            VStack(alignment: .leading, spacing: 0) {
                Picker("Team", selection: Binding(get: { workspace.teamID }, set: { id in Task { await workspace.selectTeam(id) } })) {
                    ForEach(workspace.teams) { team in Text(team.title).tag(team.id) }
                }.labelsHidden().accessibilityLabel("Team").padding()
                Divider()
                Picker("Conversations", selection: $unreadOnly) {
                    Text("All").tag(false)
                    Text("Unread").tag(true)
                }
                .pickerStyle(.segmented).labelsHidden().accessibilityLabel("Conversation filter")
                .padding(.horizontal, 10).padding(.vertical, 6)
                if let team = workspace.teams.first(where: { $0.id == workspace.teamID }) {
                    HStack {
                        Button { panel = .browseChannels(team) } label: {
                            Label("Browse Channels", systemImage: "rectangle.stack")
                        }.accessibilityIdentifier("browse-channels")
                        Spacer()
                        Button { panel = .createChannel(team) } label: { Image(systemName: "plus") }
                            .accessibilityLabel("Create Channel").help("Create channel")
                            .accessibilityIdentifier("create-channel")
                    }.buttonStyle(.borderless).padding(.horizontal, 14).padding(.vertical, 4)
                }
                let rooms = workspace.visibleRooms.filter { !unreadOnly || workspace.unread[$0.id, default: 0] > 0 }
                List(selection: Binding(get: { workspace.channelID }, set: { id in
                    guard let id, id != workspace.channelID else { return }
                    Task { await workspace.select(id) }
                })) {
                    if unreadOnly, let room = workspace.room, !rooms.contains(where: { $0.id == room.id }) {
                        Section("Current conversation") { roomLabel(room) }
                    }
                    if unreadOnly && rooms.isEmpty {
                        Text("No unread conversations").font(.callout).foregroundStyle(.secondary)
                    }
                    roomSection("Channels", rooms: rooms.filter { !$0.direct })
                    roomSection("Direct messages", rooms: rooms.filter(\.direct))
                }
                Divider()
                Menu {
                    Button("New Direct Message…") { panel = .people }
                    Button("Open Mattermost Link…") { panel = .link }
                    if let team = workspace.teams.first(where: { $0.id == workspace.teamID }), let room = workspace.room {
                        Button("Open Conversation in Browser") {
                            let path = room.direct
                                ? workspace.messages.last.map { team.name + "/pl/" + $0.id } ?? team.name
                                : team.name + "/channels/" + room.name
                            NSWorkspace.shared.open(workspace.account.server.appending(path: path))
                        }
                    }
                    Button("Enable Notifications") { Task { await workspace.enableNotifications() } }
                    Button("Refresh Workspace") { Task { await workspace.reloadDirectory() } }
                    Divider()
                    Button("Sign Out", role: .destructive, action: signOut)
                } label: {
                    HStack {
                        Image(systemName: "person.crop.circle")
                        VStack(alignment: .leading) {
                            Text(workspace.account.username)
                            Text(workspace.connection).font(.caption).foregroundStyle(.secondary)
                        }
                        Spacer()
                    }.padding(.vertical, 3)
                }.menuStyle(.borderlessButton).padding(12)
            }.navigationSplitViewColumnWidth(min: 175, ideal: 225, max: 300)
        } detail: {
            if let room = workspace.room {
                HSplitView {
                    VStack(spacing: 0) {
                        if workspace.hasEarlier && !workspace.messages.isEmpty {
                            Button(workspace.fetchingEarlier ? "Loading…" : workspace.hasIntervening ? "Load Messages Between Saved History and Latest" : "Load Earlier Messages") {
                                Task { await workspace.earlier() }
                            }.buttonStyle(.link).font(.caption).padding(5).disabled(workspace.fetchingEarlier)
                        }
                        if workspace.messages.allSatisfy(\.deleted) {
                            if workspace.loading { ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity) }
                            else { ContentUnavailableView("No messages yet", systemImage: "bubble.left") }
                        } else {
                            Timeline(channel: room.id, rows: workspace.messages.filter { !$0.deleted },
                                     names: workspace.names, currentUser: workspace.account.userID,
                                     highlighted: workspace.highlightedID, action: act,
                                     onBottom: { bottom in
                                         workspace.atBottom = bottom
                                         workspace.scheduleReceipt()
                                     }, previews: workspace.previews, formatter: workspace.formatter, positions: workspace.positions, jumpToLatest: jumpToLatest)
                                .overlay(alignment: .bottomTrailing) {
                                    if !workspace.atBottom {
                                        Button { jumpToLatest += 1 } label: {
                                            Label("Jump to latest", systemImage: "arrow.down")
                                        }
                                        .controlSize(.small).padding(10)
                                    }
                                }
                        }
                        Divider()
                        Composer(workspace: workspace, channel: room.id, root: nil).id(room.id)
                    }.frame(minWidth: 280, maxWidth: .infinity)
                    if let root = workspace.threadID {
                        VStack(spacing: 0) {
                            HStack {
                                Text("Thread").font(.headline)
                                Spacer()
                                Button { workspace.closeThread() } label: { Image(systemName: "xmark") }
                                    .buttonStyle(.borderless).accessibilityLabel("Close thread").keyboardShortcut(.cancelAction)
                            }.padding()
                            Divider()
                            Timeline(channel: root, rows: workspace.thread.filter { !$0.deleted },
                                     names: workspace.names, currentUser: workspace.account.userID,
                                     highlighted: workspace.highlightedID, action: act, onBottom: { _ in },
                                     previews: workspace.previews, formatter: workspace.formatter)
                            Composer(workspace: workspace, channel: room.id, root: root).id(root)
                        }.frame(minWidth: 280, idealWidth: 320, maxWidth: 370)
                    }
                }
                .navigationTitle(workspace.title(room))
            } else {
                ContentUnavailableView("Select a channel", systemImage: "bubble.left.and.bubble.right")
            }
        }
        .toolbar {
            if let room = workspace.room {
                if !room.direct {
                    Button { panel = .channelMembers(room) } label: {
                        Label("Channel Members", systemImage: "person.2")
                    }.help("View and manage channel members").accessibilityIdentifier("channel-members")
                }
                Button { panel = .pins(room) } label: { Label("Pinned Messages", systemImage: "pin") }.help("Pinned messages in this conversation")
            }
            Button { panel = .people } label: { Label("New Direct Message", systemImage: "square.and.pencil") }
            Button { panel = .search } label: { Label("Search Messages", systemImage: "magnifyingglass") }
        }
        .environment(\.openURL, OpenURLAction { url in
            if DeepLink(url, server: workspace.account.server) != nil {
                Task { await workspace.openLink(url) }
                return .handled
            }
            return ["http", "https", "mailto"].contains(url.scheme?.lowercased() ?? "") ? .systemAction : .discarded
        })
        .background(ReadingWindowObserver(workspace: workspace).frame(width: 0, height: 0))
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didChangeOcclusionStateNotification)) { note in
            if note.object as? NSWindow === workspace.readingWindow { workspace.scheduleReceipt() }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didEndSheetNotification)) { note in
            if note.object as? NSWindow === workspace.readingWindow { workspace.scheduleReceipt() }
        }
        .sheet(item: $panel) { panel in WorkspacePanel(workspace: workspace, panel: panel) }
        .alert("Mattermost", isPresented: Binding(get: { workspace.error != nil || workspace.note != nil },
            set: { if !$0 { workspace.error = nil; workspace.note = nil } })) {
                Button("OK") { workspace.error = nil; workspace.note = nil }
            } message: { Text(workspace.error ?? workspace.note ?? "") }
        .onReceive(NotificationCenter.default.publisher(for: .searchMessages)) { _ in panel = .search }
        .onReceive(NotificationCenter.default.publisher(for: .chooseRoom)) { _ in panel = .switcher }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in workspace.resume() }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didBecomeKeyNotification)) { _ in workspace.scheduleReceipt() }
    }

    @ViewBuilder
    private func roomSection(_ title: String, rooms: [Room]) -> some View {
        if !rooms.isEmpty {
            Section(title) {
                ForEach(rooms.sorted { workspace.title($0).localizedStandardCompare(workspace.title($1)) == .orderedAscending }) {
                    roomLabel($0)
                }
            }
        }
    }

    private func roomLabel(_ room: Room) -> some View {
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
    }

    func act(_ message: Message, _ action: MessageAction) {
        switch action {
        case .thread: Task { await workspace.openThread(message.threadID) }
        case .pin: Task { await workspace.setPinned(message, pinned: message.pinned != true) }
        case .edit: panel = .edit(message)
        case .delete: panel = .delete(message)
        case .react: panel = .react(message)
        case .copyLink:
            if let team = workspace.teams.first(where: { $0.id == workspace.teamID }) {
                let url = workspace.account.server.appending(path: team.name + "/pl/" + message.id)
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(url.absoluteString, forType: .string)
            }
        case .download(let id): Task { await download(id) }
        }
    }

    func download(_ id: String) async {
        do {
            let info = try await workspace.client.fileInfo(id: id)
            let panel = NSSavePanel()
            panel.nameFieldStringValue = URL(fileURLWithPath: info.name).lastPathComponent
            guard panel.runModal() == .OK, let url = panel.url else { return }
            let data = try await workspace.client.downloadFile(id: id)
            try await Task.detached { try data.write(to: url, options: .atomic) }.value
        } catch { workspace.error = error.localizedDescription }
    }
}

private struct ReadingWindowObserver: NSViewRepresentable {
    let workspace: Workspace

    final class Observer: NSView {
        weak var workspace: Workspace?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            workspace?.readingWindow = window
        }
    }

    func makeNSView(context: Context) -> Observer {
        let observer = Observer()
        observer.workspace = workspace
        return observer
    }
    func updateNSView(_ view: Observer, context: Context) {
        view.workspace = workspace
        workspace.readingWindow = view.window
    }
}
