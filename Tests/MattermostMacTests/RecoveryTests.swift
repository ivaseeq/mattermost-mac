import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

/// Emulates the server's unordered 1,000-row delta cap. The newest five posts
/// and a deletion are absent from the delta and must be recovered by paging.
private final class RecoveryProtocol: URLProtocol, @unchecked Sendable {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    static func post(_ n: Int) -> [String: Any] {
        let id = String(n)
        return ["id": id, "create_at": n + 2, "update_at": n + 2, "edit_at": 0, "delete_at": 0,
                "user_id": "river", "channel_id": "room", "root_id": "", "message": "Post " + id, "type": ""]
    }

    override func startLoading() {
        guard let url = request.url else { return }
        let params = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []
        var status = 200
        let payload: Any
        switch url.path {
        case "/api/v4/users/me/teams" where url.host == "refresh.invalid":
            payload = [["id": "team", "name": "studio", "display_name": "Studio"]]
        case "/api/v4/users/me/channels" where url.host == "refresh.invalid":
            payload = [["id": "room", "name": "design", "display_name": "Design", "type": "O", "team_id": "team"]]
        case "/api/v4/channels/room/posts":
            let numbers: [Int]
            if params.contains(where: { $0.name == "since" }) { numbers = url.host == "anchored.invalid" ? [] : Array((0..<1000).reversed()) }
            else {
                let max = params.first(where: { $0.name == "before" }).flatMap(\.value).flatMap(Int.init) ?? (url.host == "anchored.invalid" ? 500 : 1005)
                let size = params.first(where: { $0.name == "per_page" }).flatMap(\.value).flatMap(Int.init) ?? 60
                numbers = Array((Swift.max(0, max - size)..<max).reversed())
            }
            payload = ["order": numbers.map(String.init),
                       "posts": Dictionary(uniqueKeysWithValues: numbers.map { (String($0), Self.post($0)) })]
        case "/api/v4/posts/missing":
            status = 404
            payload = ["message": "Post does not exist"]
        case "/api/v4/users/ids": payload = [["id": "river", "username": "river"]]
        default:
            status = 401
            payload = ["message": "Session expired"]
        }
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1",
                                       headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        do {
            let bytes = try JSONSerialization.data(withJSONObject: payload)
            client?.urlProtocol(self, didLoad: bytes)
            client?.urlProtocolDidFinishLoading(self)
        } catch { client?.urlProtocol(self, didFailWithError: error) }
    }
}

@MainActor
struct RecoveryTests {
    private func localWorkspace(host: String = "fixture.invalid") throws -> (Workspace, URL) {
        let server = try Account.normalize("https://" + host)
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [RecoveryProtocol.self]
        let session = URLSession(configuration: config)
        let api = try MattermostClient(serverURL: server, token: "fixture", urlSession: session)
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        return (Workspace(account: Account(server: server, userID: "river", username: "river"),
                          client: api, transport: session, token: "fixture", storageRoot: root), root)
    }

    @Test func cappedDeltaPagesToPriorHistoryAndChecksMissingPosts() async throws {
        let (workspace, root) = try localWorkspace()
        defer { workspace.stop(); try? FileManager.default.removeItem(at: root) }
        let stale = Message(MattermostPost(id: "missing", createAt: 1, updateAt: 1, editAt: 0, deleteAt: 0,
            userId: "river", channelId: "room", rootId: "", originalId: nil, message: "old content", type: "",
            hashtags: nil, pendingPostId: nil, fileIds: nil, hasReactions: nil))
        workspace.channelID = "room"
        workspace.messages = [stale]
        await workspace.backfill("room")
        #expect(workspace.error == nil)
        #expect(workspace.messages.filter { !$0.deleted }.count == 1005)
        #expect(workspace.messages.first == stale.tombstone())
        #expect(workspace.messages.last?.id == "1004")
    }

    @Test func pagingConnectsSavedReadingPositionToRecentHistory() async throws {
        let (workspace, root) = try localWorkspace(host: "anchored.invalid")
        defer { workspace.stop(); try? FileManager.default.removeItem(at: root) }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let rows = try (0..<240).map { number in
            let data = try JSONSerialization.data(withJSONObject: RecoveryProtocol.post(number))
            return Message(try decoder.decode(MattermostPost.self, from: data))
        }
        try workspace.store.save(rows, key: "messages.room")
        await workspace.select("room")
        #expect(workspace.messages.count == 300)
        #expect(workspace.hasIntervening)
        for _ in 0..<10 where workspace.hasEarlier { await workspace.earlier() }
        #expect(!workspace.hasEarlier)
        #expect(workspace.messages.map(\.id) == (0..<500).map(String.init))
    }

    @Test func concurrentDirectoryCallersBothSeeJoinedChannels() async throws {
        let (workspace, root) = try localWorkspace(host: "refresh.invalid")
        defer { workspace.stop(); try? FileManager.default.removeItem(at: root) }
        @MainActor func load() async -> [String] {
            await workspace.reloadDirectory()
            return workspace.rooms.map(\.id)
        }
        async let first = load()
        async let next = load()
        let ids = await (first, next)
        #expect(ids.0 == ["room"])
        #expect(ids.1 == ["room"])
    }

    @Test func authoritativeUnauthorizedResponsePreservesDrafts() async throws {
        let (workspace, root) = try localWorkspace()
        defer { workspace.stop(); try? FileManager.default.removeItem(at: root) }
        var invalidated = false
        workspace.invalidSession = { invalidated = true; workspace.stop() }
        workspace.setDraft("Keep my draft", key: "channel")
        await workspace.reloadDirectory()
        #expect(invalidated)
        #expect(workspace.store.load([String: String].self, key: "drafts")?["channel"] == "Keep my draft")
    }

    @Test func fencedCodeKeepsWhitespaceAndLiteralMarkdown() {
        let blocks = MessageBlock.parse("One\n```swift\n    let x = **2**\n```\nTwo")
        #expect(blocks == [.init(text: "One", code: false), .init(text: "    let x = **2**", code: true),
                           .init(text: "Two", code: false)])
    }
}
