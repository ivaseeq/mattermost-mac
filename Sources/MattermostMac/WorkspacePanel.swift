import MattermostSwift
import SwiftUI

struct WorkspacePanel: View {
    @ObservedObject var workspace: Workspace
    let panel: Panel
    @Environment(\.dismiss) private var dismiss
    @State private var query = ""
    @State private var results: [Message] = []
    @State private var people: [MattermostUser] = []
    @State private var reactions: [MattermostReaction] = []
    @State private var busy = false
    @State private var error: String?
    @State private var searched = false
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text(title).font(.title2.weight(.semibold))
                Spacer()
                Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            switch panel {
            case .search, .people:
                HStack {
                    TextField("Search", text: $query).focused($focused).onSubmit(search)
                    Button("Search", action: search).disabled(busy || query.isEmpty)
                }
                if busy { ProgressView().controlSize(.small) }
                if searched && !busy && results.isEmpty && people.isEmpty { Text("No results").foregroundStyle(.secondary) }
                List {
                    ForEach(results) { post in
                        Button {
                            dismiss()
                            Task { await workspace.jump(to: post) }
                        } label: {
                            VStack(alignment: .leading, spacing: 3) {
                                Text(workspace.names[post.user] ?? "Message").font(.headline)
                                Text(post.body).lineLimit(3)
                            }
                        }.buttonStyle(.plain)
                    }
                    ForEach(people) { user in
                        Button("@\(user.username)") { openDM(user) }.buttonStyle(.plain)
                    }
                }.frame(height: 280)
            case .switcher:
                let matches = workspace.visibleRooms.filter {
                    query.isEmpty || workspace.title($0).localizedCaseInsensitiveContains(query)
                }.sorted { workspace.title($0).localizedStandardCompare(workspace.title($1)) == .orderedAscending }
                TextField("Filter channels and direct messages", text: $query).focused($focused)
                    .onSubmit {
                        if let room = matches.first { dismiss(); Task { await workspace.select(room.id) } }
                    }
                List(matches) { room in
                    Button { dismiss(); Task { await workspace.select(room.id) } } label: {
                        Label(workspace.title(room), systemImage: room.icon)
                    }.buttonStyle(.plain)
                }.frame(height: 280)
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
                ForEach(Array(Set(reactions.map(\.emojiName))).sorted(), id: \.self) { name in
                    Button {
                        react(name, message)
                    } label: {
                        let group = reactions.filter { $0.emojiName == name }
                        Label(":\(name):  \(group.count)", systemImage: group.contains { $0.userId == workspace.account.userID }
                              ? "checkmark.circle.fill" : "circle")
                    }.disabled(busy)
                }
                HStack {
                    TextField("Emoji name (e.g. +1)", text: $query).focused($focused)
                    Button("Toggle Reaction") { react(query, message) }.disabled(busy || query.isEmpty)
                }
            }
            if let error { Text(error).foregroundStyle(.red).textSelection(.enabled) }
        }
        .textFieldStyle(.roundedBorder).padding(22).frame(width: 460)
        .task {
            focused = true
            switch panel {
            case .edit(let message): query = message.body
            case .react(let message):
                do { reactions = try await workspace.client.reactions(postID: message.id) }
                catch { self.error = error.localizedDescription }
            default: break
            }
        }
    }

    var title: String {
        switch panel {
        case .search: "Search messages"
        case .people: "New direct message"
        case .switcher: "Switch channel"
        case .link: "Open Mattermost link"
        case .edit: "Edit message"
        case .react: "Reactions"
        case .delete: "Delete message"
        }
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
            } catch { self.error = error.localizedDescription }
        }
    }

    func perform(_ work: @escaping @MainActor () async throws -> Void) {
        guard !busy else { return }
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do { try await work(); dismiss() }
            catch { self.error = error.localizedDescription }
        }
    }

    func openDM(_ user: MattermostUser) {
        perform {
            let room = Room(try await workspace.client.createDirectChannel(userID: workspace.account.userID, otherUserID: user.id))
            if !workspace.rooms.contains(where: { $0.id == room.id }) { workspace.rooms.append(room) }
            workspace.names[user.id] = user.username
            workspace.save(workspace.rooms, "rooms")
            await workspace.select(room.id)
        }
    }

    func react(_ input: String, _ message: Message) {
        let name = input.trimmingCharacters(in: CharacterSet(charactersIn: ": ").union(.whitespacesAndNewlines))
        let valid = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_+-")
        guard !name.isEmpty, name.unicodeScalars.allSatisfy(valid.contains) else {
            error = "Enter a valid emoji name."
            return
        }
        perform {
            if reactions.contains(where: { $0.emojiName == name && $0.userId == workspace.account.userID }) {
                _ = try await workspace.client.removeReaction(postID: message.id, userID: workspace.account.userID, emojiName: name)
            } else {
                _ = try await workspace.client.addReaction(postID: message.id, userID: workspace.account.userID, emojiName: name)
            }
            let post = try await workspace.client.post(id: message.id)
            workspace.apply([Message(post)], to: message.channel)
        }
    }
}
