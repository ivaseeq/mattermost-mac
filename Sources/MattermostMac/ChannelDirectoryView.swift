import MattermostSwift
import SwiftUI

struct ChannelDirectoryView: View {
    @ObservedObject var workspace: Workspace
    let team: Team
    let busy: Bool
    let open: (Room, Bool) -> Void
    @State private var query = ""
    @State private var rooms: [Room] = []
    @State private var page = 0
    @State private var more = false
    @State private var loading = true
    @State private var failure: String?
    @State private var request = UUID()
    @FocusState private var focused: Bool
    private var term: String { query.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        TextField("Search public channels in \(team.title)", text: $query)
            .textFieldStyle(.roundedBorder).focused($focused).disabled(busy)
            .accessibilityIdentifier("channel-directory-search").onAppear { focused = true }
        let joined = Set(workspace.rooms.map(\.id))
        List {
            ForEach(rooms) { room in
                HStack {
                    VStack(alignment: .leading) {
                        Text(room.title).fontWeight(.medium)
                        Text("#" + room.name).foregroundStyle(.secondary).font(.caption)
                    }
                    Spacer()
                    Button(joined.contains(room.id) ? "Open" : "Join") { open(room, joined.contains(room.id)) }
                        .buttonStyle(.bordered).disabled(busy || loading)
                        .accessibilityLabel((joined.contains(room.id) ? "Open " : "Join ") + room.title)
                        .accessibilityIdentifier("directory-action-" + room.id)
                }.padding(.vertical, 2)
            }
            if more && !loading && failure == nil {
                Button("Load More Channels") { Task { if !loading { await load(term: term, page: page + 1) } } }.disabled(busy)
            }
        }.frame(height: 280)
        .task(id: term) { await load(term: term, page: 0) }
        .overlay {
            if rooms.isEmpty, !loading, failure == nil {
                ContentUnavailableView("No public channels found", systemImage: "magnifyingglass")
            }
        }
        if loading { ProgressView().controlSize(.small).accessibilityLabel("Loading channels") }
        if let failure {
            HStack {
                Text(failure).foregroundStyle(.secondary)
                Button("Retry") { Task { await load(term: term, page: page) } }
            }
        }
    }

    private func load(term: String, page: Int) async {
        let token = UUID()
        request = token
        loading = true
        failure = nil
        self.page = page
        if page == 0 { rooms = []; more = false }
        do {
            if !term.isEmpty { try await Task.sleep(for: .milliseconds(180)) }
            let result = try await workspace.publicChannels(team: team.id, term: term, page: page)
            guard request == token, self.term == term else { return }
            let existing = Set(rooms.map(\.id))
            rooms += result.rooms.filter { !existing.contains($0.id) }
            more = result.hasMore
        } catch {
            guard !Task.isCancelled, request == token, self.term == term else { return }
            failure = error.localizedDescription
            if case MattermostError.httpStatus(code: 401, message: _) = error { workspace.handle(error) }
        }
        if request == token { loading = false }
    }
}

struct CreateChannelView: View {
    @ObservedObject var workspace: Workspace
    let team: Team
    let busy: Bool
    let open: (Room) -> Void
    let create: (ChannelDraft) -> Void
    @State private var draft = ChannelDraft()
    @FocusState private var focused: Bool

    var body: some View {
        Form {
            TextField("Display name", text: $draft.title).focused($focused)
                .accessibilityIdentifier("new-channel-title")
            TextField("Channel URL name", text: $draft.address,
                      prompt: Text(ChannelDraft.suggestedName(draft.title).isEmpty ? "project-updates" : ChannelDraft.suggestedName(draft.title)))
                .accessibilityIdentifier("new-channel-name")
            Picker("Visibility", selection: $draft.visibility) {
                ForEach(ChannelVisibility.allCases, id: \.self) { Text($0.rawValue).tag($0) }
            }.pickerStyle(.segmented)
            Text(draft.visibility == .open ? "Team members can find and join this channel." : "Members must be invited to this channel.")
                .foregroundStyle(.secondary).font(.callout)
        }.disabled(busy).onAppear { focused = true }
        if !draft.title.isEmpty, let issue = draft.validation {
            Text(issue).font(.callout).foregroundStyle(.secondary)
        }
        HStack {
            if let existing = workspace.rooms.first(where: { $0.team == team.id && $0.name == draft.name }) {
                Label(existing.title, systemImage: existing.icon)
                Spacer()
                Button("Open Existing Channel") { open(existing) }
                    .keyboardShortcut(.defaultAction).disabled(busy)
            } else {
                Spacer()
                Button("Create Channel") { create(draft) }
                    .buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction)
                    .disabled(busy || draft.validation != nil)
                    .accessibilityIdentifier("confirm-create-channel")
            }
        }
    }
}
