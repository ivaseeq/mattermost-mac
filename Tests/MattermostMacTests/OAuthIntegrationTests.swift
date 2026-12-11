import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_OAUTH"] == "1",
                "Enable dynamic registration for the loopback fixture and set MM_TEST_OAUTH=1."))
@MainActor
struct OAuthIntegrationTests {
    @Test func registerAuthorizeAndExchangePKCE() async throws {
        let env = ProcessInfo.processInfo.environment
        let address = try #require(env["MM_TEST_URL"])
        let server = try Account.normalize(address)
        try #require(["127.0.0.1", "localhost", "[::1]"].contains(server.host ?? ""))
        let bearer = try #require(env["MM_TEST_TOKEN_A"])
        let session = ServerTransport.session()
        defer { session.invalidateAndCancel() }
        let clientID = try await OAuthRequest.register(server: server, transport: session)
        let oauth = OAuthRequest(server: server, clientID: clientID)
        let parts = try #require(URLComponents(url: oauth.authorizationURL, resolvingAgainstBaseURL: false))
        let items = try #require(parts.queryItems)
        let form = Dictionary(uniqueKeysWithValues: items.map { ($0.name, $0.value ?? "") })

        // The synthetic user's authenticated consent substitutes for interactive browser approval.
        var approval = URLRequest(url: server.appending(path: "oauth/authorize"))
        approval.httpMethod = "POST"
        approval.setValue("application/json", forHTTPHeaderField: "Content-Type")
        approval.setValue("Bearer " + bearer, forHTTPHeaderField: "Authorization")
        approval.httpBody = try JSONEncoder().encode(form)
        let (data, response) = try await session.data(for: approval)
        try #require((response as? HTTPURLResponse)?.statusCode == 200)
        struct Redirect: Decodable { let redirect: URL }
        let callback = try JSONDecoder().decode(Redirect.self, from: data).redirect
        let receiver = OAuthReceiver()
        let code = try await receiver.receive(oauth) {
            Task {
                // Use the real local listener just as the browser would after consent.
                _ = try? await session.data(from: callback)
            }
        }
        let token = try await oauth.exchange(code, session: session)
        let original = try MattermostClient(serverURL: server, token: bearer, urlSession: session)
        let authorized = try MattermostClient(serverURL: server, token: token, urlSession: session)
        let expected = try await original.currentUser()
        let actual = try await authorized.currentUser()
        #expect(actual.id == expected.id)
    }
}
