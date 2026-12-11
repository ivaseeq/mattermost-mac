import MattermostSwift
import SwiftUI

struct WorkspacePanel: View {
    @ObservedObject var workspace: Workspace
    let panel: Panel
    @Environment(\.dismiss) private var dismiss
    @State private var query = ""
    @State private var results: [Message] = []
    @State private var people: [MattermostUser] = []
    @State private var recipients: [MattermostUser] = []
    @State private var loadingReactions = true
    @State private var reactions: [MattermostReaction] = []
    @State private var busy = false
    @State private var error: String?
    @State private var searched = false
    @State private var actionTask: Task<Void, Never>?
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text(title).font(.title2.weight(.semibold))
                Spacer()
                Button("Close") { dismiss() }.keyboardShortcut(.cancelAction).disabled(channelTeam != nil && busy)
            }
            switch panel {
            case .channelMembers(let room):
                ChannelMembersView(workspace: workspace, room: room)
            case .browseChannels(let team):
                ChannelDirectoryView(workspace: workspace, team: team, busy: busy) { room, joined in
                    perform {
                        if joined { try await workspace.openJoinedChannel(room, team: team.id) }
                        else { try await workspace.joinChannel(room, team: team.id) }
                    }
                }
            case .createChannel(let team):
                CreateChannelView(workspace: workspace, team: team, busy: busy, open: { room in
                    perform { try await workspace.openJoinedChannel(room, team: team.id) }
                }) { draft in
                    perform { _ = try await workspace.createChannel(draft, team: team.id) }
                }
            case .search, .people:
                HStack {
                    TextField("Search", text: $query).focused($focused).onSubmit(search)
                    Button("Search", action: search).disabled(busy || query.isEmpty)
                }
                if busy { ProgressView().controlSize(.small) }
                if searched && !busy && results.isEmpty && people.isEmpty { Text("No results").foregroundStyle(.secondary) }
                if case .people = panel, !recipients.isEmpty {
                    HStack {
                        Text(recipients.map { "@" + $0.username }.joined(separator: ", ")).lineLimit(2)
                        Spacer()
                        Button("Open Conversation") { openConversation(recipients) }.disabled(busy)
                    }
                }
                List {
                    ForEach(results) { post in
                        Button {
                            dismiss()
                            Task { await workspace.jump(to: post) }
                        } label: {
                            VStack(alignment: .leading, spacing: 3) {
                                HStack {
                                    Text(workspace.names[post.user] ?? "Message").font(.headline)
                                    if let room = workspace.rooms.first(where: { $0.id == post.channel }) {
                                        Label(workspace.title(room), systemImage: room.icon).lineLimit(1)
                                    }
                                    Spacer()
                                    Text(post.date.formatted(date: .abbreviated, time: .shortened))
                                }.font(.caption).foregroundStyle(.secondary)
                                Text(post.body.isEmpty ? "Attachment" : post.body).lineLimit(3)
                            }
                        }.buttonStyle(.plain)
                    }
                    ForEach(people) { user in
                        Button {
                            if recipients.contains(where: { $0.id == user.id }) {
                                recipients.removeAll { $0.id == user.id }
                            } else { recipients.append(user) }
                        } label: {
                            Label("@" + user.username, systemImage: recipients.contains { $0.id == user.id } ? "checkmark.circle.fill" : "circle")
                        }.buttonStyle(.plain)
                    }
                }.frame(height: 280)
            case .switcher:
                ConversationSwitcher(workspace: workspace, openRoom: { room in
                    dismiss()
                    Task { await workspace.select(room.id) }
                }, openPerson: { openConversation([$0]) }, cancel: { dismiss() })
                .disabled(busy)
            case .pins(let room):
                Text(workspace.title(room)).foregroundStyle(.secondary)
                if busy { ProgressView().controlSize(.small) }
                else if searched && results.isEmpty && error == nil {
                    ContentUnavailableView("No pinned messages", systemImage: "pin",
                        description: Text("Choose Pin to Channel from a message’s actions to keep it here for everyone in the conversation."))
                }
                if workspace.rooms.contains(where: { $0.id == room.id }) && !results.isEmpty {
                    List(results) { post in
                        Button {
                            dismiss()
                            Task { await workspace.openPost(post.id) }
                        } label: {
                            VStack(alignment: .leading) {
                                Text(workspace.names[post.user] ?? "Message").font(.headline)
                                Text(post.body.isEmpty ? "Attachment" : post.body).lineLimit(3)
                            }
                        }.buttonStyle(.plain)
                    }.frame(height: 260)
                }
            case .link:
                TextField("Channel URL or post permalink", text: $query).focused($focused)
                Button("Open") {
                    guard let url = URL(string: query) else { error = "Invalid URL."; return }
                    dismiss()
                    Task { await workspace.openLink(url) }
                }.keyboardShortcut(.defaultAction)
            case .edit(let message):
                TextEditor(text: $query).frame(height: 100).focused($focused)
                Button("Save Changes") {
                    perform {
                        let post = try await workspace.client.editPost(id: message.id, message: query)
                        workspace.apply([Message(post)], to: message.channel)
                    }
                }.keyboardShortcut(.defaultAction).disabled(busy || query.isEmpty)
            case .delete(let message):
                Text("Delete this message for everyone in the conversation?")
                Text(message.body).lineLimit(3).foregroundStyle(.secondary)
                Button("Delete Message", role: .destructive) {
                    perform {
                        _ = try await workspace.client.deletePost(id: message.id)
                        workspace.apply([message.tombstone()], to: message.channel)
                    }
                }.disabled(busy)
            case .react(let message):
                HStack {
                    ForEach(QuickReaction.common) { item in
                        let mine = reactions.contains { $0.emojiName == item.id && $0.userId == workspace.account.userID }
                        Button { react(item.id, message) } label: {
                            Text(item.symbol).font(.title2).frame(minWidth: 32, minHeight: 26)
                        }
                        .overlay { if mine { RoundedRectangle(cornerRadius: 5).stroke(Color.accentColor, lineWidth: 2) } }
                        .accessibilityLabel((mine ? "Remove " : "Add ") + item.label)
                        .accessibilityIdentifier("reaction-" + item.id)
                        .help((mine ? "Remove " : "Add ") + item.label)
                    }
                }.disabled(busy || loadingReactions)
                ForEach(Array(Set(reactions.map(\.emojiName))).sorted(), id: \.self) { name in
                    let group = reactions.filter { $0.emojiName == name }
                    Button { react(name, message) } label: {
                        Label(QuickReaction.display(name) + "  " + String(group.count), systemImage:
                            group.contains { $0.userId == workspace.account.userID } ? "checkmark.circle.fill" : "circle")
                    }.disabled(busy || loadingReactions)
                }
                HStack {
                    TextField("Emoji name (e.g. +1)", text: $query).focused($focused).onSubmit { react(query, message) }
                    Button("Toggle Reaction") { react(query, message) }.disabled(busy || loadingReactions || query.isEmpty)
                }
            }
            if let error { Text(error).foregroundStyle(.red).textSelection(.enabled) }
        }
        .textFieldStyle(.roundedBorder).padding(22).frame(width: 460)
        .interactiveDismissDisabled(channelTeam != nil && busy)
        .onDisappear { if channelTeam != nil { actionTask?.cancel() } }
        .onChange(of: workspace.teamID) { if let channelTeam, channelTeam.id != workspace.teamID { dismiss() } }
        .task {
            focused = true
            switch panel {
            case .pins(let room):
                busy = true
                defer { busy = false; searched = true }
                do {
                    let page = try await workspace.client.pinnedPosts(channelID: room.id)
                    results = page.orderedPosts.map(Message.init).filter { !$0.deleted }
                    await workspace.resolve(results.map(\.user))
                } catch { show(error) }
            case .edit(let message): query = message.body
            case .react(let message):
                defer { loadingReactions = false }
                do { reactions = try await workspace.client.reactions(postID: message.id) }
                catch { show(error) }
            default: break
            }
        }
    }

    private var channelTeam: Team? {
        switch panel {
        case .browseChannels(let team), .createChannel(let team): team
        default: nil
        }
    }

    var title: String {
        switch panel {
        case .channelMembers(let room): "Members of " + workspace.title(room)
        case .browseChannels(let team): "Channels in " + team.title
        case .createChannel(let team): "Create a channel in " + team.title
        case .pins: "Pinned messages"
        case .search: "Search messages"
        case .people: "New direct message"
        case .switcher: "Switch channel"
        case .link: "Open Mattermost link"
        case .edit: "Edit message"
        case .react: "Reactions"
        case .delete: "Delete message"
        }
    }

    func show(_ failure: Error) {
        if case MattermostError.httpStatus(code: 401, message: _) = failure { workspace.handle(failure) }
        else if case MattermostError.httpStatus(code: 403, message: _) = failure, let team = channelTeam {
            error = "You don’t have permission to perform this action in " + team.title + ". Contact a team administrator."
        } else { error = failure.localizedDescription }
    }

    func search() {
        let term = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !term.isEmpty, !busy else { return }
        busy = true
        error = nil
        Task {
            defer { busy = false; searched = true }
            do {
                switch panel {
                case .search:
                    results = try await workspace.client.searchPosts(teamID: workspace.teamID, terms: term).orderedPosts.map(Message.init)
                    await workspace.resolve(results.map(\.user))
                case .people: people = try await workspace.client.searchUsers(term: term)
                default: break
                }
            } catch { show(error) }
        }
    }

    func perform(_ work: @escaping @MainActor () async throws -> Void) {
        guard !busy else { return }
        busy = true
        error = nil
        actionTask = Task {
            defer { busy = false; actionTask = nil }
            do { try await work(); if !Task.isCancelled { dismiss() } }
            catch { show(error) }
        }
    }

    func openConversation(_ selected: [MattermostUser]) {
        guard let first = selected.first else { return }
        perform {
            let others = selected.filter { $0.id != workspace.account.userID }
            let channel: MattermostChannel
            if others.count < 2 {
                channel = try await workspace.client.createDirectChannel(userID: workspace.account.userID,
                    otherUserID: others.first?.id ?? first.id)
            } else {
                channel = try await workspace.client.createGroupChannel(userIDs: others.map(\.id) + [workspace.account.userID])
            }
            let room = Room(channel)
            if !workspace.rooms.contains(where: { $0.id == room.id }) { workspace.rooms.append(room) }
            for user in selected { workspace.names[user.id] = user.username }
            workspace.save(workspace.rooms, "rooms")
            await workspace.select(room.id)
        }
    }

    func react(_ input: String, _ message: Message) {
        guard !loadingReactions else { return }
        let name = input.trimmingCharacters(in: CharacterSet(charactersIn: ": ").union(.whitespacesAndNewlines))
        let valid = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_+-")
        guard !name.isEmpty, name.unicodeScalars.allSatisfy(valid.contains) else {
            error = "Enter a valid emoji name."
            return
        }
        perform {
            let current = try await workspace.client.reactions(postID: message.id)
            if current.contains(where: { $0.emojiName == name && $0.userId == workspace.account.userID }) {
                _ = try await workspace.client.removeReaction(postID: message.id, userID: workspace.account.userID, emojiName: name)
            } else {
                _ = try await workspace.client.addReaction(postID: message.id, userID: workspace.account.userID, emojiName: name)
            }
            let post = try await workspace.client.post(id: message.id)
            workspace.apply([Message(post)], to: message.channel)
        }
    }
}
