import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

/// Sends the real request to the server, then drops its successful response before the client sees it.
private final class DropCreateResponse: URLProtocol, @unchecked Sendable {
    override class func canInit(with request: URLRequest) -> Bool {
        request.url?.host == "127.0.0.1" && request.httpMethod == "POST"
            && request.url?.path == "/api/v4/posts"
    }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        var forwarded = request
        // URLProtocol may receive a stream in place of URLRequest.httpBody.
        if forwarded.httpBody == nil, let stream = forwarded.httpBodyStream {
            stream.open()
            defer { stream.close() }
            var buffer = [UInt8](repeating: 0, count: 8192)
            var bytes = Data()
            while true {
                let read = stream.read(&buffer, maxLength: buffer.count)
                guard read > 0 else { break }
                bytes.append(contentsOf: buffer.prefix(read))
            }
            forwarded.httpBody = bytes
        }
        let peer = URLSession(configuration: .ephemeral)
        peer.dataTask(with: forwarded) { [self] _, response, error in
            defer { peer.finishTasksAndInvalidate() }
            let committed = (response as? HTTPURLResponse).map { (200..<300).contains($0.statusCode) } ?? false
            client?.urlProtocol(self, didFailWithError: error ?? URLError(committed ? .networkConnectionLost : .badServerResponse))
        }.resume()
    }
    override func stopLoading() {}
}

@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_URL"] != nil))
@MainActor
struct DeliveryRecoveryTests {
    @Test func lostAcknowledgementSurvivesProcessRestart() async throws {
        let env = ProcessInfo.processInfo.environment
        let url = try Account.normalize(try #require(env["MM_TEST_URL"]))
        try #require(url.host == "127.0.0.1")
        let token = try #require(env["MM_TEST_TOKEN_A"])
        let channel = try #require(env["MM_TEST_CHANNEL"])
        let observer = try MattermostClient(serverURL: url, token: #require(env["MM_TEST_TOKEN_B"]))
        let a = try MattermostClient(serverURL: url, token: token)
        let user = try await a.currentUser()
        let account = Account(server: url, userID: user.id, username: user.username)
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }

        let badConfig = URLSessionConfiguration.ephemeral
        badConfig.protocolClasses = [DropCreateResponse.self]
        let badSession = URLSession(configuration: badConfig)
        let writer = Workspace(account: account, client: a, transport: badSession, token: token, storageRoot: directory)
        let message = "recover-" + UUID().uuidString
        writer.setDraft(message, key: channel)
        await writer.send(channel: channel, root: nil)
        #expect(writer.outbox[channel] != nil)
        #expect(writer.drafts[channel] == message)
        writer.stop()

        let socket = ServerTransport.session()
        let restored = Workspace(account: account, client: a, transport: socket, token: token, storageRoot: directory)
        defer { restored.stop() }
        await restored.send(channel: channel, root: nil)
        #expect(restored.outbox[channel] == nil)
        #expect(restored.drafts[channel] == nil)
        let page = try await observer.posts(channelID: channel, perPage: 100)
        let copies = page.posts.values.filter { $0.message == message }
        #expect(copies.count == 1)
        if let sent = copies.first { _ = try await a.deletePost(id: sent.id) }
    }
}
