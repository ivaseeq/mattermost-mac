import AppKit
import ApplicationServices
import Foundation
import Security

struct E2EFailure: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}

extension AXUIElement {
    func attribute<T>(_ key: String) -> T? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(self, key as CFString, &value) == .success else { return nil }
        return value as? T
    }

    var role: String { attribute(kAXRoleAttribute) ?? "" }
    var children: [AXUIElement] { attribute(kAXChildrenAttribute) ?? [] }
    var isInput: Bool { ["AXTextField", "AXTextArea", "AXComboBox"].contains(role) }

    func named(_ alternatives: [String], prefix: Bool = false) -> Bool {
        let labels: [String] = [kAXTitleAttribute, kAXDescriptionAttribute, kAXIdentifierAttribute, "AXPlaceholderValue"]
            .compactMap { attribute($0) }
        return alternatives.contains { needle in
            labels.contains {
                prefix ? $0.lowercased().hasPrefix(needle.lowercased()) : $0.caseInsensitiveCompare(needle) == .orderedSame
            }
        }
    }

    func displays(_ text: String) -> Bool {
        !isInput && (named([text]) || (attribute(kAXValueAttribute) as String?) == text)
    }
}

@MainActor
struct PostroomWindow {
    let pid: pid_t
    var application: AXUIElement { AXUIElementCreateApplication(pid) }

    func find(_ predicate: (AXUIElement) -> Bool, in root: AXUIElement? = nil) -> AXUIElement? {
        var pending = root.map { [$0] } ?? (application.attribute(kAXWindowsAttribute) as [AXUIElement]? ?? [])
        for _ in 0..<2500 {
            guard let item = pending.popLast() else { break }
            if predicate(item) { return item }
            pending.append(contentsOf: item.children.reversed())
        }
        return nil
    }

    func wait(_ description: String, seconds: Int = 20, _ predicate: (AXUIElement) -> Bool) async throws -> AXUIElement {
        try await until(description, seconds: seconds) { find(predicate) }
    }

    func action(_ names: [String], prefix: Bool = false) async throws -> AXUIElement {
        try await wait(names[0]) { $0.named(names, prefix: prefix) && self.isAction($0) }
    }

    func input(_ names: [String]) async throws -> AXUIElement {
        try await wait(names[0]) { $0.isInput && $0.named(names) }
    }

    func isAction(_ item: AXUIElement) -> Bool {
        var actions: CFArray?
        return AXUIElementCopyActionNames(item, &actions) == .success
            && (actions as? [String])?.contains(kAXPressAction) == true
    }

    func openThread(for message: String) async throws {
        let body = try await wait("sent message") { $0.displays(message) }
        var cursor: AXUIElement? = body
        for _ in 0..<6 {
            guard let row = cursor else { break }
            if let action = find({
                $0.named(["Open thread", "Reply", "View thread"], prefix: true) && self.isAction($0)
            }, in: row) {
                try click(action)
                return
            }
            cursor = row.attribute(kAXParentAttribute)
        }
        throw E2EFailure("The sent message has no accessible thread action.")
    }

    func click(_ item: AXUIElement) throws {
        guard AXUIElementPerformAction(item, kAXPressAction as CFString) == .success else {
            throw E2EFailure("The window rejected an accessibility press.")
        }
    }

