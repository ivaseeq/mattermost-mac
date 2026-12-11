import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

/// Controlled server responses isolate durable recovery from the server's short deduplication window.
private final class OutboxHistory: URLProtocol, @unchecked Sendable {
    override class func canInit(with request: URLRequest) -> Bool { request.url?.host?.hasSuffix(".invalid") == true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        let status: Int
        let payload: Any
        if let code = Int(url.host!.components(separatedBy: ".")[0]) {
            status = code
            payload = ["message": "Synthetic read failure"]
        } else if request.httpMethod != "GET" {
            status = 400
            payload = ["message": "Unexpected second create"]
        } else {
            status = 200
            let laterPage = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems?.contains { $0.name == "before" } == true
            let numbers = laterPage ? [1, 0] : Array((2...101).reversed())
            let posts = numbers.map { number -> (String, [String: Any]) in
                let id = String(number)
                return (id, ["id": id, "create_at": number + 1, "update_at": number + 1,
                             "edit_at": 0, "delete_at": 0, "user_id": "linden", "channel_id": "design",
                             "root_id": "", "message": number == 1 ? "edited on server" : "another message",
                             "type": "", "props": number == 1 && url.host == "pages.invalid" ? [OutgoingPost.property: "persisted-uuid"] : [:]])
            }
            payload = ["order": numbers.map(String.init), "posts": Dictionary(uniqueKeysWithValues: posts)]
        }
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1",
                                       headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: try! JSONSerialization.data(withJSONObject: payload))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor
struct OutboxTests {
    private let attempt = OutgoingPost(id: "persisted-uuid", channel: "design", root: nil,
                                      body: "original draft", files: [], previousPost: "0")

    private func workspace(_ host: String, root: URL) throws -> Workspace {
        let site = URL(string: "https://" + host + ".invalid")!
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [OutboxHistory.self]
        let session = URLSession(configuration: config)
        let client = try MattermostClient(serverURL: site, token: "fixture", urlSession: session)
        return Workspace(account: Account(server: site, userID: "linden", username: "linden"),
                         client: client, transport: session, token: "fixture", storageRoot: root)
    }

    @Test(arguments: [403, 404, 429])
    func reconciliationReadFailurePreservesAttemptAndDraft(status: Int) async throws {
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let model = try workspace(String(status), root: root)
        defer { model.stop(); try? FileManager.default.removeItem(at: root) }
        model.setDraft(attempt.body, key: attempt.key)
        try model.record(attempt, key: attempt.key)
        await model.send(channel: attempt.channel, root: nil)
        #expect(model.error != nil)
        #expect(model.outbox[attempt.key] == attempt)
        #expect(model.store.load([String: OutgoingPost].self, key: "outbox")?[attempt.key] == attempt)
        #expect(model.drafts[attempt.key] == attempt.body)
    }

    @Test func missingDeliveryMarkerNeverResubmitsTheDraft() async throws {
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let model = try workspace("missing", root: root)
        defer { model.stop(); try? FileManager.default.removeItem(at: root) }
        model.setDraft(attempt.body, key: attempt.key)
        try model.record(attempt, key: attempt.key)
        await model.send(channel: attempt.channel, root: nil)
        #expect(model.outbox[attempt.key] == attempt)
        #expect(model.error?.contains("unconfirmed") == true)
        model.discardUnconfirmed(key: attempt.key)
        #expect(model.outbox[attempt.key] == nil)
        #expect(model.drafts[attempt.key] == attempt.body)
    }

    @Test func secondPageMarkerConfirmsAnEditedPostAndRetainsTheNewDraft() async throws {
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let model = try workspace("pages", root: root)
        defer { model.stop(); try? FileManager.default.removeItem(at: root) }
        model.setDraft("next message", key: attempt.key)
        try model.record(attempt, key: attempt.key)
        await model.send(channel: attempt.channel, root: nil)
        #expect(model.error == nil)
        #expect(model.outbox[attempt.key] == nil)
        #expect(model.drafts[attempt.key] == "next message")
    }
}
