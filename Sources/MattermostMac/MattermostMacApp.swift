import SwiftUI
import UserNotifications

extension Notification.Name {
    static let searchMessages = Notification.Name("MattermostMac.searchMessages")
    static let chooseRoom = Notification.Name("MattermostMac.chooseRoom")
    static let composeMessage = Notification.Name("MattermostMac.composeMessage")
}

struct NotificationDestination: Equatable {
    let request = UUID()
    let post: String
    let account: String
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate, ObservableObject {
    @Published var destination: NotificationDestination?
    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
        if Bundle.main.bundleURL.pathExtension == "app" { UNUserNotificationCenter.current().delegate = self }
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse) async {
        let info = response.notification.request.content.userInfo
        guard let post = info["post"] as? String, let scope = info["account"] as? String else { return }
        await MainActor.run {
            destination = NotificationDestination(post: post, account: scope)
        }
    }
}

#if !MMAC_BENCHMARK
@main
#endif
struct MattermostMacApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) var delegate
    @StateObject private var session = Session()
    @State private var readyScope: String?
    @State private var notice: NotificationDestination?

    var body: some Scene {
        Window("Mattermost", id: "workspace") {
            Group {
                if let workspace = session.workspace {
                    WorkspaceView(workspace: workspace, signOut: session.signOut)
                        .id(workspace.account.scope)
                        .task {
                            await workspace.start()
                            if workspace.active && !Task.isCancelled { readyScope = workspace.account.scope }
                        }
                        .onReceive(delegate.$destination) { target in
                            if let target, target.account == workspace.account.scope {
                                workspace.routingNotification = true
                                notice = target
                            } else {
                                notice = nil
                                workspace.routingNotification = false
                                if let target {
                                    Task { if delegate.destination == target { delegate.destination = nil } }
                                }
                            }
                        }
                        .task(id: readyScope == workspace.account.scope ? notice : nil) {
                            guard readyScope == workspace.account.scope, let target = notice else { return }
                            let arrived = await workspace.openPost(target.post)
                            guard workspace.active, !Task.isCancelled, delegate.destination == target else { return }
                            if arrived {
                                workspace.readingWindow?.makeKeyAndOrderFront(nil)
                                NSApp.activate(ignoringOtherApps: true)
                            }
                            delegate.destination = nil
                        }
                        .onDisappear { readyScope = nil }
                } else { LoginView(session: session) }
            }
            .frame(minWidth: 720, minHeight: 460)
            .onAppear { session.restore() }
            .onReceive(NotificationCenter.default.publisher(for: NSApplication.willTerminateNotification)) { _ in
                session.workspace?.saveReadingPosition()
                session.workspace?.flushSnapshots()
            }
            .onOpenURL { url in
                if let workspace = session.workspace { Task { await workspace.openLink(url) } }
            }
            .alert("Account", isPresented: Binding(get: { session.error != nil }, set: { if !$0 { session.error = nil } })) {
                Button("OK") { session.error = nil }
            } message: { Text(session.error ?? "") }
        }
        .defaultSize(width: 1100, height: 760)
        .commands {
            CommandMenu("Conversation") {
                Button("Find Messages…") { NotificationCenter.default.post(name: .searchMessages, object: nil) }
                    .keyboardShortcut("f")
                Button("Switch Channel…") { NotificationCenter.default.post(name: .chooseRoom, object: nil) }
                    .keyboardShortcut("k")
                Button("Focus Composer") { NotificationCenter.default.post(name: .composeMessage, object: nil) }
                    .keyboardShortcut("l")
            }
        }
        Settings {
            AppearanceSettings()
        }

    }
}

struct LoginView: View {
    @ObservedObject var session: Session
    @State private var address = ""
    @State private var method = SignInMethod.password
    @State private var login = ""
    @State private var secret = ""
    @State private var mfa = ""
    @State private var attempt: Task<Void, Never>?

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Label("Mattermost", systemImage: "bubble.left.and.bubble.right.fill")
                .font(.title.bold()).foregroundStyle(.tint)
            Text("Sign in to your workspace").font(.title2.weight(.semibold))
            VStack(alignment: .leading, spacing: 6) {
                Text("Server address")
                TextField("https://chat.example.com", text: $address).accessibilityLabel("Server address").accessibilityIdentifier("serverAddress")
            }
            Picker("Sign-in method", selection: $method) {
                ForEach(SignInMethod.allCases, id: \.self) { Text($0.rawValue).tag($0) }
            }.pickerStyle(.segmented).labelsHidden()
            switch method {
            case .password:
                TextField("Email or username", text: $login).accessibilityIdentifier("loginUser")
                SecureField("Password", text: $secret).accessibilityIdentifier("loginPassword")
                TextField("MFA code (if required)", text: $mfa)
            case .token: SecureField("Personal access token", text: $secret)
            case .browser:
                TextField("Public OAuth client ID (optional)", text: $login)
                Text("Register a public OAuth client with the callback \(OAuthRequest.callback), or leave the ID empty to use dynamic registration.")
                    .font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
            }
            HStack {
                Button(method == .browser ? "Continue in Browser" : "Sign In") {
                    attempt = Task { await session.signIn(server: address, method: method, login: login, secret: secret, mfa: mfa) }
                }.buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction)
                    .disabled(session.busy || address.isEmpty || (method == .password && login.isEmpty) || (method != .browser && secret.isEmpty))
                if session.busy {
                    ProgressView().controlSize(.small)
                    Button("Cancel") { attempt?.cancel() }
                }
            }
        }
        .textFieldStyle(.roundedBorder).controlSize(.large).frame(width: 380).padding(36)
        .onChange(of: method) { secret = ""; login = ""; mfa = "" }
    }
}

struct AppearanceSettings: View {
    @AppStorage("messageTextSize") private var textSize = 14.0
    var body: some View {
        Form {
            Stepper("Message text size: " + String(Int(textSize)) + " pt", value: $textSize, in: 11...24)
            Text("Conversation preview").font(.system(size: textSize))
        }.formStyle(.grouped).frame(width: 350).padding(10)
    }
}