    func fill(_ item: AXUIElement, _ text: String, secret: Bool = false) async throws {
        // Only keyboard events are sent to the fixture PID. Never use the shared pasteboard.
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else {
            throw E2EFailure("Bring Postroom to the foreground in the disposable macOS test session.")
        }
        guard AXUIElementSetAttributeValue(item, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success else {
            throw E2EFailure("The target field cannot receive accessibility focus.")
        }
        _ = try await until("focus in the target input", seconds: 3) {
            (item.attribute(kAXFocusedAttribute) as Bool?) == true ? true : nil
        }
        try key(0, flags: .maskCommand)
        try key(0, text: text)
        _ = try await until("the value in the target input", seconds: 3) {
            let value: String = item.attribute(kAXValueAttribute) ?? ""
            return (secret ? !value.isEmpty && value.count == text.count : value == text) ? true : nil
        }
    }

    private func key(_ code: CGKeyCode, flags: CGEventFlags = [], text: String? = nil) throws {
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else {
            throw E2EFailure("Postroom lost focus while entering input.")
        }
        for down in [true, false] {
            guard let event = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down) else {
                throw E2EFailure("Could not create a keyboard event.")
            }
            event.flags = flags
            if let text {
                let units = Array(text.utf16)
                event.keyboardSetUnicodeString(stringLength: units.count, unicodeString: units)
            }
            event.postToPid(pid)
        }
    }

    func screenshot(_ url: URL) throws {
        let rows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
        guard let window = (rows as? [[String: Any]])?.first(where: {
            $0[kCGWindowOwnerPID as String] as? Int32 == pid && $0[kCGWindowLayer as String] as? Int == 0
        }), let id = window[kCGWindowNumber as String] as? Int else {
            throw E2EFailure("The fixture window has no on-screen window ID.")
        }
        let action = Process()
        action.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
        action.arguments = ["-x", "-l", String(id), url.path]
        try action.run()
        action.waitUntilExit()
        guard action.terminationStatus == 0 else {
            throw E2EFailure("The selected window screenshot failed. Check Screen Recording access.")
        }
    }

    func rssKiB() throws -> Int {
        let output = Pipe()
        let action = Process()
        action.executableURL = URL(fileURLWithPath: "/bin/ps")
        action.arguments = ["-p", String(pid), "-o", "rss="]
        action.standardOutput = output
        try action.run()
        action.waitUntilExit()
        let raw = String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        guard action.terminationStatus == 0, let result = Int(raw.trimmingCharacters(in: .whitespacesAndNewlines)) else {
            throw E2EFailure("The fixture process did not expose RSS.")
        }
        return result
    }
}

@MainActor
func until<Value>(_ description: String, seconds: Int = 20, _ check: () async throws -> Value?) async throws -> Value {
    let deadline = ContinuousClock.now + .seconds(seconds)
    repeat {
        if let match = try await check() { return match }
        try await Task.sleep(for: .milliseconds(100))
    } while ContinuousClock.now < deadline
    throw E2EFailure("Timed out waiting for \(description).")
}

final class RejectRedirect: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}

struct Scenario: Decodable {
    let serverVersion: String
    let channel: String
    let channelID: String
    let search: String
    let alternate: String
    let alternateID: String
    let sent: String
    let reply: String
    let draft: String
}

struct Peer {
    let base: URL
    let token: String
    private let session = URLSession(configuration: .ephemeral, delegate: RejectRedirect(), delegateQueue: nil)

    struct Post: Decodable { let id: String; let message: String }
    struct Page: Decodable { let posts: [String: Post] }

    func posts(in channel: String) async throws -> [Post] {
        let data = try await request("channels/\(channel)/posts?per_page=40")
        return Array(try JSONDecoder().decode(Page.self, from: data).posts.values)
    }

    func reply(to root: String, in channel: String, text: String) async throws {
        _ = try await request("posts", ["root_id": root, "channel_id": channel, "message": text])
    }

    private func request(_ path: String, _ body: [String: String]? = nil) async throws -> Data {
        guard let url = URL(string: "/api/v4/" + path, relativeTo: base)?.absoluteURL else {
            throw E2EFailure("Invalid fixture API path.")
        }
        var input = URLRequest(url: url, timeoutInterval: 10)
        input.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        if let body {
            input.httpMethod = "POST"
            input.setValue("application/json", forHTTPHeaderField: "Content-Type")
            input.httpBody = try JSONEncoder().encode(body)
        }
        let (data, response) = try await session.data(for: input)
        guard let reply = response as? HTTPURLResponse, (200..<300).contains(reply.statusCode) else {
            throw E2EFailure("The synthetic peer request failed.")
        }
        return data
    }
}

