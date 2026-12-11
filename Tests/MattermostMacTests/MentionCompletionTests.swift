import AppKit
import MattermostSwift
import SwiftUI
import Testing
@testable import MattermostMac

struct MentionTokenTests {
    @Test func expandsAcrossCaretAndPreservesPunctuationAndUnicode() throws {
        let text = "👩🏽‍💻 (@alice.), ~town-square"
        let range = (text as NSString).range(of: "@alice")
        let token = try #require(MentionToken(in: text, selection: NSRange(location: range.location + 3, length: 0)))
        #expect(token.marker == "@")
        #expect(token.query == "al")
        #expect(token.range == range)
        let channel = try #require(MentionToken(in: text, selection: NSRange(location: text.utf16.count, length: 0)))
        #expect(channel.query == "town-square")
        #expect(channel.range == (text as NSString).range(of: "~town-square"))
    }

    @Test func ignoresSelectionsEmailsAndLiteralMarkers() {
        for text in ["someone@example", "~~name", "\\@user", "https://server/~team", "hello there"] {
            #expect(MentionToken(in: text, selection: .init(location: text.utf16.count, length: 0)) == nil)
        }
        #expect(MentionToken(in: "@user", selection: .init(location: 1, length: 2)) == nil)
        #expect(MentionToken(in: "hi @", selection: .init(location: 4, length: 0))?.query == "")
    }
}

@Suite(.enabled(if: ProcessInfo.processInfo.environment["MM_TEST_WINDOW"] == "1"))
@MainActor
struct MentionWindowTests {
    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now.advanced(by: .seconds(8))
        while !condition() {
            guard ContinuousClock.now < deadline else { throw ClientError("Timed out waiting for mention lookup") }
            try await Task.sleep(for: .milliseconds(20))
        }
    }

    private func key(_ code: UInt16, _ characters: String, window: NSWindow) throws -> NSEvent {
        try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
            windowNumber: window.windowNumber, context: nil, characters: characters,
            charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code))
    }

    private func window() -> NSWindow {
        _ = NSApplication.shared
        let window = NSWindow(contentRect: .init(x: 0, y: 0, width: 440, height: 270),
            styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        return window
    }

    @Test func replacesAtCaretAndDiscardsLateResults() async throws {
        let window = window()
        defer { window.close() }
        let editor = MessageEditor.Editor(frame: window.contentView!.bounds)
        window.contentView = editor
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(editor)
        let completion = MentionCompletion()
        editor.completion = completion
        var submits = 0
        editor.submit = { submits += 1 }
        var finishOld: CheckedContinuation<[MentionOption], Never>?
        editor.string = "@a"
        editor.setSelectedRange(.init(location: 2, length: 0))
        completion.update(editor) { _ in await withCheckedContinuation { finishOld = $0 } }
        try await waitUntil { finishOld != nil }
        let text = "👋 @abc, next"
        let range = (text as NSString).range(of: "@ab")
        editor.string = text
        editor.setSelectedRange(.init(location: NSMaxRange(range), length: 0))
        let options = [MentionOption(value: "@able", detail: ""), MentionOption(value: "@abby", detail: "Abby")]
        completion.update(editor) { _ in options }
        try await waitUntil { completion.options == options }
        finishOld?.resume(returning: [MentionOption(value: "@stale", detail: "")])
        await Task.yield()
        #expect(completion.options == options)
        editor.keyDown(with: try key(125, "\u{f701}", window: window))
        #expect(completion.selected == 1)
        editor.keyDown(with: try key(36, "\r", window: window))
        #expect(submits == 0)
        #expect(editor.string == "👋 @abby, next")
        #expect(editor.selectedRange().location == ("👋 @abby" as NSString).length)
        editor.keyDown(with: try key(36, "\r", window: window))
        #expect(submits == 1)
    }

    @Test func channelAndThreadOfferServerMatchesInTheirOwnDrafts() async throws {
        let env = ProcessInfo.processInfo.environment
        let site = try Account.normalize(try #require(env["MM_TEST_URL"]))
        try #require(site.host == "127.0.0.1" && site.scheme == "http")
        let token = try #require(env["MM_TEST_TOKEN_A"])
        let room = try #require(env["MM_TEST_CHANNEL"])
        let team = try #require(env["MM_TEST_TEAM"])
        let peer = try #require(env["MM_TEST_USER_B"])
        let transport = ServerTransport.session()
        let client = try MattermostClient(serverURL: site, token: token, urlSession: transport)
        let me = try await client.currentUser()
        let cache = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let model = Workspace(account: Account(server: site, userID: me.id, username: me.username),
            client: client, transport: transport, token: token, storageRoot: cache)
        defer { model.stop(); try? FileManager.default.removeItem(at: cache) }
        model.teamID = team
        let window = window()
        defer { window.close() }
        func editor(in view: NSView?) -> MessageEditor.Editor? {
            guard let view else { return nil }
            if let result = view as? MessageEditor.Editor { return result }
            for child in view.subviews { if let found = editor(in: child) { return found } }
            return nil
        }
        for (root, query, target) in [(nil as String?, "@" + peer, "@" + peer),
                                      ("thread-fixture", "~town", "~town-square")] {
            window.contentView = NSHostingView(rootView: Composer(workspace: model, channel: room, root: root))
            window.makeKeyAndOrderFront(nil)
            try await waitUntil {
                window.contentView?.layoutSubtreeIfNeeded()
                return editor(in: window.contentView) != nil
            }
            let writer = try #require(editor(in: window.contentView))
            window.makeFirstResponder(writer)
            writer.insertText(query, replacementRange: writer.selectedRange())
            let completion = try #require(writer.completion)
            try await waitUntil { completion.options.contains { $0.value == target } }
            let index = try #require(completion.options.firstIndex { $0.value == target })
            for _ in 0..<index { writer.keyDown(with: try key(125, "\u{f701}", window: window)) }
            writer.keyDown(with: try key(48, "\t", window: window))
            #expect(model.drafts[root ?? room] == target + " ")
            #expect(writer.selectedRange().location == target.utf16.count + 1)
        }
        #expect(model.drafts[room] == "@" + peer + " ")
    }
}
