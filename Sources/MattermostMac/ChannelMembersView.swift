import MattermostSwift
import SwiftUI

struct ChannelMembersView: View {
    @ObservedObject var workspace: Workspace
    let room: Room

    private enum Mode: String, CaseIterable {
        case members = "Members"
        case add = "Add Member"
    }

    private struct Lookup: Equatable {
        let mode: Mode
        let term: String
        let revision: Int
    }

    @State private var mode = Mode.members
    @State private var query = ""
    @State private var entries: [ChannelRosterEntry] = []
    @State private var selection: String?
    @State private var confirmation: ChannelRosterEntry?
    @State private var loading = true
    @State private var editing = false
    @State private var failure: String?
    @State private var loaded: Lookup?
    @State private var nextPage: Int?
    @State private var revision = 0
    @FocusState private var focused: Bool

    private var lookup: Lookup {
        Lookup(mode: mode, term: query.trimmingCharacters(in: .whitespacesAndNewlines), revision: revision)
    }

    var body: some View {
        if workspace.canViewChannelMembers(room) {
            Picker("Membership", selection: $mode) {
                ForEach(Mode.allCases, id: \.self) { Text($0.rawValue).tag($0) }
            }.pickerStyle(.segmented).disabled(editing)

            TextField(mode == .members ? "Search channel members" : "Search people in the team", text: $query)
                .textFieldStyle(.roundedBorder).focused($focused).disabled(editing)
                .accessibilityIdentifier("channel-members-search").onAppear { focused = true }

            List(selection: $selection) {
                if loaded == lookup {
                    ForEach(entries) { entry in
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("@" + entry.user.username)
                                if !entry.fullName.isEmpty {
                                    Text(entry.fullName).font(.caption).foregroundStyle(.secondary)
                                }
                            }
                            Spacer()
                            if entry.administrator { Text("Channel Admin").font(.caption).foregroundStyle(.secondary) }
                            if entry.id == workspace.account.userID { Text("You").font(.caption).foregroundStyle(.secondary) }
                        }.tag(entry.id).accessibilityIdentifier("channel-member-" + entry.id)
                    }
                }
            }.frame(height: 255)
            .disabled(editing)
            .overlay {
                if loading && loaded != lookup {
                    ProgressView().accessibilityLabel("Loading channel members")
                } else if loaded == lookup && entries.isEmpty && failure == nil {
                    if mode == .add && lookup.term.isEmpty {
                        Text("Enter a name or username.").foregroundStyle(.secondary)
                    } else {
                        Text("No matching people.").foregroundStyle(.secondary)
                    }
                }
            }

            if let failure {
                Text(failure).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                    .accessibilityIdentifier("channel-members-error")
            }

            HStack {
                Button("Refresh") { revision += 1 }.disabled(editing || loading)
                if let nextPage, loaded == lookup {
                    Button("Load More") {
                        let request = lookup
                        Task { await load(request, page: nextPage) }
                    }.disabled(editing || loading)
                }
                Spacer()
                let selected = loaded == lookup ? entries.first { $0.id == selection } : nil
                if mode == .add {
                    Button("Add to Channel") { if let selected { update(selected, adding: true) } }
                        .buttonStyle(.borderedProminent).disabled(selected == nil || editing || loading)
                } else {
                    Button("Remove…") { confirmation = selected }
                        .disabled(selected == nil || selected?.id == workspace.account.userID || editing || loading)
                }
            }
            .task(id: lookup) { await load(lookup, page: 0) }
            .onChange(of: mode) { query = ""; selection = nil; focused = true }
            .alert("Remove channel member?", isPresented: Binding(
                get: { confirmation != nil }, set: { if !$0 { confirmation = nil } }
            ), presenting: confirmation) { entry in
                Button("Cancel", role: .cancel) {}
                Button("Remove", role: .destructive) { update(entry, adding: false) }
            } message: { entry in
                Text("Remove @\(entry.user.username) from \(workspace.title(room))?")
            }
        } else {
            Text("This channel is no longer open.").foregroundStyle(.secondary)
        }
    }

    private func load(_ request: Lookup, page: Int) async {
        guard request == lookup, page == 0 || !loading else { return }
        loading = true
        failure = nil
        if page == 0 {
            entries = []
            nextPage = nil
            loaded = nil
            selection = nil
        }

        do {
            if page == 0 && !request.term.isEmpty { try await Task.sleep(for: .milliseconds(180)) }
            let result: ChannelRosterPage
            switch request.mode {
            case .members: result = try await workspace.roster(in: room, matching: request.term, page: page)
            case .add:
                let people = try await workspace.prospectiveMembers(in: room, matching: request.term)
                result = ChannelRosterPage(entries: people, hasMore: false)
            }
            guard !Task.isCancelled, request == lookup else { return }
            let existing = Set(entries.map(\.id))
            entries += result.entries.filter { !existing.contains($0.id) }
            nextPage = result.hasMore ? page + 1 : nil
            loaded = request
        } catch {
            guard !Task.isCancelled, request == lookup else { return }
            await show(error, action: request.mode == .members ? "view channel members" : "search for people to add")
        }
        if request == lookup { loading = false }
    }

    private func update(_ entry: ChannelRosterEntry, adding: Bool) {
        guard !editing, workspace.canViewChannelMembers(room) else { return }
        editing = true
        failure = nil
        Task {
            defer { editing = false }
            do {
                if adding { try await workspace.addMember(entry.id, to: room) }
                else { try await workspace.removeMember(entry.id, from: room) }
                revision += 1
            } catch {
                await show(error, action: adding ? "add members" : "remove members")
            }
        }
    }

    private func show(_ error: Error, action: String) async {
        switch error {
        case is CancellationError: break
        case MattermostError.httpStatus(code: 401, message: _): workspace.handle(error)
        case MattermostError.httpStatus(code: 403, message: _):
            failure = "You don’t have permission to " + action + " in this channel."
            await workspace.reloadDirectory()
        case MattermostError.httpStatus(code: 404, message: _):
            failure = error.localizedDescription
            await workspace.reloadDirectory()
        default: failure = error.localizedDescription
        }
    }
}