@main
struct MacOSE2E {
    @MainActor
    static func main() async {
        do { try await run() }
        catch {
            FileHandle.standardError.write(Data((error.localizedDescription + "\n").utf8))
            exit(1)
        }
    }

    @MainActor
    static func run() async throws {
        let args = CommandLine.arguments
        guard args.count == 4 else {
            throw E2EFailure("Usage: postroom-e2e /path/to/Postroom.app scenario.json screenshot.png")
        }
        guard AXIsProcessTrusted() else {
            throw E2EFailure("Grant Accessibility to the terminal or driver in the disposable macOS test session.")
        }
        let environment = ProcessInfo.processInfo.environment
        func required(_ name: String) throws -> String {
            guard let value = environment[name], !value.isEmpty else { throw E2EFailure("Missing \(name).") }
            return value
        }
        guard let base = URL(string: try required("MM_TEST_URL")),
              ["http", "https"].contains(base.scheme ?? ""),
              ["localhost", "127.0.0.1", "[::1]"].contains(base.host ?? ""),
              base.user == nil, base.password == nil, base.query == nil, base.fragment == nil,
              base.path.isEmpty || base.path == "/" else {
            throw E2EFailure("Use a disposable loopback Mattermost fixture.")
        }
        let scenario = try JSONDecoder().decode(Scenario.self, from: Data(contentsOf: URL(fileURLWithPath: args[2])))
        guard [scenario.channelID, scenario.alternateID].allSatisfy({ $0.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil }) else {
            throw E2EFailure("Expected an unmodified fixture scenario.")
        }
        let peer = Peer(base: base, token: try required("MM_TEST_TOKEN_B"))
        _ = try await peer.posts(in: scenario.channelID)

        let app = URL(fileURLWithPath: args[1])
        let appBundle = Bundle(url: app)
        guard appBundle?.bundleIdentifier == "io.github.ivaseeq.postroom",
              NSRunningApplication.runningApplications(withBundleIdentifier: "io.github.ivaseeq.postroom").isEmpty else {
            throw E2EFailure("Use a packaged Postroom.app in a fresh synthetic macOS profile with no other Postroom open.")
        }
        try requireNoSavedPostroomSession()
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        configuration.addsToRecentItems = false
        configuration.createsNewApplicationInstance = true
        configuration.environment = environment.filter { !$0.key.hasPrefix("MM_TEST_") }
        let running = try await NSWorkspace.shared.openApplication(at: app, configuration: configuration)
        defer { running.terminate() }
        let ui = PostroomWindow(pid: running.processIdentifier)

        let serverNames = ["Server address", "Server URL", "server", "server-address", "Mattermost server"]
        let usernameNames = ["Username", "Email or username", "Username or email", "Login", "login-name", "username"]
        let passwordNames = ["Password", "password", "password-input"]
        let searchNames = ["Find a channel", "Search channels", "Filter channels", "Search conversations", "channel-search"]
        let composerNames = ["Message", "Write a message", "Message draft", "channel-composer", "composer"]
        try await ui.fill(ui.input(serverNames), base.absoluteString)
        try await ui.fill(ui.input(usernameNames), try required("MM_TEST_USER_A"))
        try await ui.fill(ui.input(passwordNames), try required("MM_TEST_PASSWORD_A"), secret: true)
        let loginStarted = ContinuousClock.now
        try ui.click(await ui.action(["Sign in", "Log in"]))
        let search = try await ui.input(searchNames)
        let loginToSearchMs = milliseconds(since: loginStarted)

        try await ui.fill(search, scenario.search)
        guard ui.find({ $0.named([scenario.alternate], prefix: true) && ui.isAction($0) }) == nil else {
            throw E2EFailure("The alternate channel remained in the filtered result.")
        }
        try ui.click(await ui.action([scenario.channel], prefix: true))
        _ = try await ui.wait("seeded channel history") {
            $0.displays("The launch checklist is in this channel. Can you take the smoke tests?")
        }
        try await ui.fill(ui.input(composerNames), scenario.sent)
        try ui.click(await ui.action(["Send message", "Send"]))
        let root = try await until("the peer to read the UI-created post") {
            try await peer.posts(in: scenario.channelID).first { $0.message == scenario.sent }
        }

        try await ui.openThread(for: scenario.sent)
        _ = try await ui.input(["Write a reply", "Reply", "Reply draft", "thread-composer", "reply-composer"])
        let replyStarted = ContinuousClock.now
        try await peer.reply(to: root.id, in: scenario.channelID, text: scenario.reply)
        _ = try await ui.wait("the peer reply in the open thread") { $0.displays(scenario.reply) }
        let peerToVisibleMs = milliseconds(since: replyStarted)

        try await ui.fill(ui.input(composerNames), scenario.draft)
        try await ui.fill(ui.input(searchNames), "")
        try ui.click(await ui.action([scenario.alternate], prefix: true))
        _ = try await ui.wait("alternate channel history") {
            $0.displays("The reading notes are ready. Keep follow-up questions in this channel.")
        }
        let returnStarted = ContinuousClock.now
        try ui.click(await ui.action([scenario.channel], prefix: true))
        _ = try await ui.wait("the restored channel draft") {
            $0.isInput && $0.named(composerNames) && ($0.attribute(kAXValueAttribute) as String?) == scenario.draft
        }
        let returnToDraftMs = milliseconds(since: returnStarted)
        guard !(try await peer.posts(in: scenario.channelID)).contains(where: { $0.message == scenario.draft }) else {
            throw E2EFailure("The unsent draft reached the server.")
        }

        try await ui.openThread(for: scenario.sent)
        _ = try await ui.wait("the visible synthetic conversation for the screenshot") { $0.displays(scenario.reply) }
        try ui.screenshot(URL(fileURLWithPath: args[3]))
        try await Task.sleep(for: .seconds(2))
        var rss: [Int] = []
        for _ in 0..<5 {
            rss.append(try ui.rssKiB())
            try await Task.sleep(for: .milliseconds(250))
        }

        let receipt: [String: Any] = [
            "productVersion": appBundle?.infoDictionary?["CFBundleShortVersionString"] as? String ?? "unknown",
            "serverVersion": scenario.serverVersion,
            "loginToChannelSearchMs": loginToSearchMs,
            "peerPostToVisibleReplyMs": peerToVisibleMs,
            "warmChannelReturnToDraftMs": returnToDraftMs,
            "rssKiBSamples": rss,
            "surface": "packaged Postroom.app",
            "verified": ["password sign-in", "channel search", "channel send", "peer reply in thread", "unsent draft restoration"],
        ]
        let json = try JSONSerialization.data(withJSONObject: receipt, options: [.sortedKeys])
        try ui.click(await ui.action(["Sign out", "Log out"]))
        _ = try await ui.input(serverNames)
        try requireNoSavedPostroomSession()
        print(String(decoding: json, as: UTF8.self))
    }

    static func requireNoSavedPostroomSession() throws {
        // Query presence only. Never read or display the credential value.
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "io.github.ivaseeq.postroom.session.v1",
            kSecAttrAccount as String: "last-session",
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        let status = SecItemCopyMatching(query as CFDictionary, nil)
        guard status == errSecItemNotFound else {
            throw E2EFailure("The Postroom credential is present or cannot be verified. Use a fresh macOS test profile.")
        }
    }

    static func milliseconds(since start: ContinuousClock.Instant) -> Int64 {
        let time = start.duration(to: .now).components
        return time.seconds * 1000 + time.attoseconds / 1_000_000_000_000_000
    }
}
