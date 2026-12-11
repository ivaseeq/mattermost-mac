import AppKit
import MattermostSwift
import SwiftUI
import UserNotifications

enum SignInMethod: String, CaseIterable {
    case password = "Password", token = "Access token", browser = "Browser SSO"
}

@MainActor
final class Session: ObservableObject {
    @Published var workspace: Workspace?
    @Published var busy = false
    @Published var error: String?
    let browser = BrowserLogin()
    private let accountKey = "MattermostMac.lastAccount"
    private var restored = false

    func restore() {
        guard !restored else { return }
        restored = true
        guard let data = UserDefaults.standard.data(forKey: accountKey),
              let account = try? JSONDecoder().decode(Account.self, from: data) else { return }
        do {
            let token = try Credentials.load(account)
            try open(account: account, token: token, transport: ServerTransport.session())
        } catch { self.error = error.localizedDescription }
    }

    func signIn(server input: String, method: SignInMethod, login: String, secret: String, mfa: String) async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        error = nil
        do {
            let server = try Account.normalize(input)
            let transport = ServerTransport.session()
            let token: String
            switch method {
            case .token: token = secret.trimmingCharacters(in: .whitespacesAndNewlines)
            case .password:
                token = try await MattermostClient.login(serverURL: server, loginID: login, password: secret,
                    mfaToken: mfa.isEmpty ? nil : mfa, urlSession: transport).token
            case .browser:
                token = try await browser.token(server: server, clientID: login, transport: transport)
            }
            let client = try MattermostClient(serverURL: server, token: token, urlSession: transport)
            let me = try await client.currentUser()
            let account = Account(server: server, userID: me.id, username: me.username)
            try Task.checkCancellation()
            try Credentials.save(token, for: account)
            UserDefaults.standard.set(try JSONEncoder().encode(account), forKey: accountKey)
            try open(account: account, token: token, transport: transport)
        } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
    }

    private func open(account: Account, token: String, transport: URLSession) throws {
        let current = Workspace(account: account, client: try MattermostClient(
            serverURL: account.server, token: token, urlSession: transport), transport: transport, token: token)
        current.invalidSession = { [weak self, weak current] in
            guard let self, let current, self.workspace === current else { return }
            current.stop()
            self.clearNotifications(scope: current.account.scope)
            UserDefaults.standard.removeObject(forKey: self.accountKey)
            self.workspace = nil
            do {
                try Credentials.remove(current.account)
                self.error = "Your session expired. Sign in again to recover your drafts."
            } catch { self.error = error.localizedDescription }
        }
        workspace = current
    }

    private func clearNotifications(scope: String) {
        guard Bundle.main.bundleURL.pathExtension == "app" else { return }
        Task {
            let center = UNUserNotificationCenter.current()
            let delivered = await center.deliveredNotifications().map(\.request.identifier)
            center.removeDeliveredNotifications(withIdentifiers: delivered.filter { $0.hasPrefix(scope) })
        }
    }

    func signOut() {
        guard let workspace else { return }
        do {
            try Credentials.remove(workspace.account)
            workspace.stop()
            clearNotifications(scope: workspace.account.scope)
            UserDefaults.standard.removeObject(forKey: accountKey)
            self.workspace = nil
            try workspace.store.erase()
        } catch { self.error = error.localizedDescription }
    }
}

struct Team: Codable, Identifiable, Hashable {
    let id: String
    let name: String
    let title: String
    init(_ team: MattermostTeam) { id = team.id; name = team.name; title = team.displayName }
}

struct Room: Codable, Identifiable, Hashable {
    let id: String
    let team: String
    let name: String
    let title: String
    let type: String

    init(_ channel: MattermostChannel) {
        id = channel.id
        team = channel.teamId ?? ""
        name = channel.name
        title = channel.displayName
        type = channel.type
    }
    var direct: Bool { type == "D" || type == "G" }
    var icon: String {
        switch type {
        case "D": return "person"
        case "G": return "person.2"
        case "P": return "lock"
        default: return "number"
        }
    }
}

struct Attachment: Codable, Equatable, Identifiable {
    let id: String
    let name: String
}
