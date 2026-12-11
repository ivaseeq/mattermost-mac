import AppKit
import SwiftUI
import MattermostSwift

extension PostSender {
    func markThreadRead(team: String, root: String, through timestamp: Int64) async throws {
        let endpoint = server.appending(path: "api/v4/users/me/teams/\(team)/threads/\(root)/read/\(timestamp)")
        var request = URLRequest(url: endpoint)
        request.httpMethod = "PUT"
        request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        let (data, response) = try await transport.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw MattermostError.invalidHTTPResponse }
        guard (200..<300).contains(http.statusCode) else {
            struct Failure: Decodable { let message: String? }
            throw MattermostError.httpStatus(code: http.statusCode,
                message: (try? JSONDecoder().decode(Failure.self, from: data))?.message)
        }
    }
}

struct ThreadConversationPane: View {
    @ObservedObject var workspace: Workspace
    let channel: String
    let root: String
    let action: (Message, MessageAction) -> Void
    @State private var updating = false
    @State private var atBottom = false
    @State private var readThrough: Int64 = 0
    @State private var visibilityRevision = 0

    private struct Receipt: Equatable {
        let team: String
        let latest: Int64
        let eligible: Bool
        let revision: Int
    }

    var body: some View {
        let rows = workspace.thread.filter { !$0.deleted }
        let receipt = Receipt(team: workspace.teamID, latest: rows.last(where: { $0.root == root })?.created ?? 0,
                              eligible: atBottom && workspace.followsOpenThread == true, revision: visibilityRevision)
        VStack(spacing: 0) {
            HStack {
                Text("Thread").font(.headline)
                Spacer()
                if let following = workspace.followsOpenThread {
                    Button(following ? "Unfollow" : "Follow") {
                        updating = true
                        let team = workspace.teamID
                        Task {
                            defer { updating = false }
                            do {
                                try await workspace.client.setThreadFollowing(teamID: team, threadID: root, following: !following)
                                if workspace.active, workspace.teamID == team, workspace.threadID == root {
                                    workspace.followsOpenThread = !following
                                }
                                workspace.threadInboxChanged.send()
                            } catch { workspace.handle(error) }
                        }
                    }.controlSize(.small).disabled(updating)
                }
                Button { workspace.closeThread() } label: { Image(systemName: "xmark") }
                    .buttonStyle(.borderless).accessibilityLabel("Close thread").keyboardShortcut(.cancelAction)
            }.padding()
            Divider()
            Timeline(channel: root, rows: rows, names: workspace.names, currentUser: workspace.account.userID,
                     highlighted: workspace.highlightedID, action: action, onBottom: { atBottom = $0 },
                     previews: workspace.previews, formatter: workspace.formatter, savedIDs: workspace.savedPostIDs)
            Composer(workspace: workspace, channel: channel, root: root)
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didBecomeKeyNotification)) { _ in visibilityRevision += 1 }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didEndSheetNotification)) { _ in visibilityRevision += 1 }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in visibilityRevision += 1 }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didChangeOcclusionStateNotification)) { _ in visibilityRevision += 1 }
        .task(id: receipt) {
            guard receipt.eligible, receipt.latest > readThrough else { return }
            do {
                try await Task.sleep(for: .milliseconds(350))
                guard workspace.threadID == root, workspace.conversationIsVisible,
                      workspace.teamID == receipt.team, atBottom, workspace.followsOpenThread == true else { return }
                let membership = try await workspace.client.userThread(teamID: receipt.team, threadID: root, extended: true)
                if membership.isUnread, membership.lastViewedAt < receipt.latest {
                    try Task.checkCancellation()
                    guard workspace.threadID == root, workspace.teamID == receipt.team,
                          workspace.conversationIsVisible, atBottom, workspace.followsOpenThread == true else { return }
                    try await workspace.postSender.markThreadRead(team: receipt.team, root: root, through: receipt.latest)
                }
                readThrough = max(readThrough, receipt.latest)
            } catch {
                if !Task.isCancelled { workspace.handle(error) }
            }
        }
    }
}
