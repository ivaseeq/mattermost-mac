import SwiftUI
import MattermostSwift

struct ThreadInboxPage {
    static let size = 30
    private(set) var threads: [MattermostThreadResponse] = []
    private(set) var next: String?

    func visibleThreads(excluding revoked: Set<String>) -> [MattermostThreadResponse] {
        threads.filter { row in row.post.map { !revoked.contains($0.channelId) } ?? false }
    }

    mutating func append(_ page: [MattermostThreadResponse]) {
        var ids = Set(threads.map(\.id))
        threads += page.filter { ids.insert($0.id).inserted }
        let cursor = page.last?.id
        next = page.count >= Self.size && next != cursor ? cursor : nil
    }
}

struct ThreadInboxButton: View {
    @ObservedObject var workspace: Workspace
    @State private var presented = false

    var body: some View {
        Button { presented = true } label: {
            Label("Threads", systemImage: "text.bubble")
                .frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
        }
        .buttonStyle(.plain).padding(.horizontal, 14).padding(.vertical, 5)
        .disabled(workspace.teamID.isEmpty)
        .sheet(isPresented: $presented) {
            ThreadInbox(workspace: workspace).id(workspace.teamID)
        }
    }
}

private struct ThreadInbox: View {
    @ObservedObject var workspace: Workspace
    @Environment(\.dismiss) private var dismiss
    @State private var unread = false
    @State private var page = ThreadInboxPage()
    @State private var busy = true
    @State private var error: String?
    @State private var requestID = UUID()
    @State private var changed = false
    @State private var opening: Task<Void, Never>?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Threads").font(.title2.bold())
                Spacer()
                Button(changed ? "Refresh • New activity" : "Refresh") { Task { await load(reset: true) } }
                    .disabled(busy)
                Button("Done") { opening?.cancel(); dismiss() }.keyboardShortcut(.cancelAction)
            }
            Picker("Show threads", selection: $unread) {
                Text("All").tag(false)
                Text("Unread").tag(true)
            }.pickerStyle(.segmented)
            if let error { Text(error).foregroundStyle(.secondary).textSelection(.enabled) }
            let visible = page.visibleThreads(excluding: workspace.revoked)
            if visible.isEmpty {
                if busy {
                    ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if error == nil {
                    ContentUnavailableView(unread ? "No unread threads" : "No followed threads",
                        systemImage: "text.bubble",
                        description: Text(unread ? "You’re caught up." : "Open a conversation thread and choose Follow."))
                } else { Spacer() }
            } else {
                List(visible) { row in
                    Button {
                        guard opening == nil else { return }
                        opening = Task {
                            defer { opening = nil }
                            let opened = await workspace.openPost(row.id, asThread: true)
                            guard !Task.isCancelled else { return }
                            if opened { dismiss() }
                            else { error = workspace.error ?? "Could not open this thread." }
                        }
                    } label: {
                        VStack(alignment: .leading, spacing: 4) {
                            HStack {
                                if row.isUnread { Image(systemName: "circle.fill").font(.system(size: 7)).accessibilityLabel("Unread") }
                                Text(row.post.flatMap { post in workspace.rooms.first(where: { $0.id == post.channelId }) }
                                    .map(workspace.title) ?? "Conversation").font(.headline)
                                Spacer()
                                if row.lastReplyAt > 0 {
                                    Text(Date(timeIntervalSince1970: Double(row.lastReplyAt) / 1000), style: .relative)
                                        .font(.caption).foregroundStyle(.secondary)
                                }
                            }
                            Text(row.post?.message.nonEmptyThreadText ?? "Thread with attachments").lineLimit(2)
                            HStack {
                                Text("\(row.replyCount) replies")
                                if row.unreadReplies > 0 { Text("\(row.unreadReplies) unread") }
                                if row.unreadMentions > 0 { Text("\(row.unreadMentions) mentions") }
                            }.font(.caption).foregroundStyle(.secondary)
                        }.padding(.vertical, 4).contentShape(Rectangle())
                    }.buttonStyle(.plain).disabled(opening != nil)
                }
            }
            if page.next != nil {
                Button(busy ? "Loading…" : "Load More Threads") { Task { await load(reset: false) } }
                    .disabled(busy)
            }
        }
        .frame(minWidth: 430, minHeight: 340).padding(20)
        .task(id: unread) { await load(reset: true) }
        .onReceive(workspace.threadInboxChanged) { changed = true }
        .onDisappear { opening?.cancel(); requestID = UUID() }
    }

    @MainActor
    private func load(reset: Bool) async {
        let request = UUID()
        requestID = request
        busy = true
        error = nil
        if reset { page = ThreadInboxPage(); changed = false }
        defer { if requestID == request { busy = false } }
        do {
            let response = try await workspace.client.userThreads(teamID: workspace.teamID, request: .init(
                before: page.next, perPage: ThreadInboxPage.size, extended: true, unread: unread))
            guard !Task.isCancelled, requestID == request, workspace.active else { return }
            page.append(response.threads)
        } catch {
            if !Task.isCancelled, requestID == request { self.error = error.localizedDescription }
        }
    }
}

private extension String {
    var nonEmptyThreadText: String? { isEmpty ? nil : self }
}
