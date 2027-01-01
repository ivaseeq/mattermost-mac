import AppKit
import ApplicationServices
import CoreGraphics
import CryptoKit
import Darwin
import Foundation
import LocalAuthentication
import Security
import SystemConfiguration

struct E2EFailure: LocalizedError {
    let message: String
    let exitCode: Int32
    init(_ message: String, exitCode: Int32 = 1) {
        self.message = message
        self.exitCode = exitCode
    }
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

    func roomAction(_ name: String) async throws -> AXUIElement {
        try await wait(name) { self.isRoomAction($0, named: name) }
    }

    func isRoomAction(_ item: AXUIElement, named name: String) -> Bool {
        // Slint's selectable list-item bridges to AXStaticText with its full
        // label in AXValue, even when the painted text is ellipsized.
        item.displays(name) && isAction(item)
    }

    func input(_ names: [String]) async throws -> AXUIElement {
        try await wait(names[0]) { $0.isInput && $0.named(names) }
    }

    func isAction(_ item: AXUIElement) -> Bool {
        var actions: CFArray?
        return (item.attribute(kAXEnabledAttribute) as Bool?) != false
            && AXUIElementCopyActionNames(item, &actions) == .success
            && (actions as? [String])?.contains(kAXPressAction) == true
    }

    func threadAction(for message: String, id: String) async throws -> AXUIElement {
        if let item = find({ $0.named(["thread-" + id]) && self.isAction($0) }) { return item }
        return try await actionAboveMessage(message, labels: ["Open thread", "View thread"])
    }

    func actionAboveMessage(_ message: String, labels: [String]) async throws -> AXUIElement {
        let body = try await wait("the synthetic message") { $0.displays(message) }
        var cursor: AXUIElement? = body
        for _ in 0..<6 {
            guard let row = cursor else { break }
            let hits = descendants(of: row).filter {
                $0.named(labels, prefix: true) && self.isAction($0)
            }
            if hits.count == 1, let action = hits.first { return action }
            if hits.count > 1 { break }
            cursor = row.attribute(kAXParentAttribute)
        }
        // AccessKit can flatten unlabeled layouts. In that case the opener is
        // the nearest button directly above this specific message body.
        if let bodyBox = frame(body) {
            let candidates = descendants(of: application).compactMap { action -> (AXUIElement, CGFloat)? in
                guard action.named(labels, prefix: true), isAction(action), let box = frame(action),
                      box.maxX >= bodyBox.minX, box.minX <= bodyBox.maxX else { return nil }
                let distance = bodyBox.minY - box.midY
                return (-5...48).contains(distance) ? (action, abs(distance)) : nil
            }.sorted { $0.1 < $1.1 }
            if let first = candidates.first, candidates.count == 1 || first.1 < candidates[1].1 {
                return first.0
            }
        }
        throw E2EFailure("The message has no unambiguous accessible action: \(labels[0]).")
    }

    func openOriginalAction(for message: String) async throws -> AXUIElement {
        let body = try await wait("the synthetic mention result") { $0.displays(message) }
        var cursor: AXUIElement? = body
        for _ in 0..<6 {
            guard let row = cursor else { break }
            let hits = descendants(of: row).filter { $0.named(["Open original"]) && self.isAction($0) }
            if hits.count == 1, let action = hits.first { return action }
            if hits.count > 1 { break }
            cursor = row.attribute(kAXParentAttribute)
        }
        if let bodyBox = frame(body) {
            let below = descendants(of: application).compactMap { action -> (AXUIElement, CGFloat)? in
                guard action.named(["Open original"]), isAction(action), let box = frame(action),
                      box.maxX >= bodyBox.minX, box.minX <= bodyBox.maxX,
                      (0...75).contains(box.midY - bodyBox.midY) else { return nil }
                return (action, box.midY - bodyBox.midY)
            }.sorted { $0.1 < $1.1 }
            if let first = below.first, below.count == 1 || first.1 < below[1].1 { return first.0 }
        }
        throw E2EFailure("The mention result has no unambiguous Open original action.")
    }

    private func descendants(of item: AXUIElement) -> [AXUIElement] {
        var result: [AXUIElement] = []
        var pending = [item]
        while let visited = pending.popLast(), result.count < 2500 {
            result.append(visited)
            pending.append(contentsOf: visited.children)
        }
        return result
    }

    func dailyReturnModeControls() -> [(newline: Bool, send: Bool, ready: Bool)] {
        let windows: [AXUIElement] = application.attribute(kAXWindowsAttribute) ?? []
        return windows.flatMap { descendants(of: $0) }.compactMap { item in
            guard item.role == "AXButton" else { return nil }
            let newline = item.named(["Message Return behavior, Return inserts a new line"])
            let send = item.named(["Message Return behavior, Return sends"])
            guard newline || send else { return nil }
            var owner: pid_t = 0
            guard AXUIElementGetPid(item, &owner) == .success, owner == pid else { return nil }
            let ready = (item.attribute(kAXEnabledAttribute) as Bool?) == true && isAction(item)
            return (newline: newline, send: send, ready: ready)
        }
    }

    func dailyThreadPanel(rootText: String) -> (preview: CGRect, editor: CGRect)? {
        guard let editor = find({
            $0.isInput && ($0.attribute(kAXIdentifierAttribute) as String?) == "reply-draft-editor"
        }), let editorBox = frame(editor), !editorBox.isEmpty,
              let close = find({ $0.named(["Close thread"]) && self.isAction($0) }),
              let closeBox = frame(close), !closeBox.isEmpty else { return nil }
        // The packaged panel renders the parent text between its header and the editor.
        // Its editor describes the author, so the destination is witnessed by the preview.
        var preview: CGRect?
        _ = find { item in
            guard item.role == "AXStaticText",
                  [kAXValueAttribute, kAXTitleAttribute, kAXDescriptionAttribute].contains(where: {
                      (item.attribute($0) as String?) == rootText
                  }),
                  let box = self.frame(item), !box.isEmpty,
                  box.minX <= editorBox.midX, editorBox.midX <= box.maxX,
                  closeBox.maxY <= box.minY, box.maxY <= editorBox.minY else { return false }
            preview = box
            return true
        }
        guard let preview else { return nil }
        return (preview, editorBox)
    }

    func showsDailyReply(_ text: String, id: String, rootText: String) -> Bool {
        guard let panel = dailyThreadPanel(rootText: rootText) else { return false }
        return find({ list in
            guard list.role == "AXList", let box = self.frame(list),
                  box.minX <= panel.editor.midX, panel.editor.midX <= box.maxX,
                  box.minX <= panel.preview.midX, panel.preview.midX <= box.maxX,
                  panel.preview.maxY <= box.minY, box.maxY <= panel.editor.minY,
                  let row = self.find({ ($0.attribute(kAXIdentifierAttribute) as String?) == "post-" + id }, in: list),
                  let rowBox = self.frame(row), rowBox.intersects(box) else { return false }
            return self.find({
                $0.displays(text) && self.frame($0).map { $0.intersects(box) } == true
            }, in: row) != nil
        }) != nil
    }

    private func frame(_ item: AXUIElement) -> CGRect? {
        guard let position = item.attribute(kAXPositionAttribute) as CFTypeRef?,
              let dimensions = item.attribute(kAXSizeAttribute) as CFTypeRef?,
              CFGetTypeID(position) == AXValueGetTypeID(), CFGetTypeID(dimensions) == AXValueGetTypeID() else { return nil }
        var point = CGPoint.zero
        var size = CGSize.zero
        guard AXValueGetValue(position as! AXValue, .cgPoint, &point),
              AXValueGetValue(dimensions as! AXValue, .cgSize, &size),
              size.width > 0, size.height > 0 else { return nil }
        return CGRect(origin: point, size: size)
    }

