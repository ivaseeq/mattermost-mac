import CryptoKit
import Foundation
import MattermostSwift
import Security

struct ClientError: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}

struct Account: Codable, Equatable {
    let server: URL
    let userID: String
    let username: String

    static func normalize(_ input: String) throws -> URL {
        let input = input.trimmingCharacters(in: .whitespacesAndNewlines)
        let raw = input.contains("://") ? input : "https://\(input)"
        guard var parts = URLComponents(string: raw),
              let host = parts.host?.lowercased(), !host.isEmpty,
              parts.user == nil, parts.password == nil,
              parts.query == nil, parts.fragment == nil else {
            throw ClientError("Enter a Mattermost server address, including its installation path if needed.")
        }
        parts.host = host
        parts.scheme = parts.scheme?.lowercased()
        if (parts.scheme == "https" && parts.port == 443) || (parts.scheme == "http" && parts.port == 80) {
            parts.port = nil
        }
        guard let url = parts.url else { throw ClientError("Invalid server address.") }
        return try MattermostConfiguration(serverURL: url, authentication: .none).serverURL
    }

    var scope: String {
        SHA256.hash(data: Data((server.absoluteString + "\n" + userID).utf8))
            .map { String(format: "%02x", $0) }.joined()
    }
}

enum Credentials {
    static func query(_ account: Account) -> [String: Any] {
        [kSecClass as String: kSecClassGenericPassword,
         kSecAttrService as String: "io.github.ivaseeq.mattermost-mac.session",
         kSecAttrAccount as String: account.scope]
    }

    static func save(_ token: String, for account: Account) throws {
        let query = query(account)
        let fields: [String: Any] = [kSecValueData as String: Data(token.utf8),
                                     kSecAttrAccessible as String: kSecAttrAccessibleWhenUnlockedThisDeviceOnly]
        var result = SecItemUpdate(query as CFDictionary, fields as CFDictionary)
        if result == errSecItemNotFound {
            result = SecItemAdd(query.merging(fields) { _, new in new } as CFDictionary, nil)
        }
        try check(result)
    }

    static func load(_ account: Account) throws -> String {
        var query = query(account)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        try check(SecItemCopyMatching(query as CFDictionary, &result))
        guard let data = result as? Data, let token = String(data: data, encoding: .utf8) else {
            throw ClientError("The saved session could not be read. Sign in again.")
        }
        return token
    }

    static func remove(_ account: Account) throws {
        let status = SecItemDelete(query(account) as CFDictionary)
        if status != errSecItemNotFound { try check(status) }
    }

    private static func check(_ status: OSStatus) throws {
        guard status == errSecSuccess else {
            throw ClientError(SecCopyErrorMessageString(status, nil) as String? ?? "Keychain error \(status)")
        }
    }
}

/// Authenticated API traffic stays on the explicitly selected server.
final class ServerTransport: NSObject, URLSessionTaskDelegate, Sendable {
    static func session() -> URLSession {
        let config = URLSessionConfiguration.ephemeral
        config.httpShouldSetCookies = false
        config.httpCookieStorage = nil
        config.urlCredentialStorage = nil
        config.timeoutIntervalForRequest = 30
        config.timeoutIntervalForResource = 300
        return URLSession(configuration: config, delegate: ServerTransport(), delegateQueue: nil)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                    completionHandler: @escaping @Sendable (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}
