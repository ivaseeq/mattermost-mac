import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

private final class NavigationGate: Sendable {
    let started = DispatchSemaphore(value: 0)
    let release = DispatchSemaphore(value: 0)

    func waitForRequest() async -> Bool {
        await withCheckedContinuation { continuation in
            DispatchQueue.global().async {
                continuation.resume(returning: self.started.wait(timeout: .now() + 5) == .success)
            }
        }
    }
}

private final class NavigationProtocol: URLProtocol, @unchecked Sendable {
    static let postGate = NavigationGate()
    static let contextGate = NavigationGate()
    static let historyGate = NavigationGate()

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        let before = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems?.contains { $0.name == "before" } ?? false
        let gate: NavigationGate?
        switch (url.host, url.path, before) {
        case ("post.invalid", "/api/v4/posts/old-post", _): gate = Self.postGate
        case ("context.invalid", "/api/v4/channels/old-room/posts", true): gate = Self.contextGate
        case ("cancel.invalid", "/api/v4/channels/old-room/posts", false): gate = Self.historyGate
        default: gate = nil
        }
        if let gate {
            DispatchQueue.global().async { [self] in
                gate.started.signal()
                let released = gate.release.wait(timeout: .now() + 8) == .success
                respond(url, status: released ? 200 : 500)
            }
        } else { respond(url) }
    }

    private func respond(_ url: URL, status: Int = 200) {
        let path = url.path
        let post: [String: Any] = ["id": "old-post", "create_at": 1, "update_at": 1,
            "edit_at": 0, "delete_at": 0, "user_id": "peer", "channel_id": "old-room",
            "root_id": "old-root", "message": "old reply", "type": ""]
        let body: Any
        if path == "/api/v4/posts/old-post" { body = post }
        else if path == "/api/v4/channels/old-room" {
            body = ["id": "old-room", "team_id": "old-team", "name": "old", "display_name": "Old", "type": "O"]
        } else if path.hasSuffix("/posts") || path.hasSuffix("/thread") { body = ["order": [], "posts": [:]] as [String: Any] }
        else { body = [] as [String] }
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1",
            headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: try! JSONSerialization.data(withJSONObject: body))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor
struct NavigationIntentTests {
    private func workspace(_ host: String, at directory: URL) throws -> Workspace {
        let url = try Account.normalize("https://" + host)
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [NavigationProtocol.self]
        let transport = URLSession(configuration: config)
        let client = try MattermostClient(serverURL: url, token: "test", urlSession: transport)
        return Workspace(account: .init(server: url, userID: "me", username: "me"), client: client,
            transport: transport, token: "test", storageRoot: directory)
    }

    @Test func delayedPostCannotReplaceANewerTeamAndItsDraft() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let model = try workspace("post.invalid", at: directory)
        defer { model.stop(); try? FileManager.default.removeItem(at: directory) }
        model.teamID = "old-team"
        model.rooms = try JSONDecoder().decode([Room].self, from: Data(
            #"[{"id":"new-room","team":"new-team","name":"new","title":"New","type":"O"}]"#.utf8))
        let opening = Task { await model.openPost("old-post") }
        try #require(await NavigationProtocol.postGate.waitForRequest())
        await model.selectTeam("new-team")
        model.setDraft("draft in new room", key: "new-room")
        NavigationProtocol.postGate.release.signal()
        #expect(await opening.value == false)
        #expect(model.teamID == "new-team")
        #expect(model.channelID == "new-room")
        #expect(model.highlightedID == nil)
        #expect(model.threadID == nil)
        #expect(model.drafts["new-room"] == "draft in new room")
    }

    @Test func delayedContextCannotReplaceANewerThreadInTheSameChannel() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let model = try workspace("context.invalid", at: directory)
        defer { model.stop(); try? FileManager.default.removeItem(at: directory) }
        model.teamID = "old-team"
        model.channelID = "old-room"
        let opening = Task { await model.openPost("old-post") }
        try #require(await NavigationProtocol.contextGate.waitForRequest())
        await model.openThread("new-root")
        model.setDraft("new thread reply", key: "new-root")
        NavigationProtocol.contextGate.release.signal()
        #expect(await opening.value == false)
        #expect(model.channelID == "old-room")
        #expect(model.threadID == "new-root")
        #expect(model.highlightedID == nil)
        #expect(model.drafts["new-root"] == "new thread reply")
    }

    @Test func dismissingDuringHistoryFetchPreservesTheOriginalChannel() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let model = try workspace("cancel.invalid", at: directory)
        defer { model.stop(); try? FileManager.default.removeItem(at: directory) }
        model.teamID = "current-team"
        model.channelID = "current-room"
        model.setDraft("unfinished message", key: "current-room")
        let opening = Task { await model.openPost("old-post", asThread: true) }
        try #require(await NavigationProtocol.historyGate.waitForRequest())
        #expect(model.teamID == "current-team")
        #expect(model.channelID == "current-room")
        opening.cancel()
        NavigationProtocol.historyGate.release.signal()
        #expect(await opening.value == false)
        #expect(model.teamID == "current-team")
        #expect(model.channelID == "current-room")
        #expect(model.threadID == nil)
        #expect(model.highlightedID == nil)
        #expect(model.drafts["current-room"] == "unfinished message")
    }
}