    func pointerClick(_ item: AXUIElement) throws {
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid, let box = frame(item) else {
            throw E2EFailure("The foreground fixture control has no clickable screen bounds.")
        }
        let location = CGPoint(x: box.midX, y: box.midY)
        for type in [CGEventType.leftMouseDown, .leftMouseUp] {
            guard let event = CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: location, mouseButton: .left) else {
                throw E2EFailure("Could not create a pointer event.")
            }
            event.post(tap: .cghidEventTap)
        }
    }

    func isFocused(_ item: AXUIElement) -> Bool {
        if (item.attribute(kAXFocusedAttribute) as Bool?) == true { return true }
        guard let focused = application.attribute(kAXFocusedUIElementAttribute) as CFTypeRef?,
              CFGetTypeID(focused) == AXUIElementGetTypeID() else { return false }
        return CFEqual(item, focused)
    }

    func click(_ item: AXUIElement) throws {
        guard AXUIElementPerformAction(item, kAXPressAction as CFString) == .success else {
            throw E2EFailure("The window rejected an accessibility press.")
        }
    }

    func fill(_ item: AXUIElement, _ text: String, secret: Bool = false) async throws {
        if !secret, (item.attribute(kAXValueAttribute) as String?) == text { return }
        try await focus(item)
        // AX writes avoid a duplicate physical character before the Unicode
        // payload when the current macOS input source is not Latin. Return,
        // Escape, and pointer Send below still exercise native input paths.
        if AXUIElementSetAttributeValue(item, kAXValueAttribute as CFString, text as CFString) != .success {
            try key(0, flags: .maskCommand)
            try key(0, text: text)
        }
        let label: String = item.attribute(kAXTitleAttribute) ?? item.attribute(kAXDescriptionAttribute) ?? "unnamed field"
        _ = try await until("the value in the target input: \(label)", seconds: 5) {
            let value: String = item.attribute(kAXValueAttribute) ?? ""
            return (secret ? !value.isEmpty && value.count == text.count : value == text) ? true : nil
        }
    }

    func focus(_ item: AXUIElement) async throws {
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else {
            throw E2EFailure("Bring Postroom to the foreground in the disposable macOS test session.")
        }
        guard AXUIElementSetAttributeValue(item, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success else {
            throw E2EFailure("The target field cannot receive accessibility focus.")
        }
        _ = try await until("focus in the target input", seconds: 3) {
            isFocused(item) ? true : nil
        }
    }

    enum KeyMilestone: String {
        case focusChecked = "finalEditToQuitFocusCheckedMs"
        case downCreated = "finalEditToQuitDownCreatedMs"
        case downPosted = "finalEditToQuitDownPostReturnedMs"
        case upCreated = "finalEditToQuitUpCreatedMs"
        case upPosted = "finalEditToQuitUpPostReturnedMs"
    }

    // Events go to the fixture PID and never use the shared pasteboard.
    func key(_ code: CGKeyCode, flags: CGEventFlags = [], text: String? = nil,
             record: ((KeyMilestone) -> Void)? = nil) throws {
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else {
            throw E2EFailure("Postroom lost focus while entering input.")
        }
        record?(.focusChecked)
        for down in [true, false] {
            guard let event = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down) else {
                throw E2EFailure("Could not create a keyboard event.")
            }
            record?(down ? .downCreated : .upCreated)
            event.flags = flags
            if let text {
                let units = Array(text.utf16)
                event.keyboardSetUnicodeString(stringLength: units.count, unicodeString: units)
            }
            event.postToPid(pid)
            record?(down ? .downPosted : .upPosted)
        }
    }

    func timelineMarkers(_ tag: String, topInset: Double = 115, bottomInset: Double = 125) -> [(String, Double)] {
        guard let window = find({ $0.role == "AXWindow" }), let outer = frame(window) else { return [] }
        return descendants(of: window).compactMap { item -> (String, Double)? in
            let value: String = item.attribute(kAXValueAttribute) ?? item.attribute(kAXTitleAttribute) ?? ""
            guard value.range(of: "^PERF " + tag + " [0-9]{3}$", options: .regularExpression) != nil,
                  let box = frame(item), box.minY >= outer.minY + topInset, box.maxY <= outer.maxY - bottomInset else { return nil }
            return (value, Double(box.minY - outer.minY))
        }.sorted { $0.1 < $1.1 }
    }

    func dragTimeline(_ from: Double, _ to: Double) async throws {
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid,
              let list = find({ item in item.role == "AXList" && (frame(item)?.width ?? 0) > 400 }),
              let outer = frame(list) else {
            throw E2EFailure("Could not address the foreground fixture timeline.")
        }
        let top = outer.minY + 4
        let height = outer.height - 8
        func post(_ kind: CGEventType, _ fraction: Double) throws {
            let point = CGPoint(x: outer.maxX - 7, y: top + fraction * height)
            guard let event = CGEvent(mouseEventSource: nil, mouseType: kind,
                                      mouseCursorPosition: point, mouseButton: .left) else {
                throw E2EFailure("The fixture scrollbar did not accept pointer input.")
            }
            event.post(tap: .cghidEventTap)
        }
        try post(.mouseMoved, from)
        try await Task.sleep(for: .milliseconds(170))
        try post(.leftMouseDown, from)
        for step in 1...18 {
            try post(.leftMouseDragged, from + (to - from) * Double(step) / 18)
            try await Task.sleep(for: .milliseconds(15))
        }
        try post(.leftMouseUp, to)
        try await Task.sleep(for: .milliseconds(250))
    }

    func windowSize() throws -> CGSize {
        guard let window = find({ $0.role == "AXWindow" }), let box = frame(window) else {
            throw E2EFailure("The fixture window has no accessible size.")
        }
        return box.size
    }

    func resize(width: Double, height: Double) async throws {
        guard let window = find({ $0.role == "AXWindow" }) else { throw E2EFailure("No fixture window to resize.") }
        var size = CGSize(width: width, height: height)
        guard let value = AXValueCreate(.cgSize, &size),
              AXUIElementSetAttributeValue(window, kAXSizeAttribute as CFString, value) == .success else {
            throw E2EFailure("The fixture window rejected an accessibility resize.")
        }
        _ = try await until("window width \(width)") {
            abs((try windowSize()).width - width) < 3 ? true : nil
        }
        // The window frame changes before the renderer commits its new AX tree.
        try await Task.sleep(for: .milliseconds(350))
    }

    func widthOfHeading(_ heading: String) async throws -> Double {
        guard let window = find({ $0.role == "AXWindow" }), let windowFrame = frame(window) else {
            throw E2EFailure("No fixture window frame for its heading.")
        }
        let title = try await wait("exact channel heading") {
            guard $0.role == "AXStaticText", $0.displays(heading), let box = frame($0) else { return false }
            return box.minY - windowFrame.minY < 100
        }
        return Double(frame(title)?.width ?? 0)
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

    func sampleFootprint(script: String, report: String) throws {
        let sampler = Process()
        let output = Pipe()
        sampler.executableURL = URL(fileURLWithPath: "/usr/bin/swift")
        sampler.arguments = [script, String(pid)]
        sampler.environment = ProcessInfo.processInfo.environment.filter { !$0.key.hasPrefix("MM_TEST_") }
        sampler.standardOutput = output
        try sampler.run()
        let data = output.fileHandleForReading.readDataToEndOfFile()
        sampler.waitUntilExit()
        guard sampler.terminationStatus == 0 else {
            throw E2EFailure("Process-tree footprint sampling failed.")
        }
        try data.write(to: URL(fileURLWithPath: report), options: .atomic)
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
func until<Value>(_ description: String, seconds: Int = 20, pollMs: Int = 100, _ check: () async throws -> Value?) async throws -> Value {
    let deadline = ContinuousClock.now + .seconds(seconds)
    repeat {
        if let match = try await check() { return match }
        try await Task.sleep(for: .milliseconds(pollMs))
    } while ContinuousClock.now < deadline
    throw E2EFailure("Timed out waiting for \(description).")
}

struct FixtureTOTP {
    let key: SymmetricKey
    let enrollmentStep: Int

    init(environment: [String: String]) throws {
        guard let encodedKey = environment["MM_TEST_TOTP_KEY"],
              let keyBytes = Data(base64Encoded: encodedKey), keyBytes.count == 20,
              let step = environment["MM_TEST_TOTP_ENROLLMENT_STEP"].flatMap(Int.init),
              (1...Int(Date().timeIntervalSince1970 / 30) + 1).contains(step) else {
            throw E2EFailure("Expected a synthetic TOTP account from integration/fixture.py up --totp.")
        }
        self.key = SymmetricKey(data: keyBytes)
        self.enrollmentStep = step
    }

    func code(at step: Int) -> String {
        var counter = UInt64(step).bigEndian
        let digest = withUnsafeBytes(of: &counter) {
            Array(HMAC<Insecure.SHA1>.authenticationCode(for: Data($0), using: key))
        }
        let offset = Int(digest[digest.count - 1] & 15)
        let number = digest[offset..<offset + 4].reduce(UInt32(0)) { ($0 << 8) | UInt32($1) } & 0x7fff_ffff
        return String(format: "%06d", Int(number % 1_000_000))
    }

    @MainActor
    func freshStep() async throws -> Int {
        // Mattermost marks the enrollment step as used. Leave time for AX
        // input and submission before the fresh code's 30-second period ends.
        try await until("a fresh synthetic TOTP period", seconds: 55, pollMs: 250) {
            let now = Int(Date().timeIntervalSince1970)
            let step = now / 30
            return step > enrollmentStep && now % 30 <= 10 ? step : nil
        }
    }

    func rejectedCode() throws -> String {
        let step = Int(Date().timeIntervalSince1970 / 30)
        // Exclude the pinned server's neighboring periods and leave margin
        // for a period boundary while entering the code.
        let nearbyCodes = Set(((step - 4)...(step + 4)).map { code(at: $0) })
        guard let wrong = (0...nearbyCodes.count).map({ String(format: "%06d", $0) })
            .first(where: { !nearbyCodes.contains($0) }) else {
            throw E2EFailure("Could not choose a distinct synthetic rejection code.")
        }
        return wrong
    }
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
    let returnProbe: String?
    let reply: String
    let draft: String
}

struct Peer {
    let base: URL
    let token: String
    private let session = URLSession(configuration: .ephemeral, delegate: RejectRedirect(), delegateQueue: nil)

    struct Post: Decodable {
        let id: String
        let message: String
        let channel_id: String?
        let root_id: String?
        let user_id: String?
    }
    struct Page: Decodable { let posts: [String: Post] }
    struct Unread: Decodable { let msg_count: Int }
    struct ThreadUnread: Decodable { let unread_replies: Int }

    func posts(in channel: String, perPage: Int = 40) async throws -> [Post] {
        let data = try await request("channels/\(channel)/posts?per_page=\(perPage)")
        return Array(try JSONDecoder().decode(Page.self, from: data).posts.values)
    }

    func threadPosts(root: String) async throws -> [Post] {
        let data = try await request("posts/\(root)/thread")
        return Array(try JSONDecoder().decode(Page.self, from: data).posts.values)
    }

    func verifiedUserID(username: String? = nil) async throws -> String {
        struct User: Decodable { let id: String; let username: String }
        let user = try JSONDecoder().decode(User.self, from: await request("users/me"))
        guard username == nil || user.username == username,
              user.id.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil else {
            throw E2EFailure("The fixture token did not identify the expected synthetic user.")
        }
        return user.id
    }

    func joinedChannelIDs() async throws -> Set<String> {
        struct Channel: Decodable { let id: String }
        let data = try await request("users/me/channels")
        let ids = try JSONDecoder().decode([Channel].self, from: data).map(\.id)
        guard ids.allSatisfy({ $0.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil }) else {
            throw E2EFailure("Invalid fixture channel inventory.")
        }
        return Set(ids)
    }

    func reply(to root: String, in channel: String, text: String) async throws {
        _ = try await request("posts", ["root_id": root, "channel_id": channel, "message": text])
    }

    func dailyReply(to root: String, in channel: String, text: String) async throws -> Post {
        let response = try await request("posts", ["root_id": root, "channel_id": channel, "message": text])
        return try JSONDecoder().decode(Post.self, from: response)
    }

    func armDailySend(token: String) async throws {
        guard token.range(of: "^[A-Za-z0-9_-]+$", options: .regularExpression) != nil,
              let url = URL(string: "/__daily/arm", relativeTo: base)?.absoluteURL else {
            throw E2EFailure("Invalid daily fixture arm request.")
        }
        var input = URLRequest(url: url, timeoutInterval: 10)
        input.httpMethod = "POST"
        input.httpBody = Data()
        input.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        let (_, response) = try await session.data(for: input)
        guard (response as? HTTPURLResponse)?.statusCode == 204 else {
            throw E2EFailure("The daily fixture refused to arm the explicit Send.")
        }
    }

    func send(in channel: String, text: String) async throws {
        _ = try await request("posts", ["channel_id": channel, "message": text])
    }

    func delete(_ id: String) async throws {
        guard id.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil else {
            throw E2EFailure("Expected a synthetic post ID.")
        }
        _ = try await request("posts/\(id)", method: "DELETE")
    }

    func unread(in channel: String) async throws -> Int {
        let data = try await request("users/me/channels/\(channel)/unread")
        return try JSONDecoder().decode(Unread.self, from: data).msg_count
    }

    func unreadReplies(team: String, root: String) async throws -> Int {
        guard [team, root].allSatisfy({ $0.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil }) else {
            throw E2EFailure("Expected fixture team and thread IDs.")
        }
        let data = try await request("users/me/teams/\(team)/threads/\(root)")
        return try JSONDecoder().decode(ThreadUnread.self, from: data).unread_replies
    }

    private func request(_ path: String, _ body: [String: String]? = nil, method: String = "GET") async throws -> Data {
        guard let url = URL(string: "/api/v4/" + path, relativeTo: base)?.absoluteURL else {
            throw E2EFailure("Invalid fixture API path.")
        }
        var input = URLRequest(url: url, timeoutInterval: 10)
        input.httpMethod = method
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

struct DraftPostCounter {
    struct Snapshot: Decodable, Equatable {
        let runID: String
        let attempts: Int
        let complete: Bool
    }

    let base: URL
    private let session = URLSession(configuration: .ephemeral, delegate: RejectRedirect(), delegateQueue: nil)

    func snapshot() async throws -> Snapshot {
        let url = base.appendingPathComponent("__postroom_fixture/post-attempts")
        let (data, response) = try await session.data(for: URLRequest(url: url, timeoutInterval: 5))
        guard (response as? HTTPURLResponse)?.statusCode == 200,
              let value = try? JSONDecoder().decode(Snapshot.self, from: data),
              value.complete, !value.runID.isEmpty, value.attempts >= 0 else {
            throw E2EFailure("Draft-exit POST attempt evidence is unavailable.")
        }
        return value
    }

    func prove() async throws -> Snapshot {
        let before = try await snapshot()
        guard before.attempts == 0 else {
            throw E2EFailure("Draft-exit checks require a fresh POST attempt counter.")
        }
        var control = URLRequest(url: base.appendingPathComponent("api/v4/posts"), timeoutInterval: 5)
        control.httpMethod = "POST"
        let (_, response) = try await session.data(for: control)
        let after = try await snapshot()
        guard [401, 403].contains((response as? HTTPURLResponse)?.statusCode ?? 0),
              after.runID == before.runID, after.attempts == 1 else {
            throw E2EFailure("The rejected synthetic POST did not increment the counter exactly once.")
        }
        return after
    }

    func verify(_ baseline: Snapshot) async throws {
        let current = try await snapshot()
        guard current.runID == baseline.runID else {
            throw E2EFailure("Draft-exit POST attempt evidence was interrupted by a relay restart.")
        }
        guard current == baseline else {
            throw E2EFailure("The fixture relay observed an unexpected message POST attempt.")
        }
    }
}

@main
struct MacOSE2E {
    private enum DraftExit: String {
        case quitChannel = "quit-channel"
        case quitThread = "quit-thread"
        case closeChannel = "close-channel"
        case closeThread = "close-thread"

        var quits: Bool { self == .quitChannel || self == .quitThread }
        var isThread: Bool { self == .quitThread || self == .closeThread }
    }

    private enum DailyStage: String {
        case setup, fixture, package, profile, launch, identity, login, workspace
        case channelSearch = "channel_search"
        case channelSearchBaseline = "channel_search_baseline"
        case channelSearchTree = "channel_search_tree_unavailable"
        case channelSearchMissing = "channel_search_input_missing"
        case channelSearchAmbiguous = "channel_search_ambiguous"
        case channelSearchFocus = "channel_search_focus"
        case channelSearchWrite = "channel_search_write"
        case channelSearchReadback = "channel_search_readback"
        case channelSearchFilter = "channel_search_filter"
        case channelSearchTarget = "channel_search_target"
        case channelSearchPress = "channel_search_press"
        case channelHistory = "channel_history"
        case returnProbeMode = "return_probe_mode"
        case returnProbeModeMissing = "return_probe_mode_missing"
        case returnProbeModeAmbiguous = "return_probe_mode_ambiguous"
        case returnProbeModeNotReady = "return_probe_mode_not_ready"
        case returnProbeModeWrong = "return_probe_mode_wrong"
        case returnProbeEditor = "return_probe_editor"
        case returnProbeFocus = "return_probe_focus"
        case returnProbeAXSet = "return_probe_ax_set"
        case returnProbeReadback = "return_probe_readback"
        case returnProbeCaret = "return_probe_caret"
        case returnProbeKey = "return_probe_key"
        case returnProbeNewline = "return_probe_newline"
        case returnProbePostCheck = "return_probe_post_check"
        case prepareSend = "prepare_send"
        case arm, send
        case rootReadback = "root_readback"
        case threadOpener = "thread_opener"
        case threadPanel = "thread_panel"
        case peerReply = "peer_reply"
        case replyVisible = "reply_visible"
        case serverReadback = "server_readback"
        case signOut = "sign_out"
        case quit, complete

        static func returnModeStatus(_ controls: [(newline: Bool, send: Bool, ready: Bool)]) -> Self {
            guard let control = controls.first else { return .returnProbeModeMissing }
            guard controls.count == 1, control.newline != control.send else { return .returnProbeModeAmbiguous }
            guard control.ready else { return .returnProbeModeNotReady }
            return control.newline ? .returnProbeMode : .returnProbeModeWrong
        }
    }

    private static func dailyStage(_ stage: DailyStage) {
        guard CommandLine.arguments.last == "--daily-ax-only" else { return }
        FileHandle.standardError.write(Data("POSTROOM_DAILY_STAGE=\(stage.rawValue)\n".utf8))
    }

    @MainActor
    private static func openDailyChannel(
        _ ui: PostroomWindow, searchNames: [String], scenario: Scenario
    ) async throws {
        var lastStage: DailyStage?
        func report(_ stage: DailyStage) {
            if lastStage != stage {
                dailyStage(stage)
                lastStage = stage
            }
        }
        func owned(_ element: AXUIElement) -> Bool {
            var owner: pid_t = 0
            return AXUIElementGetPid(element, &owner) == .success && owner == ui.pid
        }
        typealias Sample = (window: AXUIElement, input: AXUIElement, alternate: [AXUIElement], targets: [AXUIElement])
        func currentWindow() -> AXUIElement? {
            guard NSWorkspace.shared.frontmostApplication?.processIdentifier == ui.pid,
                  let windows: [AXUIElement] = ui.application.attribute(kAXWindowsAttribute),
                  windows.count == 1, let window = windows.first, owned(window) else {
                report(.channelSearchTree)
                return nil
            }
            return window
        }
        func sample() -> Sample? {
            guard let window = currentWindow() else { return nil }
            var pending = [window]
            var inputs: [AXUIElement] = []
            var alternate: [AXUIElement] = []
            var targets: [AXUIElement] = []
            for _ in 0..<2500 {
                guard let item = pending.popLast() else { break }
                if item.isInput && item.named(searchNames) && owned(item) { inputs.append(item) }
                if item.displays(scenario.alternate) && owned(item) { alternate.append(item) }
                if ui.isRoomAction(item, named: scenario.channel) && owned(item) { targets.append(item) }
                var children: CFTypeRef?
                switch AXUIElementCopyAttributeValue(item, kAXChildrenAttribute as CFString, &children) {
                case .success:
                    guard let nodes = children as? [AXUIElement] else {
                        report(.channelSearchTree)
                        return nil
                    }
                    pending.append(contentsOf: nodes)
                case .noValue, .attributeUnsupported:
                    break
                default:
                    report(.channelSearchTree)
                    return nil
                }
            }
            guard pending.isEmpty else { report(.channelSearchTree); return nil }
            guard inputs.count <= 1, alternate.count <= 1, targets.count <= 1 else {
                report(.channelSearchAmbiguous)
                return nil
            }
            guard let input = inputs.first else { report(.channelSearchMissing); return nil }
            return (window, input, alternate, targets)
        }

        report(.channelSearchBaseline)
        let baseline = try await until("the unfiltered channel search") { () -> Sample? in
            guard let current = sample() else { return nil }
            report(.channelSearchBaseline)
            guard let alternate = current.alternate.first, ui.isAction(alternate) else { return nil }
            return current
        }
        let input = baseline.input
        func sameField(_ current: Sample) -> Bool {
            CFEqual(current.window, baseline.window) && CFEqual(current.input, input)
        }
        func exactFocus() -> Bool {
            guard let window = currentWindow(), CFEqual(window, baseline.window),
                  let focused: AXUIElement = ui.application.attribute(kAXFocusedUIElementAttribute) else {
                return false
            }
            return CFEqual(focused, input)
        }
        report(.channelSearchFocus)
        guard let beforeFocus = sample(), sameField(beforeFocus),
              AXUIElementSetAttributeValue(input, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success else {
            report(.channelSearchFocus)
            throw E2EFailure("Could not focus the exact channel search field.")
        }
        _ = try await until("focus in the exact channel search", seconds: 3) { () -> Bool? in
            let focused = exactFocus()
            report(.channelSearchFocus)
            return focused ? true : nil
        }
        report(.channelSearchWrite)
        guard let beforeWrite = sample(), sameField(beforeWrite), exactFocus(),
              AXUIElementSetAttributeValue(input, kAXValueAttribute as CFString, scenario.search as CFString) == .success else {
            report(.channelSearchWrite)
            throw E2EFailure("Could not write to the exact channel search field.")
        }
        report(.channelSearchReadback)
        func matchesFilter(_ current: Sample) -> Bool {
            sameField(current) && (current.input.attribute(kAXValueAttribute) as String?) == scenario.search
        }
        _ = try await until("exact channel search input", seconds: 5) { () -> Bool? in
            guard let current = sample() else { return nil }
            let focused = exactFocus()
            report(.channelSearchReadback)
            return focused && matchesFilter(current) ? true : nil
        }
        report(.channelSearchFilter)
        _ = try await until("the unrelated channel to leave the filtered results") { () -> Bool? in
            guard let current = sample() else { return nil }
            report(.channelSearchFilter)
            return matchesFilter(current) && current.alternate.isEmpty ? true : nil
        }
        report(.channelSearchTarget)
        let target = try await until("the exact filtered channel action") { () -> AXUIElement? in
            guard let current = sample() else { return nil }
            report(.channelSearchTarget)
            guard matchesFilter(current), current.alternate.isEmpty else { return nil }
            return current.targets.first
        }
        report(.channelSearchPress)
        let changed = E2EFailure("The exact filtered channel action changed before the press.")
        guard let beforePress = sample() else { throw changed }
        guard matchesFilter(beforePress), beforePress.alternate.isEmpty,
              beforePress.targets.count == 1, let exactTarget = beforePress.targets.first,
              CFEqual(exactTarget, target), ui.isRoomAction(exactTarget, named: scenario.channel),
              let window = currentWindow(), CFEqual(window, baseline.window) else {
            report(.channelSearchPress)
            throw changed
        }
        try ui.click(exactTarget)
    }

    @MainActor private static var draftExitStage = "driver_setup"
    @MainActor private static var draftExitOldProcess: DraftExitProcess?
    @MainActor private static var draftExitNewProcess: DraftExitProcess?
    @MainActor private static var draftExitTiming: (action: Int64, observed: Int64, baseline: Bool)?
    @MainActor private static var draftExitMilestones: [String: Int64] = [:]

    @MainActor
    static func main() async {
        dailyStage(.setup)
        do { try await run() }
        catch {
            if CommandLine.arguments.last == "--daily-ax-only" {
                exit(1)
            }
            let code = (error as? E2EFailure)?.exitCode ?? 1
            if code == 1, let rawMode = ProcessInfo.processInfo.environment["MM_TEST_DRAFT_EXIT"],
               let mode = DraftExit(rawValue: rawMode) {
                var evidence: [String: Any] = ["scenario": mode.rawValue, "failureStage": draftExitStage]
                if let process = draftExitOldProcess {
                    evidence["oldPID"] = process.pid
                    evidence["executableSHA256"] = process.sha256
                }
                if let process = draftExitNewProcess {
                    evidence["newPID"] = process.pid
                    evidence["newExecutableSHA256"] = process.sha256
                }
                if let timing = draftExitTiming {
                    evidence["finalEditToExitActionMs"] = timing.action
                    evidence["finalEditToObservedProcessExitMs"] = timing.observed
                    evidence["baselineStillOnDiskBeforeExitAction"] = timing.baseline
                }
                for (key, value) in draftExitMilestones { evidence[key] = value }
                if let data = try? JSONSerialization.data(withJSONObject: evidence, options: [.sortedKeys]) {
                    print(String(decoding: data, as: UTF8.self))
                }
            }
            FileHandle.standardError.write(Data((error.localizedDescription + "\n").utf8))
            exit(code)
        }
    }

    @MainActor
    static func run() async throws {
        let args = CommandLine.arguments
        if args.dropFirst().first == "--draft-exit-preflight" {
            guard args.count == 2 else {
                throw E2EFailure("Usage: postroom-e2e --draft-exit-preflight")
            }
            let console = draftExitConsole()
            let accessibilityTrusted = AXIsProcessTrusted()
            let graphicsSessionMatchesConsole = console.matchesProcess && activeGraphicsSessionMatchesConsole()
            let result = [
                "consoleSessionPresent": console.present,
                "consoleMatchesProcess": console.matchesProcess,
                "approvedConsoleMatches": console.matchesApproval,
                "accessibilityTrusted": accessibilityTrusted,
                "graphicsSessionMatchesConsole": graphicsSessionMatchesConsole,
                "consoleAndAXReady": console.matchesApproval && graphicsSessionMatchesConsole && accessibilityTrusted,
            ]
            let json = try JSONSerialization.data(withJSONObject: result, options: [.sortedKeys])
            print(String(decoding: json, as: UTF8.self))
            return
        }
        guard args.count == 4 else {
            throw E2EFailure("Usage: postroom-e2e /path/to/Postroom.app scenario.json screenshot.png|--daily-ax-only")
        }
        guard AXIsProcessTrusted() else {
            throw E2EFailure("Grant Accessibility to the terminal or driver in the disposable macOS test session.")
        }
        let environment = ProcessInfo.processInfo.environment
        let dailyAXOnly = args[3] == "--daily-ax-only"
        if dailyAXOnly {
            let blockedModes = ["MM_TEST_DRAFT_EXIT", "MM_TEST_DRAFT_EXIT_DELAY_CONTROL",
                                "MM_TEST_INSTALL_PHASE", "MM_TEST_NOTIFICATION_PERMISSION",
                                "MM_TEST_KEEP_WINDOW", "MM_TEST_FOOTPRINT_CSV"]
            guard environment["RUNNER_ENVIRONMENT"] == "github-hosted",
                  environment["RUNNER_OS"] == "macOS", environment["RUNNER_ARCH"] == "ARM64",
                  blockedModes.allSatisfy({ environment[$0] == nil }),
                  !environment.keys.contains(where: { $0.hasPrefix("MM_TEST_") && $0.hasSuffix("_ONLY") }) else {
                throw E2EFailure("Use the AX-only check on the approved fresh hosted ARM64 VM.")
            }
        }
        let draftExitDelayControl = environment["MM_TEST_DRAFT_EXIT_DELAY_CONTROL"] == "1"
        let draftExit: DraftExit?
        if let mode = environment["MM_TEST_DRAFT_EXIT"] {
            guard let selected = DraftExit(rawValue: mode),
                  !environment.contains(where: {
                      $0.key.hasPrefix("MM_TEST_") && $0.key.hasSuffix("_ONLY") && $0.value == "1"
                  }),
                  environment["MM_TEST_INSTALL_PHASE"] == nil,
                  environment["MM_TEST_NOTIFICATION_PERMISSION"] == nil,
                  environment["MM_TEST_KEEP_WINDOW"] != "1" else {
                throw E2EFailure("Choose one draft-exit mode: quit-channel, quit-thread, close-channel or close-thread.")
            }
            draftExit = selected
        } else {
            draftExit = nil
        }
        if draftExitDelayControl && draftExit?.quits != true {
            throw E2EFailure("The delayed draft-exit control requires a Command-Q scenario.")
        }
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
        if dailyAXOnly {
            guard base.scheme == "http", base.host == "127.0.0.1",
                  let port = base.port, (1...65535).contains(port) else {
                throw E2EFailure("The AX-only check needs the isolated HTTP fixture on numeric loopback.")
            }
        }
        let scenario = try JSONDecoder().decode(Scenario.self, from: Data(contentsOf: URL(fileURLWithPath: args[2])))
        guard [scenario.channelID, scenario.alternateID].allSatisfy({ $0.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil }) else {
            throw E2EFailure("Expected an unmodified fixture scenario.")
        }
        let older = environment["MM_TEST_OLDER_ONLY"] == "1"
        let perf = environment["MM_TEST_LONG_ONLY"] == "1"
        let realTotp = environment["MM_TEST_TOTP_ONLY"] == "1"
        let relayMfa = environment["MM_TEST_MFA_ONLY"] == "1"
        guard !(realTotp && relayMfa) else {
            throw E2EFailure("Use a direct enrolled fixture or the MFA relay as separate scenarios.")
        }
        let totp = realTotp ? try FixtureTOTP(environment: environment) : nil
        let mfa = relayMfa || realTotp
        let tokenOnly = environment["MM_TEST_TOKEN_ONLY"] == "1"
        guard !(mfa && tokenOnly) else {
            throw E2EFailure("Use the password and access-token scenarios in separate runs.")
        }
        let reconnect = environment["MM_TEST_RECONNECT_ONLY"] == "1"
        let peerBase: URL
        if reconnect || draftExit != nil {
            guard let bypass = URL(string: try required("MM_TEST_PEER_URL")),
                  bypass.scheme == "http", bypass.host == "127.0.0.1",
                  bypass.user == nil, bypass.password == nil, bypass.query == nil, bypass.fragment == nil,
                  bypass.path.isEmpty || bypass.path == "/", base != bypass else {
                throw E2EFailure("Expected separate loopback server and gated client addresses.")
            }
            peerBase = bypass
        } else {
            peerBase = base
        }
        dailyStage(.fixture)
        let postCounter = DraftPostCounter(base: base)
        let peer = Peer(base: peerBase, token: try required("MM_TEST_TOKEN_B"))
        let dailyActors: (author: String, peer: String)?
        let dailyReturnProbe: String?
        let dailyArmToken: String?
        if dailyAXOnly {
            guard scenario.serverVersion == "postroom-synthetic-daily-ax",
                  let probe = scenario.returnProbe, !probe.isEmpty, !probe.contains("\n"),
                  scenario.sent.hasPrefix(probe + " | Send "),
                  scenario.sent.count > (probe + " | Send ").count else {
                throw E2EFailure("Expected the synthetic daily Return and Send markers.")
            }
            let author = Peer(base: base, token: try required("MM_TEST_TOKEN_A"))
            let authorID = try await author.verifiedUserID(username: required("MM_TEST_USER_A"))
            let peerID = try await peer.verifiedUserID()
            guard authorID != peerID else {
                throw E2EFailure("The fixture must use distinct author and peer IDs.")
            }
            dailyActors = (authorID, peerID)
            dailyReturnProbe = probe
            dailyArmToken = try required("MM_TEST_DAILY_ARM_TOKEN")
        } else {
            dailyActors = nil
            dailyReturnProbe = nil
            dailyArmToken = nil
        }
        _ = try await peer.posts(in: scenario.channelID)

        dailyStage(.package)
        let app = URL(fileURLWithPath: args[1])
        let appBundle = Bundle(url: app)
        let draftExitCandidate: DraftExitCandidate?
        if draftExit != nil || dailyAXOnly {
            let sha256 = try required(dailyAXOnly
                ? "MM_TEST_DAILY_EXECUTABLE_SHA256" : "MM_TEST_DRAFT_EXIT_EXECUTABLE_SHA256")
            guard let executable = appBundle?.executableURL?.resolvingSymlinksInPath(),
                  sha256.range(of: "^[a-f0-9]{64}$", options: .regularExpression) != nil else {
                throw E2EFailure("Draft exit requires an executable and its approved SHA-256.")
            }
            let candidate = DraftExitCandidate(executable: executable, sha256: sha256)
            if dailyAXOnly {
                guard executable.path == app.resolvingSymlinksInPath().path + "/Contents/MacOS/postroom",
                      try candidate.executableDigest(at: executable) == sha256 else {
                    throw E2EFailure("The AX-only check needs the exact approved Postroom binary.")
                }
            }
            draftExitCandidate = candidate
        } else {
            draftExitCandidate = nil
        }
        let notificationPermission = environment["MM_TEST_NOTIFICATION_PERMISSION"]
        let installPhase = environment["MM_TEST_INSTALL_PHASE"]
        let installService = environment["MM_TEST_INSTALL_SERVICE"] ?? ""
        let installHome = environment["MM_TEST_INSTALL_HOME"] ?? ""
        let productionID = "io.github.ivaseeq.postroom"
        let bundleID = appBundle?.bundleIdentifier ?? ""
        let disposableID = bundleID.range(of: "^io[.]github[.]ivaseeq[.]postroom[.]notification-test-[a-z0-9]+$", options: .regularExpression) != nil
        let isDisposablePermissionTest = disposableID && ["allow", "deny"].contains(notificationPermission ?? "")
        let isDisposableLinkTest = disposableID && notificationPermission == nil && (environment["MM_TEST_LINK_ONLY"] == "1" || reconnect || environment["MM_TEST_LAYOUT_ONLY"] == "1" || mfa || tokenOnly || perf || older || environment["MM_TEST_CORE_ONLY"] == "1")
        let isInstallTest = ["seed", "upgrade", "rollback"].contains(installPhase ?? "")
            && bundleID.range(of: "^io[.]github[.]ivaseeq[.]postroom[.]install-smoke-[a-zA-Z0-9]+$", options: .regularExpression) != nil
            && installService.range(of: "^io[.]github[.]ivaseeq[.]postroom[.]test[.]postroom-install[.][a-zA-Z0-9]+$", options: .regularExpression) != nil
            && URL(fileURLWithPath: installHome).standardizedFileURL.path.hasPrefix("/tmp/postroom-install.")
            && FileManager.default.fileExists(atPath: installHome)
        let isOlderProfile = older && disposableID
            && installService.range(of: "^io[.]github[.]ivaseeq[.]postroom[.]test[.]postroom-older[.][a-zA-Z0-9]+$", options: .regularExpression) != nil
            && URL(fileURLWithPath: installHome).standardizedFileURL.path.hasPrefix("/tmp/postroom-older.")
            && FileManager.default.fileExists(atPath: installHome)
        let isolatedProfile = isInstallTest || isOlderProfile
        if older && !isOlderProfile { throw E2EFailure("Use the compiled, isolated pagination test credential profile.") }
        guard (notificationPermission == nil && bundleID == productionID) || isDisposablePermissionTest || isDisposableLinkTest || isInstallTest,
              NSRunningApplication.runningApplications(withBundleIdentifier: bundleID).isEmpty,
              NSRunningApplication.runningApplications(withBundleIdentifier: "io.github.ivaseeq.postroom").isEmpty else {
            throw E2EFailure("Use a packaged Postroom.app in a fresh synthetic macOS profile with no other Postroom open.")
        }
        if isolatedProfile {
            guard let executable = appBundle?.executableURL,
                  let binary = try? Data(contentsOf: executable, options: .mappedIfSafe),
                  binary.range(of: Data(installService.utf8)) != nil,
                  binary.range(of: Data("io.github.ivaseeq.postroom.session.v1".utf8)) == nil else {
                throw E2EFailure("Test package is not compiled for the isolated synthetic credential namespace.")
            }
        }
        if draftExit != nil {
            draftExitStage = "fresh_profile"
            try requireDraftExitSession(bundleID: bundleID)
            try requireFreshDraftExitProfile()
        } else if dailyAXOnly {
            dailyStage(.profile)
            try requireDraftExitSession(bundleID: bundleID)
            try requireFreshDraftExitProfile()
        } else {
            try requireNoSavedPostroomSession(service: isolatedProfile ? installService : nil)
        }
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        configuration.addsToRecentItems = false
        configuration.createsNewApplicationInstance = true
        if isolatedProfile {
            // The temporary HOME covers Postroom's draft/outbox profile. A
            // test-only service is compiled into the two scratch packages,
            // not selected by data from the user or environment at runtime.
            configuration.environment = ["HOME": installHome]
        }
        let previousApp = NSWorkspace.shared.frontmostApplication
        let postBaseline: DraftPostCounter.Snapshot?
        if draftExit != nil {
            draftExitStage = "relay_control"
            guard base.scheme == "http", base.host == "127.0.0.1",
                  base.port != peerBase.port else {
                throw E2EFailure("Draft exit requires an HTTP loopback relay separate from peer readback.")
            }
            postBaseline = try await postCounter.prove()
        } else {
            postBaseline = nil
        }
        if draftExit != nil {
            draftExitStage = "fresh_profile"
            try requireDraftExitSession(bundleID: bundleID)
            try requireFreshDraftExitProfile()
            draftExitStage = "launch"
        }
        dailyStage(.launch)
        let running = try await NSWorkspace.shared.openApplication(at: app, configuration: configuration)
        dailyStage(.identity)
        if draftExit != nil { draftExitStage = "process_identity" }
        let initialProcess = try draftExitCandidate?.verify(running)
        if let initialProcess {
            if dailyAXOnly {
                FileHandle.standardError.write(Data("POSTROOM_DAILY_VERIFIED_PID=\(initialProcess.pid)\n".utf8))
            }
            draftExitOldProcess = initialProcess
            draftExitStage = "sign_in"
        }
        defer {
            if environment["MM_TEST_KEEP_WINDOW"] != "1" {
                let ownedForeground = NSWorkspace.shared.frontmostApplication?.processIdentifier == running.processIdentifier
                if !dailyAXOnly || !running.isTerminated { running.terminate() }
                if ownedForeground && !dailyAXOnly { previousApp?.activate() }
            }
        }
        let ui = PostroomWindow(pid: initialProcess?.pid ?? running.processIdentifier)

        let serverNames = ["Server address", "Server URL", "server", "server-address", "Mattermost server"]
        let usernameNames = ["Username", "Email or username", "Username or email", "Login", "login-name", "username"]
        let passwordNames = ["Password", "password", "password-input"]
        let searchNames = ["Channel search", "Find a channel", "Search channels", "Filter channels", "Search conversations", "channel-search"]
        let composerNames = ["Message", "Write a message", "Message draft", "channel-composer", "composer"]
        let replyNames = ["Reply message", "Write a reply", "Reply", "Reply draft", "thread-composer", "reply-composer"]
        if mfa {
            _ = try await ui.wait("honest sign-in browser explanation") {
                $0.displays("Browser SSO does not sign you into Postroom. If your organization requires it, use Mattermost in your browser.")
            }
            try await ui.fill(ui.input(serverNames), "https://example.invalid@127.0.0.1")
            try ui.click(await ui.action(["Open workspace in browser"]))
            _ = try await ui.wait("invalid pasted browser URL stays in Postroom") {
                $0.displays("Enter a Mattermost server address without credentials, query or fragment.")
            }
        }
        dailyStage(.login)
        try await ui.fill(ui.input(serverNames), base.absoluteString)
        if tokenOnly {
            try ui.click(await ui.action(["Access token"]))
            _ = try await ui.wait("token use limited by organization policy") {
                $0.displays("Use a personal access token only if your organization allows it.")
            }
            try await ui.fill(ui.input(["Personal access token"]), try required("MM_TEST_TOKEN_A"), secret: true)
        } else {
            try await ui.fill(ui.input(usernameNames), try required("MM_TEST_USER_A"))
            try await ui.fill(ui.input(passwordNames), try required("MM_TEST_PASSWORD_A"), secret: true)
        }
        let loginStarted = ContinuousClock.now
        try ui.click(await ui.action(["Sign in", "Log in"]))
        if mfa {
            let labels = ["Verification code"]
            let code = try await ui.input(labels)
            _ = try await until("keyboard focus enters the challenged verification field") {
                ui.isFocused(code) ? true : nil
            }
            try await ui.fill(code, try totp?.rejectedCode() ?? "111111", secret: true)
            try ui.click(await ui.action(["Verify and sign in"]))
            _ = try await ui.wait("rejected MFA code error") {
                $0.displays("Mattermost could not verify that code. Try a current code.")
            }
            if relayMfa {
                try ui.click(await ui.action(["Start over"]))
                let password = try await ui.input(passwordNames)
                let server = try await ui.input(serverNames)
                let username = try await ui.input(usernameNames)
                let expectedUsername = try required("MM_TEST_USER_A")
                _ = try await until("password focus and disabled sign-in after starting over") {
                    ui.find({ $0.isInput && $0.named(labels) }) == nil
                        && ui.find({ $0.named(["Sign in"]) && ui.isAction($0) }) == nil
                        && ((password.attribute(kAXValueAttribute) as String?) ?? "").isEmpty
                        && (server.attribute(kAXValueAttribute) as String?) == base.absoluteString
                        && (username.attribute(kAXValueAttribute) as String?) == expectedUsername
                        && ui.isFocused(password) ? true : nil
                }
                try await ui.fill(password, try required("MM_TEST_PASSWORD_A"), secret: true)
                try ui.click(await ui.action(["Sign in"]))
            }
            let retryCode = try await ui.input(labels)
            let verification: String
            if let totp {
                verification = totp.code(at: try await totp.freshStep())
            } else {
                verification = "012345"
            }
            try await ui.fill(retryCode, verification, secret: true)
            try ui.click(await ui.action(["Verify and sign in"]))
        }
        dailyStage(.workspace)
        let search = try await ui.input(searchNames)
        let loginToSearchMs = milliseconds(since: loginStarted)
        if let draftExit {
            guard let postBaseline, let draftExitCandidate, let initialProcess else {
                throw E2EFailure("Draft-exit startup evidence is missing.")
            }
            let author = Peer(base: peerBase, token: try required("MM_TEST_TOKEN_A"))
            try await verifyDraftExit(
                draftExit, app: app, configuration: configuration, running: running,
                candidate: draftExitCandidate, initialProcess: initialProcess,
                scenario: scenario, peer: peer, author: author,
                controlChannel: try required("MM_TEST_CHANNEL"), searchNames: searchNames,
                serverNames: serverNames, expectedAuthor: try required("MM_TEST_USER_A"),
                delayControl: draftExitDelayControl, postCounter: postCounter, postBaseline: postBaseline
            )
            return
        }
        if isInstallTest {
            let version = appBundle?.infoDictionary?["CFBundleShortVersionString"] as? String ?? ""
            let expected = try required("MM_TEST_INSTALL_VERSION")
            guard version == expected else { throw E2EFailure("The installed fixture bundle has the wrong version.") }
            try await ui.fill(search, scenario.search)
            try ui.click(await ui.roomAction(scenario.channel))
            let composer = try await ui.input(composerNames)
            if installPhase == "seed" {
                guard (composer.attribute(kAXValueAttribute) as String?) ?? "" == "" else {
                    throw E2EFailure("Fresh profile unexpectedly had a draft.")
                }
                try await ui.fill(composer, scenario.draft)
            } else {
                _ = try await until("exact saved draft after \(installPhase ?? "")", seconds: 12) {
                    (composer.attribute(kAXValueAttribute) as String?) == scenario.draft ? true : nil
                }
            }
            let profile = URL(fileURLWithPath: installHome)
            _ = try await until("draft write under the disposable HOME", seconds: 10) {
                profileContainsDraft(profile, draft: scenario.draft) ? true : nil
            }
            let before = try await peer.posts(in: scenario.channelID)
            guard before.allSatisfy({ $0.message != scenario.draft }) else {
                throw E2EFailure("A synthetic upgrade unexpectedly posted the draft.")
            }
            try ui.screenshot(URL(fileURLWithPath: args[3]))
            if installPhase == "rollback" {
                try await signOut(ui: ui, running: running, serverNames: serverNames, credentialService: installService)
            }
            print("Launched \(version); phase \(installPhase ?? "unknown"): exact local draft verified and never sent.")
            return
        }


        if older {
            let previousPointer = CGEvent(source: nil)?.location
            defer { if let previousPointer { CGWarpMouseCursorPosition(previousPointer) } }
            do {
                func select(_ name: String, _ notes: String) async throws {
                    try await ui.fill(search, name)
                    try ui.click(await ui.roomAction(name))
                    _ = try await until("visible timeline " + notes) {
                        ui.timelineMarkers(notes).isEmpty ? nil : true
                    }
                }
                try await select(scenario.channel, "COAST")
                FileHandle.standardOutput.write(Data("History: initial room visible.\n".utf8))
                try ui.click(await ui.action(["Load older posts"]))
                _ = try await ui.action(["Retry older posts"])
                FileHandle.standardOutput.write(Data("History: injected rejection reached Retry.\n".utf8))
                try ui.click(await ui.action(["Retry older posts"]))
                if let witness = environment["MM_TEST_HISTORY_WITNESS"] {
                    _ = try await until("relay received and delayed the older request", seconds: 4) {
                        FileManager.default.fileExists(atPath: witness) ? true : nil
                    }
                }
                try await select(scenario.alternate, "DESIGN")
                try await Task.sleep(for: .milliseconds(1_700))
                guard ui.timelineMarkers("COAST").isEmpty else {
                    throw E2EFailure("A stale history request crossed a channel switch.")
                }
                _ = try await ui.action(["Load older posts"])
                FileHandle.standardOutput.write(Data("History: other channel did not receive stale rows.\n".utf8))
                try await select(scenario.channel, "COAST")
                try await Task.sleep(for: .milliseconds(350))
                try await ui.dragTimeline(0.87, 0.53)
                guard let anchor = ui.timelineMarkers("COAST").first else {
                    throw E2EFailure("No visible pre-insertion anchor.")
                }
                try ui.click(await ui.action(["Load older posts"]))
                async let peerAppend: Void = peer.send(in: scenario.channelID, text: "PERF COAST 133")
                _ = try await ui.wait("history page merged without leaving the room") {
                    $0.named(["Load older posts"]) && ui.isAction($0)
                }
                try await peerAppend
                try await Task.sleep(for: .milliseconds(1_250))
                guard let same = ui.timelineMarkers("COAST").first(where: { $0.0 == anchor.0 }) else {
                    throw E2EFailure("The exact visible post was lost while prepending.")
                }
                let drift = abs(same.1 - anchor.1)
                guard drift <= 12 else { throw E2EFailure("History prepend drift was \(drift) pt.") }
                FileHandle.standardOutput.write(Data("Exact historical prepend anchor \(anchor.0) drift \(Int(drift)) pt.\n".utf8))
                // After two pages the 132 seeded messages plus their
                // fixture setup posts must expose the actual beginning.
                try ui.click(await ui.action(["Load older posts"]))
                _ = try await ui.wait("beginning after the final short page") { $0.displays("Beginning of channel") }
                for _ in 0..<4 {
                    try await ui.dragTimeline(0.98, 0.02)
                    if ui.find({ $0.displays("PERF COAST 004") }) != nil { break }
                }
                _ = try await ui.wait("old post in the native history beyond the initial sixty") { $0.displays("PERF COAST 004") }
                let all = try await peer.posts(in: scenario.channelID, perPage: 140)
                guard all.filter({ $0.message.hasPrefix("PERF COAST ") }).count == 133,
                      all.filter({ $0.message == "PERF COAST 133" }).count == 1 else {
                    throw E2EFailure("The concurrent peer append was missing or duplicated.")
                }
                try ui.screenshot(URL(fileURLWithPath: args[3]))
                try await signOut(ui: ui, running: running, serverNames: serverNames, credentialService: installService)
                print("Older pages recovered from error, ignored stale response, retained anchor and exposed the beginning.")
            } catch {
                try? await signOut(ui: ui, running: running, serverNames: serverNames, credentialService: installService)
                throw error
            }
            return
        }

        if perf {
            let previousPointer = CGEvent(source: nil)?.location
            defer { if let previousPointer { CGWarpMouseCursorPosition(previousPointer) } }
            do {
                func switchTo(_ room: String, tag: String) async throws -> Int64 {
                    try await ui.fill(search, room)
                    let row = try await ui.roomAction(room)
                    let sample = ContinuousClock.now
                    try ui.click(row)
                    _ = try await until("visible timeline of " + tag, pollMs: 15) {
                        ui.timelineMarkers(tag).isEmpty ? nil : true
                    }
                    return milliseconds(since: sample)
                }
                let first = try await switchTo(scenario.channel, tag: "COAST")
                var switches = [first]
                for _ in 0..<4 {
                    switches.append(try await switchTo(scenario.alternate, tag: "DESIGN"))
                    switches.append(try await switchTo(scenario.channel, tag: "COAST"))
                }
                FileHandle.standardOutput.write(Data("Switch to visible timeline ms \(switches)\n".utf8))
                try await Task.sleep(for: .milliseconds(350))
                let bottom = ui.timelineMarkers("COAST").first?.0
                var before = [(String, Double)]()
                for _ in 0..<3 {
                    try await ui.dragTimeline(0.87, 0.56)
                    let markers = ui.timelineMarkers("COAST")
                    if let first = markers.first, first.0 != bottom {
                        before = markers
                        break
                    }
                }
                guard !before.isEmpty else { throw E2EFailure("The scrollbar did not reveal older posts.") }
                try await Task.sleep(for: .milliseconds(200))
                _ = try await switchTo(scenario.alternate, tag: "DESIGN")
                _ = try await switchTo(scenario.channel, tag: "COAST")
                try await Task.sleep(for: .milliseconds(430))
                let back = ui.timelineMarkers("COAST")
                FileHandle.standardOutput.write(Data("Reading markers before and after switch: \(before.map(\.0)) → \(back.map(\.0))\n".utf8))
                guard let same = before.first,
                      let restored = back.first(where: { $0.0 == same.0 }) else {
                    throw E2EFailure("No previously visible post survived the switch back.")
                }
                let drift = abs(restored.1 - same.1)
                FileHandle.standardOutput.write(Data("Switch-back anchor drift \(Int(drift)) pt\n".utf8))
                let live = "PERF COAST 121"
                try await peer.send(in: scenario.channelID, text: live)
                try await Task.sleep(for: .milliseconds(1600))
                let after = ui.timelineMarkers("COAST")
                guard let surviving = after.first(where: { $0.0 == same.0 }) else {
                    throw E2EFailure("New post unexpectedly displaced the reading marker.")
                }
                let liveDrift = abs(surviving.1 - restored.1)
                FileHandle.standardOutput.write(Data("Rolling-page live anchor drift \(Int(liveDrift)) pt\n".utf8))
                guard drift <= 12, liveDrift <= 12 else {
                    throw E2EFailure("Reading anchor moved more than 12 points.")
                }
                try ui.screenshot(URL(fileURLWithPath: args[3]))
                for _ in 0..<4 {
                    if ui.find({ $0.displays(live) }) != nil { break }
                    try await ui.dragTimeline(0.05, 0.98)
                }
                _ = try await until("live post received in the UI at the tail", seconds: 8) {
                    ui.find({ $0.displays(live) }) != nil ? true : nil
                }
                if environment["MM_TEST_OBSERVE_HISTORY_LIMIT"] == "1" {
                    let stored = try await peer.posts(in: scenario.channelID, perPage: 130)
                    let peerCount = stored.filter { $0.message.hasPrefix("PERF COAST ") }.count
                    guard peerCount == 121, stored.contains(where: { $0.message.hasPrefix("PERF COAST 001") }) else {
                        throw E2EFailure("The server fixture is missing its deterministic history.")
                    }
                    let latestPage = try await peer.posts(in: scenario.channelID, perPage: 60)
                    guard latestPage.count == 60,
                          latestPage.allSatisfy({ !$0.message.hasPrefix("PERF COAST 001") }) else {
                        throw E2EFailure("The pinned API did not enforce the observed latest-page boundary.")
                    }
                    FileHandle.standardOutput.write(Data("Confirmed latest-page API: 60 of 121 seeded messages; scroll pagination is separate.\n".utf8))
                }

                try await signOut(ui: ui, running: running, serverNames: serverNames)
            } catch {
                try? await signOut(ui: ui, running: running, serverNames: serverNames)
                throw error
            }
            return
        }

        if mfa {
            try await ui.fill(search, scenario.search)
            try ui.click(await ui.roomAction(scenario.channel))
            _ = try await ui.wait("valid code completed the workspace connection") {
                $0.displays("The launch checklist is in this channel. Can you take the smoke tests?")
            }
            try ui.screenshot(URL(fileURLWithPath: args[3]))
            try await signOut(ui: ui, running: running, serverNames: serverNames)
            if realTotp {
                print("Mattermost-validated TOTP passed. The app retried after rejection, opened the fixture channel and signed out.")
            } else {
                print("Simulated MFA passed. The app handled rejection and cancellation, opened the fixture channel and signed out.")
            }
            return
        }
        if tokenOnly {
            try await ui.fill(search, scenario.search)
            try ui.click(await ui.roomAction(scenario.channel))
            _ = try await ui.wait("personal access token completed the workspace connection") {
                $0.displays("The launch checklist is in this channel. Can you take the smoke tests?")
            }
            try await signOut(ui: ui, running: running, serverNames: serverNames)
            print("Synthetic personal access token sign-in reached the workspace; signed out.")
            return
        }
        let footprintOnly = environment["MM_TEST_FOOTPRINT_ONLY"] == "1"
        let mentionsOnly = environment["MM_TEST_MENTIONS_ONLY"] == "1"
        let unreadOnly = environment["MM_TEST_UNREAD_ONLY"] == "1"
        let threadsOnly = environment["MM_TEST_THREADS_ONLY"] == "1"
        let linkOnly = environment["MM_TEST_LINK_ONLY"] == "1"
        if isDisposablePermissionTest {
            try ui.click(await ui.action(["Workspace menu"]))
            try ui.click(await ui.action(["Notifications…"]))
            _ = try await ui.wait("no previews and off by default") { $0.displays("Off for this sign-in") && $0.displays("Message previews off") }
            try ui.click(await ui.action(["Enable alerts"]))
            let expected = notificationPermission == "allow"
                ? "On for this sign-in" : "Check System Settings → Notifications"
            FileHandle.standardOutput.write(Data("Awaiting the disposable application's macOS permission decision.\n".utf8))
            _ = try await ui.wait("macOS notification permission reflected in Postroom", seconds: 60) { $0.displays(expected) }
            if notificationPermission == "allow" {
                try ui.click(await ui.action(["Disable alerts"]))
                _ = try await ui.wait("local alert withdrawal") { $0.displays("Off for this sign-in") }
            }
            try ui.click(await ui.action(["Done"]))
            try await signOut(ui: ui, running: running, serverNames: serverNames)
            print("Disposable macOS permission decision was reflected; signed out.")
            return
        }

        if reconnect {
            let outage = URL(fileURLWithPath: try required("MM_TEST_OUTAGE_PATH"))
            let observed = outage.deletingPathExtension().appendingPathExtension("observed")
            defer { try? FileManager.default.removeItem(at: outage) }
            guard let root = try await peer.posts(in: scenario.alternateID).first(where: {
                $0.message == "The reading notes are ready. Keep follow-up questions in this channel."
            }) else { throw E2EFailure("The synthetic reconnect root is missing.") }
            let anchored = "Before disconnect: " + scenario.reply
            try await peer.reply(to: root.id, in: scenario.alternateID, text: anchored)
            guard let target = try await peer.posts(in: scenario.alternateID).first(where: { $0.message == anchored }) else {
                throw E2EFailure("The synthetic anchor reply is missing.")
            }
            let draft = "Unsent during outage: " + scenario.draft
            do {
                try ui.click(await ui.action(["Search messages"]))
                try ui.click(await ui.action(["Open a message link"]))
                try await ui.fill(ui.input(["Open message link"]), base.appendingPathComponent("_redirect/pl/\(target.id)").absoluteString)
                try ui.key(36)
                _ = try await ui.wait("exact linked reply before going offline") { $0.displays(anchored) }
                try await ui.fill(ui.input(replyNames), draft)
                try Data().write(to: outage)
                _ = try await until("relay closed existing client sockets") {
                    FileManager.default.fileExists(atPath: observed.path) ? true : nil
                }
                _ = try await ui.wait("Postroom notices lost live connection", seconds: 10) { $0.displays("Reconnecting…") }
                try await peer.delete(target.id)
                try await peer.reply(to: root.id, in: scenario.alternateID, text: scenario.reply)
                let offlinePosts = try await peer.posts(in: scenario.alternateID)
                guard offlinePosts.filter({ $0.message == scenario.reply }).count == 1 else {
                    throw E2EFailure("Peer reply was not committed exactly once while client was offline.")
                }
                try FileManager.default.removeItem(at: outage)
                _ = try await ui.wait("peer reply appears once native reconnect catches up", seconds: 22) {
                    $0.displays(scenario.reply)
                }
                _ = try await ui.wait("surviving thread keeps the unsent draft") {
                    $0.isInput && $0.named(replyNames) && ($0.attribute(kAXValueAttribute) as String?) == draft
                }
                guard ui.find({ $0.displays(anchored) }) == nil else {
                    throw E2EFailure("A deleted reply remained visible.")
                }
                let posts = try await peer.posts(in: scenario.alternateID)
                guard posts.filter({ $0.message == scenario.reply }).count == 1,
                      posts.allSatisfy({ $0.message != draft }) else {
                    throw E2EFailure("Reconnect duplicated a reply or submitted the unsent draft.")
                }
                try ui.screenshot(URL(fileURLWithPath: args[3]))
                try await signOut(ui: ui, running: running, serverNames: serverNames)
                print("Loopback outage: surviving thread caught up after linked reply deletion, draft stayed unsent; signed out.")
            } catch {
                try? FileManager.default.removeItem(at: outage)
                try? await signOut(ui: ui, running: running, serverNames: serverNames)
                throw error
            }
            return
        }

        dailyStage(.channelSearch)
        let layoutOnly = environment["MM_TEST_LAYOUT_ONLY"] == "1"
        if dailyAXOnly {
            try await openDailyChannel(ui, searchNames: searchNames, scenario: scenario)
        } else {
            if !footprintOnly && !mentionsOnly && !unreadOnly && !threadsOnly && !linkOnly && !layoutOnly
                && environment["MM_TEST_CORE_ONLY"] != "1" { _ = try await ui.roomAction(scenario.alternate) }
            try await ui.fill(search, scenario.search)
            if !footprintOnly && !mentionsOnly && !unreadOnly && !threadsOnly && !linkOnly {
                _ = try await until("the unrelated channel to leave the filtered results") {
                    ui.find({ ui.isRoomAction($0, named: scenario.alternate) }) == nil ? true : nil
                }
            }
            try ui.click(await ui.roomAction(scenario.channel))
        }
        dailyStage(.channelHistory)
        _ = try await ui.wait("seeded channel history") {
            $0.displays("The launch checklist is in this channel. Can you take the smoke tests?")
        }
        if layoutOnly {
            do {
                let capture = URL(fileURLWithPath: args[3]).deletingPathExtension()
                let compare = environment["MM_TEST_ASSERT_COMPACT"] == "1"
                for width in [1180.0, 920.0, 670.0] {
                    try await ui.resize(width: width, height: 780)
                    let textWidth = try await ui.widthOfHeading(scenario.channel)
                    print("window \(Int(width)) pt: channel heading \(Int(textWidth)) pt")
                    try ui.screenshot(capture.appendingPathExtension("\(Int(width)).png"))
                    if compare && width == 1180 {
                        for label in ["Search messages", "Recent mentions", "Followed threads", "Saved messages", "Refresh"] {
                            _ = try await ui.action([label])
                        }
                    }
                    if compare && width < 1000 {
                        guard textWidth >= (width == 670 ? 270 : 340) else {
                            throw E2EFailure("Compact actions squeezed the channel heading below the layout budget.")
                        }
                        let inbox = try await ui.action(["Inbox"])
                        try await ui.focus(inbox)
                        try ui.key(36)
                        let mentions = try await ui.action(["Recent mentions"])
                        _ = try await until("Inbox keyboard focus enters the first action") { ui.isFocused(mentions) ? true : nil }
                        try ui.key(53)
                        _ = try await until("Escape restores Inbox focus") { ui.isFocused(inbox) ? true : nil }
                        try ui.key(36)
                        try ui.key(36)
                        try ui.click(await ui.action(["Close message panel"]))
                        _ = try await until("Closing Mentions restores Inbox focus") { ui.isFocused(inbox) ? true : nil }
                        try ui.key(36)
                        try ui.click(await ui.action(["Saved messages"]))
                        try ui.click(await ui.action(["Close message panel"]))
                        _ = try await until("Closing Saved restores Inbox focus") { ui.isFocused(inbox) ? true : nil }
                        try ui.key(36)
                        try ui.click(await ui.action(["Followed threads"]))
                        try ui.click(await ui.action(["Close followed threads"]))
                        _ = try await until("Closing Threads restores Inbox focus") { ui.isFocused(inbox) ? true : nil }
                        _ = try await ui.action(["Search messages"])
                        try ui.click(await ui.action(["Workspace menu"]))
                        try ui.click(await ui.action(["Refresh conversations"]))
                        _ = try await until("Manual refresh closes Workspace menu") {
                            ui.find({ $0.named(["Refresh conversations"]) && ui.isAction($0) }) == nil ? true : nil
                        }
                    }
                }
                try await signOut(ui: ui, running: running, serverNames: serverNames)
            } catch {
                try? await signOut(ui: ui, running: running, serverNames: serverNames)
                throw error
            }
            return
        }
        if footprintOnly {
            let report = try required("MM_TEST_FOOTPRINT_CSV")
            let script = try required("MM_TEST_FOOTPRINT_SCRIPT")
            let geometry = try ui.windowSize()
            try await Task.sleep(for: .seconds(10))
            guard NSWorkspace.shared.frontmostApplication?.processIdentifier == running.processIdentifier else {
                throw E2EFailure("Postroom is not foreground after the benchmark settle.")
            }
            try ui.sampleFootprint(script: script, report: report)
            try await signOut(ui: ui, running: running, serverNames: serverNames)
            print("window: \(geometry.width) × \(geometry.height) pt")
            return
        }
        if linkOnly {
            guard let root = try await peer.posts(in: scenario.alternateID).first(where: {
                $0.message == "The reading notes are ready. Keep follow-up questions in this channel."
            }) else { throw E2EFailure("The synthetic link root is missing.") }
            try await peer.reply(to: root.id, in: scenario.alternateID, text: scenario.reply)
            guard let reply = try await peer.posts(in: scenario.alternateID).first(where: {
                $0.message == scenario.reply
            }) else { throw E2EFailure("The synthetic link reply is missing.") }
            try ui.click(await ui.action(["Search messages"]))
            try ui.click(await ui.action(["Open a message link"]))
            let input = try await ui.input(["Open message link"])
            _ = try await until("focus moves to the link entry") { ui.isFocused(input) ? true : nil }
            try await ui.fill(input, "https://other-workspace.invalid/team/pl/\(reply.id)")
            try ui.key(36)
            _ = try await ui.wait("foreign workspace rejected inline") {
                $0.displays("This link belongs to a different Mattermost server.")
            }
            try await ui.fill(input, base.appendingPathComponent("_redirect/pl/aaaaaaaaaaaaaaaaaaaaaaaaaa").absoluteString)
            try ui.key(36)
            _ = try await ui.wait("missing post rejected without navigation") {
                $0.displays("This message is no longer available to this account.")
            }
            try ui.click(await ui.action(["Search messages"]))
            try ui.click(await ui.action(["Open a message link"]))
            try await ui.fill(ui.input(["Open message link"]), base.appendingPathComponent("_redirect/pl/\(reply.id)").absoluteString)
            try ui.key(36)
            _ = try await ui.input(replyNames)
            _ = try await ui.wait("exact reply in other channel") { $0.displays(scenario.reply) }
            try ui.screenshot(URL(fileURLWithPath: args[3]))
            try await signOut(ui: ui, running: running, serverNames: serverNames)
            print("Message link rejected another workspace and missing post, then opened exact reply; signed out.")
            return
        }
        if mentionsOnly {
            guard let root = try await peer.posts(in: scenario.alternateID).first(where: {
                $0.message == "The reading notes are ready. Keep follow-up questions in this channel."
            }) else { throw E2EFailure("The synthetic mention root is missing.") }
            let mention = "@\(try required("MM_TEST_USER_A")) \(scenario.reply)"
            try await peer.reply(to: root.id, in: scenario.alternateID, text: mention)
            try ui.click(await ui.action(["Recent mentions"]))
            try ui.click(await ui.openOriginalAction(for: mention))
            _ = try await ui.input(replyNames)
            _ = try await ui.wait("the exact mention in its native thread") { $0.displays(mention) }
            try ui.screenshot(URL(fileURLWithPath: args[3]))
            try await signOut(ui: ui, running: running, serverNames: serverNames)
            print("Native mention result opened the exact reply from the other channel; signed out.")
            return
        }
        if unreadOnly {
            let reader = Peer(base: base, token: try required("MM_TEST_TOKEN_A"))
            _ = try await until("the initial read receipt on the server") { () -> Bool? in
                try await reader.unread(in: scenario.channelID) == 0 ? true : nil
            }
            let text = "Yes. I'll run the smoke tests against our preview workspace this afternoon."
            try ui.click(await ui.actionAboveMessage(text, labels: ["More message actions"]))
            try ui.click(await ui.action(["Mark as unread"]))
            _ = try await until("the explicit unread on the server") { () -> Bool? in
                try await reader.unread(in: scenario.channelID) > 0 ? true : nil
            }
            try await Task.sleep(for: .seconds(3))
            guard try await reader.unread(in: scenario.channelID) > 0 else {
                throw E2EFailure("Automatic receipts cleared the deliberate unread in the same visit.")
            }
            try ui.screenshot(URL(fileURLWithPath: args[3]))
            try await ui.fill(ui.input(searchNames), scenario.alternate)
            try ui.click(await ui.roomAction(scenario.alternate))
            _ = try await ui.wait("alternate channel history") {
                $0.displays("The reading notes are ready. Keep follow-up questions in this channel.")
            }
            try await ui.fill(ui.input(searchNames), scenario.search)
            try ui.click(await ui.roomAction(scenario.channel))
            _ = try await until("the read receipt after leaving and returning") { () -> Bool? in
                try await reader.unread(in: scenario.channelID) == 0 ? true : nil
            }
            try await signOut(ui: ui, running: running, serverNames: serverNames)
            print("Explicit channel unread persisted while open, then cleared after leaving and returning.")
            return
        }
        if threadsOnly {
            try await ui.fill(ui.input(searchNames), scenario.alternate)
            try ui.click(await ui.roomAction(scenario.alternate))
            let rootText = "The reading notes are ready. Keep follow-up questions in this channel."
            guard let root = try await peer.posts(in: scenario.alternateID).first(where: {
                $0.message == rootText
            }) else { throw E2EFailure("The followed-thread fixture root is missing.") }
            let existingReply = "First synthetic reply."
            try await peer.reply(to: root.id, in: scenario.alternateID, text: existingReply)
            try ui.click(await ui.threadAction(for: rootText, id: root.id))
            try ui.click(await ui.action(["Follow thread"]))
            _ = try await ui.action(["Unfollow thread"])
            try await peer.reply(to: root.id, in: scenario.alternateID, text: scenario.reply)
            try ui.click(await ui.action(["Close thread"]))
            try await ui.fill(ui.input(searchNames), scenario.search)
            try ui.click(await ui.roomAction(scenario.channel))
            try ui.click(await ui.action(["Followed threads"]))
            let openLabel = "Open followed thread: " + scenario.alternate + " · " + rootText
            let markLabel = "Mark thread read: " + scenario.alternate + " · " + rootText
            let reader = Peer(base: base, token: try required("MM_TEST_TOKEN_A"))
            let team = try required("MM_TEST_TEAM")
            _ = try await ui.action([openLabel])
            _ = try await ui.wait("the server's unread reply badge") { $0.displays("1 unread reply") }
            try ui.click(await ui.action([markLabel]))
            _ = try await ui.wait("confirmation of the explicit thread read") { $0.displays("Thread marked read.") }
            guard try await reader.unreadReplies(team: team, root: root.id) == 0 else {
                throw E2EFailure("Mark read did not clear the thread counter on the server.")
            }
            let row = try await ui.action([openLabel])
            guard ui.isFocused(row) else { throw E2EFailure("Mark read did not preserve focus in its row.") }

            let later = "New while the inbox is open. " + scenario.reply
            try await peer.reply(to: root.id, in: scenario.alternateID, text: later)
            _ = try await ui.action([markLabel]) // incoming unread action reappears without reopening the inbox
            guard try await reader.unreadReplies(team: team, root: root.id) == 1 else {
                throw E2EFailure("The later reply did not remain unread.")
            }
            try ui.screenshot(URL(fileURLWithPath: args[3]))
            try ui.click(await ui.action([openLabel]))
            _ = try await ui.input(replyNames)
            _ = try await ui.wait("the exact followed-thread reply in its original channel") {
                $0.displays(later)
            }
            guard try await reader.unreadReplies(team: team, root: root.id) == 1 else {
                throw E2EFailure("Opening the thread acknowledged an unread reply.")
            }
            try ui.click(await ui.action(["Unfollow thread"]))
            _ = try await ui.action(["Follow thread"])
            try ui.click(await ui.action(["Followed threads"]))
            _ = try await until("the unfollowed thread to leave the inbox") { () -> Bool? in
                guard ui.find({ $0.displays("Loading threads…") }) == nil else { return nil }
                return ui.find({ $0.named(["Open followed thread: " + scenario.alternate + " · " + rootText]) && ui.isAction($0) }) == nil ? true : nil
            }
            try ui.click(await ui.action(["Close followed threads"]))
            try await signOut(ui: ui, running: running, serverNames: serverNames)
            print("Follow, explicit read with focus, live unread refresh, exact original thread and Unfollow passed.")
            return
        }
        let composer: AXUIElement
        if let probe = dailyReturnProbe {
            dailyStage(.returnProbeMode)
            var lastModeStage = DailyStage.returnProbeMode
            _ = try await until("the unique enabled channel Return mode") { () -> Bool? in
                let stage = DailyStage.returnModeStatus(ui.dailyReturnModeControls())
                if stage != lastModeStage {
                    dailyStage(stage)
                    lastModeStage = stage
                }
                if stage == .returnProbeModeWrong {
                    throw E2EFailure("The channel editor is configured to send on Return.")
                }
                return stage == .returnProbeMode ? true : nil
            }
            dailyStage(.returnProbeEditor)
            composer = try await ui.wait("the channel draft editor in the verified process") {
                var owner: pid_t = 0
                return $0.isInput && ($0.attribute(kAXIdentifierAttribute) as String?) == "channel-draft-editor"
                    && AXUIElementGetPid($0, &owner) == .success && owner == ui.pid
            }
            dailyStage(.returnProbeFocus)
            try await ui.focus(composer)
            dailyStage(.returnProbeAXSet)
            guard AXUIElementSetAttributeValue(composer, kAXValueAttribute as CFString, probe as CFString) == .success else {
                throw E2EFailure("The channel editor rejected the probe value.")
            }
            dailyStage(.returnProbeReadback)
            _ = try await until("the exact Return probe in the channel editor", seconds: 5) {
                (composer.attribute(kAXValueAttribute) as String?) == probe ? true : nil
            }
            dailyStage(.returnProbeCaret)
            let end = probe.utf16.count
            var selection = CFRange(location: end, length: 0)
            guard let range = AXValueCreate(.cfRange, &selection),
                  AXUIElementSetAttributeValue(composer, kAXSelectedTextRangeAttribute as CFString, range) == .success else {
                throw E2EFailure("The channel editor rejected the end caret.")
            }
            _ = try await until("the collapsed selection at the end of the probe", seconds: 3) {
                guard let value: CFTypeRef = composer.attribute(kAXSelectedTextRangeAttribute),
                      CFGetTypeID(value) == AXValueGetTypeID() else { return nil as Bool? }
                var actual = CFRange()
                return AXValueGetValue(value as! AXValue, .cfRange, &actual)
                    && actual.location == end && actual.length == 0 ? true : nil
            }
            dailyStage(.returnProbeKey)
            let modeBeforeKey = DailyStage.returnModeStatus(ui.dailyReturnModeControls())
            guard modeBeforeKey == .returnProbeMode else {
                dailyStage(modeBeforeKey)
                throw E2EFailure("The newline mode was no longer confirmed before Return.")
            }
            guard ui.isFocused(composer), (composer.attribute(kAXValueAttribute) as String?) == probe else {
                throw E2EFailure("The verified editor lost focus or changed before Return.")
            }
        } else {
            composer = try await ui.input(composerNames)
            try await ui.fill(composer, scenario.sent)
        }
        try ui.key(36) // Plain Return inserts a line break.
        dailyStage(.returnProbeNewline)
        _ = try await until("a line break without posting", seconds: 4) { () -> Bool? in
            guard let value: String = composer.attribute(kAXValueAttribute) else { return nil }
            if let probe = dailyReturnProbe { return value == probe + "\n" ? true : nil }
            // The native AX value setter does not promise a caret position.
            // Require one real line break and preserve every other character.
            let lines = value.split(separator: "\n", omittingEmptySubsequences: false)
            return lines.count == 2 && lines.joined() == scenario.sent ? true : nil
        }
        dailyStage(.returnProbePostCheck)
        guard !(try await peer.posts(in: scenario.channelID)).contains(where: {
            let text = $0.message.trimmingCharacters(in: .whitespacesAndNewlines)
            return text == scenario.sent || text == dailyReturnProbe
        }) else {
            throw E2EFailure("Plain Return sent the channel draft.")
        }
        dailyStage(.prepareSend)
        try await ui.fill(composer, scenario.sent)
        let send = try await ui.action(["Send message", "Send"])
        if let armToken = dailyArmToken {
            dailyStage(.arm)
            try await peer.armDailySend(token: armToken)
            dailyStage(.send)
            var owner: pid_t = 0
            guard AXUIElementGetPid(send, &owner) == .success, owner == ui.pid,
                  NSWorkspace.shared.frontmostApplication?.processIdentifier == owner else {
                throw E2EFailure("The send control is outside the verified foreground process.")
            }
            try ui.click(send)
        } else {
            try ui.pointerClick(send)
        }
        dailyStage(.rootReadback)
        let root = try await until("the peer to read the UI-created post") {
            try await peer.posts(in: scenario.channelID).first { $0.message == scenario.sent }
        }

        if let actors = dailyActors {
            guard let candidate = draftExitCandidate, let initialProcess,
                  root.channel_id == scenario.channelID, (root.root_id ?? "").isEmpty,
                  root.user_id == actors.author,
                  root.id.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil else {
                throw E2EFailure("The channel post did not identify the exact author and channel.")
            }
            dailyStage(.threadOpener)
            let opener = try await until("the thread opener in the exact sent post") {
                guard let row = ui.find({
                    ($0.attribute(kAXIdentifierAttribute) as String?) == "post-" + root.id
                }) else { return nil as AXUIElement? }
                return ui.find({ $0.named(["Open thread by"], prefix: true) && ui.isAction($0) }, in: row)
            }
            guard ui.find({ $0.named(["Close thread"]) && ui.isAction($0) }) == nil else {
                throw E2EFailure("A thread was already open before activating the exact sent post.")
            }
            try ui.click(opener)
            dailyStage(.threadPanel)
            _ = try await until("the exact root preview and reply editor in the opened panel") {
                ui.dailyThreadPanel(rootText: scenario.sent)
            }
            dailyStage(.peerReply)
            let before = try await peer.threadPosts(root: root.id)
            guard !before.contains(where: { $0.message == scenario.reply }) else {
                throw E2EFailure("The unique peer reply exists before the peer sends it.")
            }
            let answer = try await peer.dailyReply(to: root.id, in: scenario.channelID, text: scenario.reply)
            guard answer.id.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil,
                  answer.id != root.id, !before.contains(where: { $0.id == answer.id }),
                  answer.user_id == actors.peer, answer.channel_id == scenario.channelID,
                  answer.root_id == root.id, answer.message == scenario.reply else {
                throw E2EFailure("The new reply did not identify the exact peer and root.")
            }
            dailyStage(.replyVisible)
            _ = try await until("the exact peer reply in the open thread list") {
                ui.showsDailyReply(scenario.reply, id: answer.id, rootText: scenario.sent)
                    ? true : nil
            }
            dailyStage(.serverReadback)
            guard try await peer.posts(in: scenario.channelID).filter({ $0.message == scenario.sent }).map(\.id) == [root.id],
                  try await peer.threadPosts(root: root.id).filter({
                      $0.message == scenario.reply && $0.channel_id == scenario.channelID && $0.root_id == root.id
                          && $0.user_id == actors.peer
                  }).map(\.id) == [answer.id],
                  try candidate.verify(running).pid == initialProcess.pid else {
                throw E2EFailure("The approved process did not complete the exact channel send and peer reply.")
            }
            dailyStage(.signOut)
            try await signOut(ui: ui, running: running, serverNames: serverNames, draftExit: true)
            guard try candidate.verify(running).pid == initialProcess.pid else {
                throw E2EFailure("The signed-out process is not the verified candidate.")
            }
            dailyStage(.quit)
            try ui.key(12, flags: .maskCommand) // Command-Q to the verified PID.
            _ = try await until("the verified daily AX process to exit", seconds: 15) {
                running.isTerminated ? true : nil
            }
            let receipt: [String: Any] = [
                "scenario": "daily-ax-only", "pid": initialProcess.pid,
                "executableSHA256": initialProcess.sha256,
                "returnInsertedLineBreakWithoutPosting": true, "channelPosts": 1,
                "peerRepliesAtExactRoot": 1, "replyVisibleInThread": true, "signedOut": true,
            ]
            let json = try JSONSerialization.data(withJSONObject: receipt, options: [.sortedKeys])
            print(String(decoding: json, as: UTF8.self))
            dailyStage(.complete)
            return
        }
        let opener = try await ui.threadAction(for: scenario.sent, id: root.id)
        try ui.click(opener)
        _ = try await ui.input(replyNames)
        let replyStarted = ContinuousClock.now
        try await peer.reply(to: root.id, in: scenario.channelID, text: scenario.reply)
        _ = try await ui.wait("the peer reply in the open thread") { $0.displays(scenario.reply) }
        let peerToVisibleMs = milliseconds(since: replyStarted)
        try ui.pointerClick(await ui.action(["Close thread"]))
        let afterClick = try await ui.threadAction(for: scenario.sent, id: root.id)
        _ = try await until("focus on the original thread opener after clicking Close") {
            ui.isFocused(afterClick) ? true : nil
        }
        try ui.key(36) // Return reopens the thread on the focused button.
        try await ui.focus(ui.input(replyNames))
        _ = try await ui.wait("the original thread reply after Return") { $0.displays(scenario.reply) }
        try ui.key(53) // Escape dismisses the thread from its editor.
        let afterEscape = try await ui.threadAction(for: scenario.sent, id: root.id)
        _ = try await until("focus on the original thread opener after Escape") {
            ui.isFocused(afterEscape) ? true : nil
        }

        try await ui.fill(ui.input(composerNames), scenario.draft)
        try await ui.fill(ui.input(searchNames), "")
        try ui.click(await ui.roomAction(scenario.alternate))
        _ = try await ui.wait("alternate channel history") {
            $0.displays("The reading notes are ready. Keep follow-up questions in this channel.")
        }
        let returnStarted = ContinuousClock.now
        try ui.click(await ui.roomAction(scenario.channel))
        _ = try await ui.wait("the restored channel draft") {
            $0.isInput && $0.named(composerNames) && ($0.attribute(kAXValueAttribute) as String?) == scenario.draft
        }
        let returnToDraftMs = milliseconds(since: returnStarted)
        guard !(try await peer.posts(in: scenario.channelID)).contains(where: { $0.message == scenario.draft }) else {
            throw E2EFailure("The unsent draft reached the server.")
        }

        let finalPosts = try await peer.posts(in: scenario.channelID)
        guard finalPosts.filter({ $0.message == scenario.sent }).count == 1 else {
            throw E2EFailure("The explicit Send produced more than one channel post.")
        }
        try ui.click(await ui.threadAction(for: scenario.sent, id: root.id))
        _ = try await ui.wait("the visible synthetic conversation for the screenshot") { $0.displays(scenario.reply) }
        try ui.screenshot(URL(fileURLWithPath: args[3]))
        try await Task.sleep(for: .seconds(2))
        var rss: [Int] = []
        for _ in 0..<5 {
            rss.append(try ui.rssKiB())
            try await Task.sleep(for: .milliseconds(250))
        }

        if let report = environment["MM_TEST_FOOTPRINT_CSV"] {
            let script = try required("MM_TEST_FOOTPRINT_SCRIPT")
            try ui.click(await ui.action(["Close thread"]))
            try await ui.fill(ui.input(composerNames), "")
            try await Task.sleep(for: .seconds(10))
            try ui.sampleFootprint(script: script, report: report)
        }

        let receipt: [String: Any] = [
            "productVersion": appBundle?.infoDictionary?["CFBundleShortVersionString"] as? String ?? "unknown",
            "serverVersion": scenario.serverVersion,
            "loginToChannelSearchMs": loginToSearchMs,
            "peerPostToVisibleReplyMs": peerToVisibleMs,
            "warmChannelReturnToDraftMs": returnToDraftMs,
            "rssKiBSamples": rss,
            "surface": "packaged Postroom.app",
            "verified": ["password sign-in", "channel search", "channel send", "peer reply in thread", "Return in editor", "explicit pointer Send", "thread-close focus with pointer and Escape", "Return reopens the focused thread", "unsent draft restoration"],
        ]
        let json = try JSONSerialization.data(withJSONObject: receipt, options: [.sortedKeys])
        try await signOut(ui: ui, running: running, serverNames: serverNames)
        print(String(decoding: json, as: UTF8.self))
    }

    private static func draftExitConsole() -> (present: Bool, matchesProcess: Bool, matchesApproval: Bool) {
        let environment = ProcessInfo.processInfo.environment
        var consoleUID: uid_t = 0
        guard let consoleUser = SCDynamicStoreCopyConsoleUser(nil, &consoleUID, nil) as String?,
              consoleUID != 0, consoleUser != "loginwindow" else {
            return (false, false, false)
        }
        guard let record = consoleUser.withCString({ getpwnam($0) }),
              record.pointee.pw_uid == consoleUID,
              let home = record.pointee.pw_dir,
              String(cString: home) == NSHomeDirectory(),
              consoleUID == getuid(), consoleUID == geteuid(),
              consoleUser == NSUserName() else {
            return (true, false, false)
        }
        guard let requestedUID = environment["MM_TEST_DRAFT_EXIT_UID"].flatMap({ uid_t($0) }),
              let requestedHome = environment["MM_TEST_DRAFT_EXIT_HOME"], requestedHome.hasPrefix("/"),
              requestedUID == consoleUID, requestedHome == NSHomeDirectory(),
              environment["HOME"] == requestedHome else {
            return (true, true, false)
        }
        return (true, true, true)
    }

    private static func activeGraphicsSessionMatchesConsole() -> Bool {
        guard let session = CGSessionCopyCurrentDictionary() as? [String: Any],
              let uid = session[kCGSessionUserIDKey] as? NSNumber else {
            return false
        }
        return uid.uint32Value == getuid()
            && session[kCGSessionOnConsoleKey] as? Bool == true
            && session[kCGSessionLoginDoneKey] as? Bool == true
    }

    @MainActor
    private static func requireDraftExitSession(bundleID: String) throws {
        guard draftExitConsole().matchesApproval,
              activeGraphicsSessionMatchesConsole(),
              AXIsProcessTrusted(),
              bundleID == "io.github.ivaseeq.postroom",
              !NSWorkspace.shared.runningApplications.contains(where: {
                  $0.bundleIdentifier == bundleID || $0.bundleIdentifier?.hasPrefix(bundleID + ".") == true
              }) else {
            throw E2EFailure("Draft-exit checks require the approved test console, a matching active graphics session, existing Accessibility trust, and no running Postroom instance.")
        }
    }

    private struct DraftExitProcess {
        let pid: pid_t
        let sha256: String
    }

    private final class DraftExitNote: @unchecked Sendable {
        private let source: DispatchSourceRead
        private let lock = NSLock()
        private var receivedAt: ContinuousClock.Instant?

        init?(process: DraftExitProcess) {
            let queue = kqueue()
            guard queue >= 0 else { return nil }
            var change = kevent(ident: UInt(process.pid), filter: Int16(EVFILT_PROC),
                                flags: UInt16(EV_ADD | EV_ONESHOT), fflags: UInt32(NOTE_EXIT),
                                data: 0, udata: nil)
            guard kevent(queue, &change, 1, nil, 0, nil) == 0 else {
                close(queue)
                return nil
            }
            source = DispatchSource.makeReadSource(fileDescriptor: queue, queue: .global(qos: .userInitiated))
            source.setCancelHandler { close(queue) }
            source.setEventHandler { [weak self] in
                var event = kevent()
                var noWait = timespec()
                guard kevent(queue, nil, 0, &event, 1, &noWait) == 1,
                      event.ident == UInt(process.pid), event.filter == Int16(EVFILT_PROC),
                      event.flags & UInt16(EV_ERROR) == 0, event.fflags & UInt32(NOTE_EXIT) != 0,
                      let self else { return }
                let now = ContinuousClock.now
                self.lock.withLock { self.receivedAt = now }
            }
            source.activate()
        }

        deinit { source.cancel() }

        func observedAt() -> ContinuousClock.Instant? {
            lock.withLock { receivedAt }
        }
    }

    private struct DraftExitCandidate {
        let executable: URL
        let sha256: String

        func executableDigest(at path: URL) throws -> String {
            guard path == executable, let bytes = try? Data(contentsOf: path, options: .mappedIfSafe) else {
                throw E2EFailure("Could not read the approved candidate executable.")
            }
            return SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
        }

        @MainActor
        func verify(_ process: NSRunningApplication) throws -> DraftExitProcess {
            let pid = process.processIdentifier
            // PROC_PIDPATHINFO_MAXSIZE is not imported into Swift.
            var buffer = [CChar](repeating: 0, count: 4 * Int(MAXPATHLEN))
            let length = buffer.withUnsafeMutableBytes { bytes in
                proc_pidpath(pid, bytes.baseAddress, UInt32(bytes.count))
            }
            guard pid > 0, !process.isTerminated, length > 0, buffer.contains(0),
                  let path = buffer.withUnsafeBufferPointer({ $0.baseAddress.flatMap(String.init(validatingCString:)) }) else {
                throw E2EFailure("Could not verify the running candidate executable.")
            }
            let actual = URL(fileURLWithPath: path).resolvingSymlinksInPath()
            let measured = try executableDigest(at: actual)
            guard measured == sha256, !process.isTerminated else {
                throw E2EFailure("The running candidate did not match the approved executable SHA-256.")
            }
            return DraftExitProcess(pid: pid, sha256: measured)
        }
    }

    private struct DraftExitBinding: Decodable, Equatable {
        let account: String
        let generation: String
    }

    private struct DraftExitSelection: Equatable {
        let binding: DraftExitBinding
        let revision: UInt64
    }

    private struct DraftExitGenerations {
        let session: DraftExitSelection
        let draft: Data

        init?(session: DraftExitSelection, draft: Data?) {
            guard let draft, let value = String(data: draft, encoding: .utf8), !value.isEmpty,
                  !value.unicodeScalars.contains(where: { $0.properties.generalCategory == .control }) else {
                return nil
            }
            self.session = session
            self.draft = draft
        }

        func matches(session: DraftExitSelection, draft: Data?) -> Bool {
            self.session == session && self.draft == draft
        }
    }

    private struct DraftExitIndex: Decodable {
        let migrated: Bool
        let profiles: [DraftExitBinding]
        let active: DraftExitBinding?
        let active_revision: UInt64
        let retired: [DraftExitBinding]
        let session_only: [DraftExitBinding]
    }

    private static func draftExitStorageKey(_ domain: String, _ components: [String]) -> String {
        var hash = SHA256()
        hash.update(data: Data(domain.utf8) + Data([0]))
        for component in components {
            let bytes = Data(component.utf8)
            var length = UInt64(bytes.count).bigEndian
            withUnsafeBytes(of: &length) { hash.update(bufferPointer: $0) }
            hash.update(data: bytes)
        }
        return hash.finalize().map { String(format: "%02x", $0) }.joined()
    }

    private static func draftExitPath(_ components: [String], directory: Bool) throws -> URL? {
        var url = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)
        let path = ["Library", "Application Support", "io.github.ivaseeq.Postroom"] + components
        for (index, component) in path.enumerated() {
            url.appendPathComponent(component)
            var metadata = stat()
            guard lstat(url.path, &metadata) == 0 else {
                if errno == ENOENT { return nil }
                throw E2EFailure("Could not verify the draft-exit profile path.")
            }
            let expectDirectory = directory || index < path.count - 1
            guard metadata.st_mode & S_IFMT == (expectDirectory ? S_IFDIR : S_IFREG),
                  metadata.st_uid == getuid() else {
                throw E2EFailure("The draft-exit profile contains an unexpected path or owner.")
            }
        }
        return url
    }

    private static func draftExitPathExists(_ components: [String]) throws -> Bool {
        try draftExitPath(components, directory: false) != nil
    }

    private static func readDraftExitFile(_ components: [String]) throws -> Data? {
        guard let path = try draftExitPath(components, directory: false) else { return nil }
        let fd = open(path.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard fd >= 0 else {
            if errno == ENOENT { return nil }
            throw E2EFailure("Could not open the exact fixture record.")
        }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        defer { try? file.close() }
        var metadata = stat()
        guard fstat(fd, &metadata) == 0, metadata.st_mode & S_IFMT == S_IFREG,
              metadata.st_uid == getuid(), metadata.st_nlink == 1, metadata.st_size <= 65_536 else {
            throw E2EFailure("The exact fixture record has an unexpected type, owner, or size.")
        }
        let data = try file.read(upToCount: 65_537) ?? Data()
        guard data.count <= 65_536 else {
            throw E2EFailure("The exact fixture record exceeds the read limit.")
        }
        return data
    }

    private static func requireFreshDraftExitProfile() throws {
        for directory in ["sessions-v2", "drafts-v1"] {
            guard try draftExitPath([directory], directory: true) == nil else {
                throw E2EFailure("Draft-exit cases require a fresh profile with no V2 catalog or draft directory.")
            }
        }
        try requireNoDraftExitCredentials()
    }

    private static func requireNoDraftExitCredentials() throws {
        let authentication = LAContext()
        authentication.interactionNotAllowed = true
        for version in ["v1", "v2"] {
            let query: [String: Any] = [
                kSecClass as String: kSecClassGenericPassword,
                kSecAttrService as String: "io.github.ivaseeq.postroom.session." + version,
                kSecMatchLimit as String: kSecMatchLimitOne,
                kSecUseAuthenticationContext as String: authentication,
            ]
            guard SecItemCopyMatching(query as CFDictionary, nil) == errSecItemNotFound else {
                throw E2EFailure("A Postroom credential is present or its absence could not be verified.")
            }
        }
    }

    private static func requireExactDraftExitSelection(account: String) throws -> DraftExitSelection {
        guard let data = try readDraftExitFile(["sessions-v2", "index.json"]),
              let fields = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let index = try? JSONDecoder().decode(DraftExitIndex.self, from: data),
              let active = index.active, active.account == account,
              index.active_revision > 0,
              active.generation.range(of: "^[a-f0-9]{64}$", options: .regularExpression) != nil,
              index.migrated, index.profiles == [active], index.retired.isEmpty, index.session_only.isEmpty,
              (fields["removed"] as? [Any])?.isEmpty == true,
              ["selection_clear", "staged", "legacy_cleanup"].allSatisfy({ fields[$0] is NSNull }) else {
            throw E2EFailure("The V2 catalog does not contain only the exact synthetic session.")
        }
        return DraftExitSelection(binding: active, revision: index.active_revision)
    }

    @MainActor
    private static func verifyDraftExit(
        _ mode: DraftExit, app: URL, configuration: NSWorkspace.OpenConfiguration,
        running: NSRunningApplication, candidate: DraftExitCandidate, initialProcess: DraftExitProcess,
        scenario: Scenario, peer: Peer, author: Peer,
        controlChannel: String,
        searchNames: [String], serverNames: [String], expectedAuthor: String, delayControl: Bool,
        postCounter: DraftPostCounter, postBaseline: DraftPostCounter.Snapshot
    ) async throws {
        draftExitStage = "draft_binding"
        guard let port = postCounter.base.port, (1024...65535).contains(port) else {
            throw E2EFailure("Invalid draft-exit relay port.")
        }
        let installation = "http://127.0.0.1:\(port)/"
        let user = try await author.verifiedUserID(username: expectedAuthor)
        let account = draftExitStorageKey("session-account-v2", [installation, user])
        let selection = try requireExactDraftExitSelection(account: account)
        let accountPath = ["drafts-v1", draftExitStorageKey("account", [installation, user])]
        let draftGenerationPath = accountPath + [".generation"]
        // A newly opened draft directory creates its own marker. Remember
        // both owners from the exact account and verify each against itself.
        guard let generations = try DraftExitGenerations(
            session: selection, draft: readDraftExitFile(draftGenerationPath)
        ) else {
            throw E2EFailure("The exact fixture draft directory has no valid generation.")
        }

        func requireUnchangedGenerations() throws {
            guard try generations.matches(
                session: requireExactDraftExitSelection(account: account),
                draft: readDraftExitFile(draftGenerationPath)
            ) else {
                throw E2EFailure("The fixture session or draft generation changed during the scenario.")
            }
        }

        func channelHistory() async throws -> [String: Set<String>] {
            let channels = try await author.joinedChannelIDs()
            guard controlChannel != scenario.channelID, controlChannel != scenario.alternateID,
                  channels.isSuperset(of: [scenario.channelID, scenario.alternateID, controlChannel]) else {
                throw E2EFailure("The fixture must include both seeded channels and a third control channel.")
            }
            var history: [String: Set<String>] = [:]
            for id in channels.sorted() {
                let posts = try await peer.posts(in: id)
                guard posts.count < 40 else {
                    throw E2EFailure("The fixture history exceeds the complete readback window.")
                }
                history[id] = Set(posts.map(\.id))
            }
            return history
        }

        draftExitStage = "fixture_history"
        let beforeControl = try await channelHistory()
        try await peer.send(in: controlChannel, text: "Synthetic draft-exit readback control")
        let baseline = try await channelHistory()
        let roots = try await peer.posts(in: scenario.channelID).filter {
            $0.channel_id == scenario.channelID && $0.root_id == "" && $0.message == scenario.sent
                && $0.id.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil
        }
        guard let oldControl = beforeControl[controlChannel], let newControl = baseline[controlChannel],
              newControl.isSuperset(of: oldControl), newControl.count == oldControl.count + 1,
              roots.count == 1, let root = roots.first else {
            throw E2EFailure("The independent readback did not detect the third-channel control post.")
        }
        let thread = mode.isThread ? try await peer.threadPosts(root: root.id) : []

        func verifyHistory() async throws {
            let current = try await channelHistory()
            let replies = mode.isThread ? try await peer.threadPosts(root: root.id) : []
            guard current == baseline, Set(replies.map(\.id)) == Set(thread.map(\.id)) else {
                throw E2EFailure("The peer observed changed fixture post IDs during draft recovery.")
            }
        }

        let editorIdentifier = mode.isThread ? "reply-draft-editor" : "channel-draft-editor"
        func isDraftEditor(_ item: AXUIElement) -> Bool {
            item.isInput && (item.attribute(kAXIdentifierAttribute) as String?) == editorIdentifier
        }

        func editor(in ui: PostroomWindow) async throws -> AXUIElement {
            try await ui.fill(ui.input(searchNames), scenario.search)
            try ui.click(await ui.roomAction(scenario.channel))
            _ = try await ui.wait("the seeded channel history") { $0.displays(root.message) }
            if mode.isThread {
                try ui.click(await ui.threadAction(for: root.message, id: root.id))
            }
            return try await ui.wait("the exact draft editor", isDraftEditor)
        }

        func requireForegroundEditor(_ editor: AXUIElement, in ui: PostroomWindow, value: String) throws {
            var editorPID: pid_t = 0
            guard AXUIElementGetPid(editor, &editorPID) == .success, editorPID == ui.pid,
                  let current = ui.find(isDraftEditor), CFEqual(editor, current),
                  (editor.attribute(kAXValueAttribute) as String?) == value,
                  NSWorkspace.shared.frontmostApplication?.processIdentifier == ui.pid else {
                throw E2EFailure("The approved foreground process does not own the expected draft editor.")
            }
        }

        let address = mode.isThread ? [scenario.channelID, root.id] : [scenario.channelID]
        let draftPath = accountPath + [draftExitStorageKey("draft", address)]
        func draftBytes() throws -> Data? {
            try requireUnchangedGenerations()
            return try readDraftExitFile(draftPath)
        }

        draftExitStage = "open_editor"
        let ui = PostroomWindow(pid: running.processIdentifier)
        let input = try await editor(in: ui)
        guard (input.attribute(kAXValueAttribute) as String?) == "",
              try !draftExitPathExists(draftPath) else {
            throw E2EFailure("The fixture editor or its exact draft path was already occupied.")
        }
        let initial = scenario.draft + "\n" + UUID().uuidString
        let expected = initial + "\nfinal edit"
        let closeTarget: (window: AXUIElement, button: AXUIElement)?
        if mode.quits {
            closeTarget = nil
        } else {
            guard let window: AXUIElement = ui.application.attribute(kAXFocusedWindowAttribute),
                  let button: AXUIElement = window.attribute(kAXCloseButtonAttribute) else {
                throw E2EFailure("The fixture window has no native Close button.")
            }
            closeTarget = (window, button)
        }
        draftExitStage = "baseline_write"
        try await ui.fill(input, initial)
        let initialBytes = Data(initial.utf8)
        _ = try await until("the baseline at the exact draft address", seconds: 10) {
            try draftBytes() == initialBytes ? true : nil
        }
        let originalWindowWasListed = closeTarget.map { target in
            let windows: [AXUIElement]? = ui.application.attribute(kAXWindowsAttribute)
            return windows?.contains { CFEqual($0, target.window) } == true
        } ?? false
        draftExitStage = "final_edit"
        try requireUnchangedGenerations()
        try requireForegroundEditor(input, in: ui, value: initial)
        let finalBytes = Data(expected.utf8)
        let observeExit = mode == .quitChannel && !delayControl
        let exitNote = observeExit && !running.isTerminated ? DraftExitNote(process: initialProcess) : nil
        let editStarted = ContinuousClock.now
        guard AXUIElementSetAttributeValue(input, kAXValueAttribute as CFString, expected as CFString) == .success,
              (input.attribute(kAXValueAttribute) as String?) == expected else {
            throw E2EFailure("Quick exit unverified: the final edit was not observed in the editor.")
        }
        let editorConfirmedAt = ContinuousClock.now
        var diskCheckedAt: ContinuousClock.Instant?
        var beforeActionAt: ContinuousClock.Instant?
        var quitKeyMilestones: [String: Int64] = [:]
        func milestones() -> [String: Int64] {
            let samples = [
                ("finalEditToEditorConfirmedMs", Optional(editorConfirmedAt)),
                ("finalEditToDiskCheckedMs", diskCheckedAt),
                ("finalEditToBeforeExitActionMs", beforeActionAt),
            ]
            var result = quitKeyMilestones
            if observeExit {
                // 0: registration unavailable, 1: no note observed, 2: note observed.
                result["processExitNoteStatus"] = exitNote == nil ? 0 : 1
                if let received = exitNote?.observedAt(), let beforeActionAt, received >= beforeActionAt {
                    result["processExitNoteStatus"] = 2
                    let elapsed = editStarted.duration(to: received).components
                    result["finalEditToProcessExitNoteMs"] = elapsed.seconds * 1000
                        + elapsed.attoseconds / 1_000_000_000_000_000
                }
            }
            for (key, instant) in samples {
                guard let instant else { continue }
                let elapsed = editStarted.duration(to: instant).components
                result[key] = elapsed.seconds * 1000 + elapsed.attoseconds / 1_000_000_000_000_000
            }
            return result
        }
        defer { draftExitMilestones = milestones() }
        if delayControl {
            _ = try await until("the final draft on disk before the delayed Quit control", seconds: 10) {
                try draftBytes() == finalBytes ? true : nil
            }
        }
        draftExitStage = "before_exit"
        let baselineBeforeExit = try draftBytes() == initialBytes
        diskCheckedAt = .now
        if !delayControl && (!baselineBeforeExit || milliseconds(since: editStarted) >= 80) {
            throw E2EFailure("Quick exit unverified: could not dispatch while only the baseline was on disk within 80 ms.")
        }
        draftExitStage = "exit_action"
        beforeActionAt = .now
        if let closeTarget {
            try ui.click(closeTarget.button)
        } else if mode == .quitChannel && !delayControl {
            try ui.key(12, flags: .maskCommand) { milestone in
                quitKeyMilestones[milestone.rawValue] = milliseconds(since: editStarted)
            }
        } else {
            try ui.key(12, flags: .maskCommand) // Command-Q
        }
        let exitActionMs = milliseconds(since: editStarted)
        draftExitStage = "exit_wait"
        let exitObservedMs: Int64
        do {
            exitObservedMs = try await until("the original process to exit after \(mode.rawValue)", seconds: 15, pollMs: 5) {
                running.isTerminated ? milliseconds(since: editStarted) : nil
            }
        } catch let failure as E2EFailure {
            guard let closeTarget else { throw failure }
            let windows: [AXUIElement]? = running.isTerminated
                ? nil : ui.application.attribute(kAXWindowsAttribute)
            let listed = originalWindowWasListed
                ? windows?.contains { CFEqual($0, closeTarget.window) } : nil
            let windowState = listed.map { $0 ? "present" : "absent" } ?? "unknown"
            let processState = running.isTerminated ? "exited after timeout" : "still running"
            if listed == false && !running.isTerminated {
                var evidence: [String: Any] = [
                    "scenario": mode.rawValue,
                    "outcome": "close_window_gone_process_alive",
                    "oldPID": initialProcess.pid,
                    "executableSHA256": initialProcess.sha256,
                    "windowPresent": false,
                    "processTerminated": false,
                    "relaunchAttempted": false,
                ]
                for (key, value) in milestones() { evidence[key] = value }
                let json = try JSONSerialization.data(withJSONObject: evidence, options: [.sortedKeys])
                print(String(decoding: json, as: UTF8.self))
                throw E2EFailure("Close removed the fixture window while its process remained alive.", exitCode: 3)
            }
            throw E2EFailure(
                "\(mode.rawValue) unverified at exit timeout. Original PID \(running.processIdentifier) \(processState). "
                    + "Original window in the AX window list: \(windowState). No relaunch was attempted."
            )
        }
        // The candidate's first background write is scheduled after 160 ms.
        // Keep a margin and require observed process exit, even for queued keys.
        draftExitStage = "exit_timing"
        draftExitTiming = (exitActionMs, exitObservedMs, baselineBeforeExit)
        let quickExitConfirmed = baselineBeforeExit && exitActionMs < 80 && exitObservedMs < 140
        if delayControl && quickExitConfirmed {
            throw E2EFailure("The delayed Quit control incorrectly qualified as a quick exit.")
        }
        draftExitStage = "post_exit_readback"
        guard try draftBytes() == finalBytes else {
            throw E2EFailure("Draft recovery unverified: the last edit did not match the file after exit and before relaunch.")
        }
        try await verifyHistory()
        try await postCounter.verify(postBaseline)

        draftExitStage = "relaunch"
        try requireDraftExitSession(bundleID: Bundle(url: app)?.bundleIdentifier ?? "")
        try requireUnchangedGenerations()
        let relaunched = try await NSWorkspace.shared.openApplication(at: app, configuration: configuration)
        let restoredProcess = try candidate.verify(relaunched)
        guard restoredProcess.pid != initialProcess.pid else {
            throw E2EFailure("Draft recovery requires a new process of the same candidate executable.")
        }
        draftExitNewProcess = restoredProcess
        draftExitStage = "reopened_readback"
        defer { relaunched.terminate() }
        try requireUnchangedGenerations()
        let restored = PostroomWindow(pid: restoredProcess.pid)
        let restoredEditor = try await editor(in: restored)
        _ = try await until("the exact draft in the reopened editor", seconds: 12) {
            (restoredEditor.attribute(kAXValueAttribute) as String?) == expected ? true : nil
        }
        try requireForegroundEditor(restoredEditor, in: restored, value: expected)
        guard try draftBytes() == finalBytes else {
            throw E2EFailure("The exact draft record did not survive the new process.")
        }
        try await verifyHistory()
        draftExitStage = "sign_out"
        try await signOut(ui: restored, running: relaunched, serverNames: serverNames, draftExit: true)
        guard try draftExitPath(accountPath, directory: true) == nil else {
            throw E2EFailure("The synthetic draft directory remained after sign-out.")
        }
        try await postCounter.verify(postBaseline)
        var evidence: [String: Any] = [
            "scenario": mode.rawValue,
            "oldPID": initialProcess.pid,
            "newPID": restoredProcess.pid,
            "executableSHA256": initialProcess.sha256,
            "newExecutableSHA256": restoredProcess.sha256,
            "finalEditToExitActionMs": exitActionMs,
            "finalEditToObservedProcessExitMs": exitObservedMs,
            "baselineStillOnDiskBeforeExitAction": baselineBeforeExit,
            "quickExitConfirmed": quickExitConfirmed,
            "delayedQuitControl": delayControl,
            "exactDraftOnDiskAfterExit": true,
            "exactDraftRestored": true,
            "peerCheckedChannels": baseline.count,
            "thirdChannelControlDetected": true,
            "peerNewPosts": 0,
            "relayRejectedPostControlAttempts": postBaseline.attempts,
            "clientMessagePostAttempts": 0
        ]
        for (key, value) in milestones() { evidence[key] = value }
        let json = try JSONSerialization.data(withJSONObject: evidence, options: [.sortedKeys])
        print(String(decoding: json, as: UTF8.self))
        if !delayControl && !quickExitConfirmed {
            throw E2EFailure("Ordinary recovery verified by the driver; quick-exit timing failed.", exitCode: 4)
        }
    }

    @MainActor
    static func signOut(ui: PostroomWindow, running: NSRunningApplication, serverNames: [String], credentialService: String? = nil, draftExit: Bool = false) async throws {
        // Sampling can let another window take focus. Restore only this disposable
        // instance before querying its accessibility window and opening its menu.
        if NSWorkspace.shared.frontmostApplication?.processIdentifier != running.processIdentifier {
            running.activate()
            _ = try await until("the fixture application to regain focus", seconds: 5) {
                NSWorkspace.shared.frontmostApplication?.processIdentifier == running.processIdentifier ? true : nil
            }
        }
        if ui.find({ $0.named(["Sign out", "Log out"]) && ui.isAction($0) }) == nil {
            try ui.click(await ui.action(["Workspace menu"]))
        }
        try ui.click(await ui.action(["Sign out", "Log out"]))
        _ = try await ui.input(serverNames)
        if draftExit {
            try requireNoDraftExitCredentials()
        } else {
            try requireNoSavedPostroomSession(service: credentialService)
        }
    }

    private static func profileContainsDraft(_ profile: URL, draft: String) -> Bool {
        guard let entries = FileManager.default.enumerator(at: profile, includingPropertiesForKeys: [.isRegularFileKey]) else {
            return false
        }
        for case let file as URL in entries {
            if file.pathComponents.contains("drafts-v1"),
               (try? file.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true,
               let record = try? String(contentsOf: file, encoding: .utf8), record.contains(draft) {
                return true
            }
        }
        return false
    }

    static func requireNoSavedPostroomSession(service: String? = nil) throws {
        // Query presence only. Never read or display the credential value.
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service ?? "io.github.ivaseeq.postroom.session.v1",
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
