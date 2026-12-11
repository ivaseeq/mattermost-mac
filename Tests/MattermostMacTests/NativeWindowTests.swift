import AppKit
import MattermostSwift
import SwiftUI
import Testing
@testable import MattermostMac

/// Exercise the real window without granting the CI runner control of other applications.
@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_WINDOW"] == "1"))
@MainActor
struct NativeWindowTests {
    private func descendant<T: NSView>(_ type: T.Type, in root: NSView?, where matches: (T) -> Bool) -> T? {
        guard let root else { return nil }
        if let value = root as? T, matches(value) { return value }
        for child in root.subviews {
            if let value = descendant(type, in: child, where: matches) { return value }
        }
        return nil
    }

    private func wait<T>(_ description: String, until read: () async throws -> T?) async throws -> T {
        let deadline = ContinuousClock.now.advanced(by: .seconds(30))
        repeat {
            if let value = try await read() { return value }
            try await Task.sleep(for: .milliseconds(100))
        } while ContinuousClock.now < deadline
        throw ClientError("Timed out waiting for " + description)
    }

    @Test func switcherOpensHighlightedResultAndResetsOnEdit() async throws {
        let site = try Account.normalize("http://127.0.0.1:1")
        let transport = ServerTransport.session()
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let model = Workspace(account: Account(server: site, userID: "sample", username: "sample"),
            client: try MattermostClient(serverURL: site, token: "fixture", urlSession: transport),
            transport: transport, token: "fixture", storageRoot: directory)
        defer { model.stop(); try? FileManager.default.removeItem(at: directory) }
        let rooms = [["id": "a", "team": "design", "name": "alpha", "title": "Alpha", "type": "O"],
                     ["id": "b", "team": "design", "name": "beta", "title": "Beta", "type": "O"]]
        model.rooms = try JSONDecoder().decode([Room].self, from: JSONEncoder().encode(rooms))
        model.teamID = "design"
        _ = NSApplication.shared
        let window = NSWindow(contentRect: .init(x: 0, y: 0, width: 460, height: 340),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        var opened: String?
        window.contentView = NSHostingView(rootView: ConversationSwitcher(workspace: model,
            openRoom: { opened = $0.id }, openPerson: { _ in }, cancel: {}))
        window.makeKeyAndOrderFront(nil)
        let field = try await wait("the switcher search field") {
            window.contentView?.layoutSubtreeIfNeeded()
            return descendant(NSSearchField.self, in: window.contentView) { _ in true }
        }
        field.selectText(nil)
        let editor = try #require(field.currentEditor() as? NSTextView)
        editor.doCommand(by: #selector(NSResponder.moveDown(_:)))
        editor.doCommand(by: #selector(NSResponder.insertNewline(_:)))
        #expect(opened == "b")
        editor.insertText("l", replacementRange: .init(location: 0, length: 0))
        try await Task.sleep(for: .milliseconds(80))
        editor.doCommand(by: #selector(NSResponder.insertNewline(_:)))
        #expect(opened == "a")
        #expect(field.stringValue == "l")
    }

    @Test func sendReceiveAndRestoreInNativeWindow() async throws {
        let env = ProcessInfo.processInfo.environment
        let site = try Account.normalize(try #require(env["MM_TEST_URL"]))
        try #require(site.host == "127.0.0.1" && site.scheme == "http")
        let token = try #require(env["MM_TEST_TOKEN_A"])
        let room = try #require(env["MM_TEST_CHANNEL"])
        let peer = try MattermostClient(serverURL: site, token: #require(env["MM_TEST_TOKEN_B"]))
        let me = try await MattermostClient(serverURL: site, token: token).currentUser()
        let cache = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: cache) }
        func workspace() throws -> Workspace {
            let transport = ServerTransport.session()
            let api = try MattermostClient(serverURL: site, token: token, urlSession: transport)
            return Workspace(account: Account(server: site, userID: me.id, username: me.username),
                             client: api, transport: transport, token: token, storageRoot: cache)
        }
        _ = NSApplication.shared
        let window = NSWindow(contentRect: .init(x: 0, y: 0, width: 1000, height: 690),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }

        func editor() async throws -> MessageEditor.Editor {
            try await wait("the channel editor") {
                window.contentView?.layoutSubtreeIfNeeded()
                return descendant(MessageEditor.Editor.self, in: window.contentView) {
                    $0.accessibilityLabel() == "Channel message"
                }
            }
        }
        func visibleMessage(_ body: String) async throws {
            _ = try await wait("a visible server message") {
                window.contentView?.layoutSubtreeIfNeeded()
                return descendant(MessageTableCell.self, in: window.contentView) {
                    $0.host.rootView.message.body == body
                }
            }
        }
        let first = try workspace()
        defer { if first.active { first.stop() } }
        window.contentView = NSHostingView(rootView: WorkspaceView(workspace: first, signOut: {}))
        window.orderFront(nil)
        await first.start()
        await first.select(room)
        _ = try await wait("the WebSocket") { first.connection == "Connected" ? true : nil }
        let writer = try await editor()
        #expect(first.readingWindow === window)
        first.routingNotification = true
        #expect(!first.conversationIsVisible)
        first.routingNotification = false
        let sheet = NSWindow(contentRect: .init(x: 0, y: 0, width: 300, height: 120),
                             styleMask: [.titled], backing: .buffered, defer: false)
        window.beginSheet(sheet, completionHandler: nil)
        #expect(window.attachedSheet === sheet)
        #expect(!first.conversationIsVisible)
        window.endSheet(sheet)
        let nonce = UUID().uuidString
        let outbound = "Window send " + nonce
        writer.insertText(outbound, replacementRange: NSRange(location: 0, length: 0))
        let send = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
            timestamp: 0, windowNumber: window.windowNumber, context: nil, characters: "\r",
            charactersIgnoringModifiers: "\r", isARepeat: false, keyCode: 36))
        writer.keyDown(with: send)
        _ = try await wait("the peer to confirm the outgoing message") {
            try await peer.posts(channelID: room, perPage: 20).orderedPosts.first { $0.message == outbound && $0.userId == me.id }
        }
        let inbound = "Live reply " + nonce
        _ = try await peer.sendPost(channelID: room, message: inbound)
        try await visibleMessage(inbound)
        let draft = "Window draft " + nonce
        writer.insertText(draft, replacementRange: NSRange(location: 0, length: writer.string.utf16.count))
        try #require(first.drafts[room] == draft)
        first.stop()

        let restored = try workspace()
        defer { restored.stop() }
        window.contentView = NSHostingView(rootView: WorkspaceView(workspace: restored, signOut: {}))
        await restored.start()
        try await visibleMessage(inbound)
        let restoredEditor = try await editor()
        #expect(restoredEditor.string == draft)
    }
}
