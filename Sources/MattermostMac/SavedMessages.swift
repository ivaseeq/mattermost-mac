import MattermostSwift
import SwiftUI

extension PostSender {
    func savedPosts(page: Int, perPage: Int = 40) async throws -> MattermostPostList {
        let url = server.appending(path: "api/v4/users/me/posts/flagged").appending(queryItems: [
            URLQueryItem(name: "page", value: String(page)),
            URLQueryItem(name: "per_page", value: String(perPage))
        ])
        var request = URLRequest(url: url)
        request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        let (data, response) = try await transport.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw MattermostError.invalidHTTPResponse }
        guard (200..<300).contains(http.statusCode) else {
            throw MattermostError.httpStatus(code: http.statusCode, message: nil)
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(MattermostPostList.self, from: data)
    }
}

extension Workspace {
    func receivePreferenceChange(_ event: MattermostLiveEvent, deleted: Bool) async {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let data = event.jsonData("preferences"),
              let entries = try? decoder.decode([MattermostPreference].self, from: data) else {
            await refreshSavedPostIDs()
            await refreshUnread()
            return
        }
        let own = entries.filter { $0.userId == account.userID }
        let flags = own.filter { $0.category == "flagged_post" }
        if !flags.isEmpty {
            if var saved = savedPostIDs {
                savedRefreshID = UUID()
                for flag in flags {
                    if deleted || flag.value != "true" { saved.remove(flag.name) }
                    else { saved.insert(flag.name) }
                }
                if saved != savedPostIDs { savedPostIDs = saved }
            } else { await refreshSavedPostIDs() }
        }
        if own.contains(where: { $0.category != "flagged_post" }) { await refreshUnread() }
    }

    func refreshSavedPostIDs() async {
        guard active, !Task.isCancelled else { return }
        let request = UUID()
        savedRefreshID = request
        do {
            let entries = try await client.preferences(category: "flagged_post")
            guard active, savedRefreshID == request, !Task.isCancelled else { return }
            savedPostIDs = Set(entries.filter { $0.userId == account.userID && $0.value == "true" }.map(\.name))
        } catch MattermostError.httpStatus(code: 404, message: _) {
            // Mattermost returns 404 when the account has no preferences in this category.
            if active, savedRefreshID == request, !Task.isCancelled { savedPostIDs = [] }
        } catch { if savedRefreshID == request { handle(error) } }
    }

    @discardableResult
    func setSaved(_ id: String, saved: Bool) async -> Bool {
        guard active, savingPosts.insert(id).inserted else { return false }
        defer { savingPosts.remove(id) }
        let pref = MattermostPreference(userId: account.userID, category: "flagged_post", name: id, value: "true")
        do {
            if saved { try await client.savePreferences([pref]) }
            else { try await client.deletePreferences([pref]) }
            guard active else { return false }
            // An older refresh may still carry the pre-mutation value.
            savedRefreshID = UUID()
            if savedPostIDs == nil { await refreshSavedPostIDs() }
            else if saved { savedPostIDs?.insert(id) }
            else { savedPostIDs?.remove(id) }
            return true
        } catch { handle(error); return false }
    }
}

struct SavedMessagesButton: View {
    @ObservedObject var workspace: Workspace
    @State private var showing = false

    var body: some View {
        Button { showing = true } label: {
            Label("Saved Messages", systemImage: "bookmark")
                .frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
        }
        .buttonStyle(.plain).padding(.horizontal, 14).padding(.vertical, 5)
        .task(id: workspace.account.scope) { await workspace.refreshSavedPostIDs() }
        .sheet(isPresented: $showing) { SavedMessagesPanel(workspace: workspace) }
    }
}

private struct SavedMessagesPanel: View {
    @ObservedObject var workspace: Workspace
    @Environment(\.dismiss) private var dismiss
    @State private var openingID: String?
    @State private var openFailed = false
    @State private var rows: [Message] = []
    @State private var nextPage = 0
    @State private var hasMore = false
    @State private var loading = true
    @State private var error: String?
    @State private var requestID = UUID()
    private let pageSize = 40

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Saved Messages").font(.title2.weight(.semibold))
                Spacer()
                Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            let visible = rows.filter { !workspace.revoked.contains($0.channel) }
            if !visible.isEmpty {
                List(visible) { post in
                    HStack {
                        Button {
                            openFailed = false
                            openingID = post.id
                        } label: {
                            VStack(alignment: .leading, spacing: 4) {
                                HStack {
                                    Text(workspace.names[post.user] ?? "Message").fontWeight(.semibold)
                                    if let room = workspace.rooms.first(where: { $0.id == post.channel }) {
                                        Text(workspace.title(room)).lineLimit(1)
                                    }
                                    Spacer()
                                    Text(post.date, format: .dateTime.month().day().hour().minute())
                                }.font(.caption)
                                Text(post.body.isEmpty ? "Attachment" : post.body).lineLimit(3)
                            }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                        }.buttonStyle(.plain).disabled(openingID != nil).help("Open original message")
                        Button {
                            Task {
                                if !(await workspace.setSaved(post.id, saved: false)) { error = workspace.error }
                            }
                        } label: { Image(systemName: "bookmark.slash") }
                        .buttonStyle(.borderless).accessibilityLabel("Remove from Saved Messages").help("Remove from Saved Messages")
                    }.padding(.vertical, 3)
                }
            } else if !loading, error == nil {
                ContentUnavailableView("No saved messages", systemImage: "bookmark",
                    description: Text("Choose Save for Later from a message’s actions to find it here."))
            }
            if openingID != nil { ProgressView("Opening message…").controlSize(.small) }
            if openFailed { Text("Couldn’t open the original. Select it to try again.").foregroundStyle(.secondary) }
            if loading { ProgressView().controlSize(.small) }
            if let error {
                Text(error).foregroundStyle(.secondary)
                Button("Retry") { Task { await load(reset: nextPage == 0) } }.disabled(loading)
            } else if hasMore {
                Button("Load More") { Task { await load(reset: false) } }.disabled(loading)
            }
            Spacer(minLength: 0)
        }
        .padding(20).frame(minWidth: 430, idealWidth: 520, minHeight: 320, idealHeight: 420)
        .task(id: openingID) {
            guard let openingID else { return }
            let opened = await workspace.openPost(openingID)
            guard !Task.isCancelled else { return }
            if opened { dismiss() }
            else { openFailed = true; self.openingID = nil }
        }
        .task(id: workspace.savedPostIDs) { await load(reset: true) }
    }

    private func load(reset: Bool) async {
        guard workspace.active, reset || (!loading && hasMore) else { return }
        let request = UUID()
        requestID = request
        if reset { rows = []; nextPage = 0; hasMore = false }
        loading = true
        error = nil
        defer { if requestID == request { loading = false } }
        do {
            let result = try await workspace.postSender.savedPosts(page: nextPage, perPage: pageSize)
            guard workspace.active, !Task.isCancelled, request == requestID else { return }
            let posts = result.orderedPosts.map(Message.init)
            let existing = Set(rows.map(\.id))
            rows.append(contentsOf: posts.filter { !$0.deleted && !existing.contains($0.id) })
            hasMore = result.order.count == pageSize
            nextPage += 1
            await workspace.resolve(posts.map(\.user))
        } catch {
            guard !Task.isCancelled, request == requestID else { return }
            self.error = error.localizedDescription
        }
    }
}
