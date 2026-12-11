import AppKit
import Network
import CryptoKit
import Foundation

struct OAuthRequest {
    static let callback = "http://127.0.0.1:47673/oauth/callback"
    let server: URL
    let clientID: String
    let verifier: String
    let state: String

    init(server: URL, clientID: String) {
        self.server = server
        self.clientID = clientID
        verifier = Self.randomValue()
        state = Self.randomValue()
    }

    private static func randomValue() -> String {
        var rng = SystemRandomNumberGenerator()
        return base64url(Data((0..<32).map { _ in UInt8.random(in: .min ... .max, using: &rng) }))
    }

    private static func base64url(_ data: Data) -> String {
        data.base64EncodedString().replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
    }

    static func register(server: URL, transport: URLSession) async throws -> String {
        var request = URLRequest(url: server.appending(path: "api/v4/oauth/apps/register"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONSerialization.data(withJSONObject: [
            "redirect_uris": [callback], "client_name": "Mattermost Mac", "token_endpoint_auth_method": "none"
        ])
        let (data, response) = try await transport.data(for: request)
        struct Registration: Decodable { let client_id: String }
        guard let response = response as? HTTPURLResponse, (200..<300).contains(response.statusCode),
              let registration = try? JSONDecoder().decode(Registration.self, from: data), !registration.client_id.isEmpty else {
            throw ClientError("Browser sign-in requires dynamic client registration on this server and permission for the callback " + callback + ". Contact your administrator or use another sign-in method.")
        }
        return registration.client_id
    }

    var authorizationURL: URL {
        let challenge = Self.base64url(Data(SHA256.hash(data: Data(verifier.utf8))))
        return server.appending(path: "oauth/authorize").appending(queryItems: [
            .init(name: "client_id", value: clientID), .init(name: "response_type", value: "code"),
            .init(name: "redirect_uri", value: Self.callback), .init(name: "state", value: state),
            .init(name: "code_challenge", value: challenge), .init(name: "code_challenge_method", value: "S256")
        ])
    }

    func code(from callback: URL) throws -> String {
        guard let parts = URLComponents(url: callback, resolvingAgainstBaseURL: false),
              parts.scheme == "http", parts.host == "127.0.0.1", parts.path == "/oauth/callback",
              parts.port == 47673, parts.user == nil, parts.password == nil, parts.fragment == nil,
              let items = parts.queryItems, items.filter({ $0.name == "state" }).map(\.value) == [state],
              items.filter({ $0.name == "code" }).count == 1,
              let code = items.first(where: { $0.name == "code" })?.value, !code.isEmpty else {
            throw ClientError("Browser sign-in was declined or the callback did not match this request.")
        }
        return code
    }

    func exchange(_ code: String, session: URLSession) async throws -> String {
        var request = URLRequest(url: server.appending(path: "oauth/access_token"))
        request.httpMethod = "POST"
        request.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
        var parts = URLComponents()
        parts.queryItems = [.init(name: "client_id", value: clientID), .init(name: "code", value: code),
                            .init(name: "grant_type", value: "authorization_code"),
                            .init(name: "redirect_uri", value: Self.callback), .init(name: "code_verifier", value: verifier)]
        request.httpBody = parts.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B").data(using: .utf8)
        let (data, response) = try await session.data(for: request)
        struct Token: Decodable { let access_token: String }
        guard let response = response as? HTTPURLResponse, (200..<300).contains(response.statusCode),
              let token = try? JSONDecoder().decode(Token.self, from: data), !token.access_token.isEmpty else {
            throw ClientError("The server declined the OAuth exchange. Check the public client ID and callback URL.")
        }
        return token.access_token
    }
}

@MainActor
final class BrowserLogin {
    private var receiver: OAuthReceiver?
    func cancel() { receiver?.cancel() }

    func token(server: URL, clientID: String, transport: URLSession) async throws -> String {
        let key = "MattermostMac.loopbackOAuthClient." + server.absoluteString
        let registered: String
        if !clientID.isEmpty { registered = clientID }
        else if let cached = UserDefaults.standard.string(forKey: key) { registered = cached }
        else {
            registered = try await OAuthRequest.register(server: server, transport: transport)
            UserDefaults.standard.set(registered, forKey: key)
        }
        let request = OAuthRequest(server: server, clientID: registered)
        let receiver = OAuthReceiver()
        self.receiver = receiver
        defer { self.receiver = nil }
        let code = try await receiver.receive(request) {
            guard NSWorkspace.shared.open(request.authorizationURL) else { throw ClientError("Could not open the sign-in browser.") }
        }
        return try await request.exchange(code, session: transport)
    }
}
