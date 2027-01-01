import AppKit
import ApplicationServices

enum ReplyFocusStage: String {
    case resize = "focus_resize"
    case seedOpener = "focus_seed_opener"
    case opener = "focus_opener"
    case open = "focus_open"
    case peerIdentity = "focus_peer_identity"
    case baseline = "focus_thread_baseline"
    case compactPanel = "focus_compact_panel"
    case focusEditor = "focus_editor"
    case writeDraft = "focus_draft_write"
    case readDraft = "focus_draft_readback"
    case peerReply = "focus_peer_reply"
    case replyIdentity = "focus_reply_identity"
    case replyVisible = "focus_reply_visible"
    case draftIntegrity = "focus_draft_integrity"
    case escape = "focus_escape"
    case restoreOpener = "focus_restore_opener"
    case restoreWindow = "focus_restore_window"
    case restoreThreadClose = "focus_restore_thread_close"
    case restoreChannel = "focus_restore_channel"
    case restoreOpenerMissing = "focus_restore_opener_missing"
    case restoreOpenerFocus = "focus_restore_opener_focus"

    func report() {
        FileHandle.standardError.write(Data("POSTROOM_DAILY_STAGE=\(rawValue)\n".utf8))
    }
}

struct ReplyFocusReceipt {
    let answerID: String

    var evidence: [String: Any] {
        [
            "compactWidthVerified": true,
            "channelTimelineHidden": true,
            "focusedEditorBeforeReply": true,
            "focusedEditorAfterReply": true,
            "exactDraftUnchanged": true,
            "peerReplyVisible": true,
            "escapeFocus": "originalThreadOpener",
        ]
    }
}

extension PostroomWindow {
    private func ownsReplyFocusElement(_ element: AXUIElement) -> Bool {
        var owner: pid_t = 0
        return AXUIElementGetPid(element, &owner) == .success && owner == pid
    }

    private func replyFocusWindowSize(_ window: AXUIElement) -> CGSize? {
        guard ownsReplyFocusElement(window), window.role == "AXWindow",
              let value: CFTypeRef = window.attribute(kAXSizeAttribute),
              CFGetTypeID(value) == AXValueGetTypeID() else { return nil }
        var size = CGSize.zero
        guard AXValueGetValue(value as! AXValue, .cgSize, &size), size.height > 0 else { return nil }
        return size
    }

    func isCompactReplyFocusWindow(_ window: AXUIElement) -> Bool {
        guard let width = replyFocusWindowSize(window)?.width else { return false }
        return width < 1110 && abs(width - 900) < 3
    }

    func replyFocusChannelEditor(in window: AXUIElement) -> AXUIElement? {
        find({ ownsReplyFocusElement($0) && $0.isInput
            && ($0.attribute(kAXIdentifierAttribute) as String?) == "channel-draft-editor" }, in: window)
    }

    @MainActor
    func prepareCompactReplyFocusWindow() async throws -> AXUIElement {
        let windows: [AXUIElement] = application.attribute(kAXWindowsAttribute) ?? []
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid,
              windows.count == 1, let window = windows.first, var size = replyFocusWindowSize(window) else {
            throw E2EFailure("Expected one verified foreground reply-focus window.")
        }
        size.width = 900
        guard let value = AXValueCreate(.cgSize, &size),
              AXUIElementSetAttributeValue(window, kAXSizeAttribute as CFString, value) == .success else {
            throw E2EFailure("The reply-focus window rejected the compact size.")
        }
        _ = try await until("the compact reply-focus window", seconds: 5) { () -> Bool? in
            guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else {
                throw E2EFailure("The reply-focus window lost the foreground during resize.")
            }
            return isCompactReplyFocusWindow(window) ? true : nil
        }
        return window
    }

    func replyFocusOpener(rootID: String, rootText: String, in window: AXUIElement) -> AXUIElement? {
        guard let row = find({
            ownsReplyFocusElement($0) && ($0.attribute(kAXIdentifierAttribute) as String?) == "post-" + rootID
        }, in: window), find({ ownsReplyFocusElement($0) && $0.displays(rootText) }, in: row) != nil else { return nil }
        return find({ ownsReplyFocusElement($0) && $0.named(["Open thread by"], prefix: true) && isAction($0) }, in: row)
    }

    /// Call in a clean hosted ARM64 VM after console, profile and package verification.
    /// The caller sends the synthetic root through the app, verifies it and opens its thread.
    /// This helper neither sends the draft nor launches or closes the app.
    @MainActor
    func verifyReplyFocus(
        running: NSRunningApplication,
        peer: Peer,
        scenario: Scenario,
        rootID: String,
        peerUserID: String,
        window: AXUIElement
    ) async throws -> ReplyFocusReceipt {
        func validID(_ value: String) -> Bool {
            value.range(of: "^[a-z0-9]{26}$", options: .regularExpression) != nil
        }

        let env = ProcessInfo.processInfo.environment
        guard env["GITHUB_ACTIONS"] == "true", env["RUNNER_ENVIRONMENT"] == "github-hosted",
              env["RUNNER_OS"] == "macOS", env["RUNNER_ARCH"] == "ARM64", AXIsProcessTrusted(),
              scenario.serverVersion.hasPrefix("postroom-synthetic-"),
              peer.base.scheme == "http", peer.base.host == "127.0.0.1",
              let port = peer.base.port, (1024...65535).contains(port),
              peer.base.path.isEmpty || peer.base.path == "/",
              peer.base.user == nil, peer.base.password == nil, peer.base.query == nil, peer.base.fragment == nil,
              [rootID, scenario.channelID, peerUserID].allSatisfy(validID),
              !scenario.sent.isEmpty, !scenario.reply.isEmpty, scenario.sent != scenario.reply else {
            throw E2EFailure("Reply focus requires the approved synthetic fixture.")
        }

        func checkProcess() throws {
            guard running.processIdentifier == pid, !running.isTerminated,
                  NSWorkspace.shared.frontmostApplication?.processIdentifier == pid,
                  isCompactReplyFocusWindow(window) else {
                throw E2EFailure("The reply-focus process lost the verified compact window.")
            }
        }

        func exactFocus(_ expected: AXUIElement) -> Bool {
            guard ownsReplyFocusElement(expected), let value: CFTypeRef = application.attribute(kAXFocusedUIElementAttribute),
                  CFGetTypeID(value) == AXUIElementGetTypeID() else { return false }
            let focused = value as! AXUIElement
            return ownsReplyFocusElement(focused) && CFEqual(focused, expected)
        }

        func replyEditor() -> AXUIElement? {
            find({
                ownsReplyFocusElement($0) && $0.isInput
                    && ($0.attribute(kAXIdentifierAttribute) as String?) == "reply-draft-editor"
            }, in: window)
        }

        func channelTimelineHidden() -> Bool {
            replyFocusChannelEditor(in: window) == nil && find({
                ownsReplyFocusElement($0) && ($0.attribute(kAXIdentifierAttribute) as String?) == "post-" + rootID
            }, in: window) == nil
        }

        func assertDraft(_ editor: AXUIElement, _ draft: String) throws {
            do { try checkProcess() } catch {
                ReplyFocusStage.draftIntegrity.report()
                throw error
            }
            guard channelTimelineHidden(), let current = replyEditor(), CFEqual(current, editor), exactFocus(editor),
                  let value: String = editor.attribute(kAXValueAttribute),
                  value.utf8.elementsEqual(draft.utf8) else {
                ReplyFocusStage.draftIntegrity.report()
                throw E2EFailure("The exact reply editor lost focus or changed its draft.")
            }
        }

        ReplyFocusStage.peerIdentity.report()
        try checkProcess()
        guard try await peer.verifiedUserID() == peerUserID else {
            throw E2EFailure("The synthetic peer identity did not match.")
        }
        ReplyFocusStage.baseline.report()
        let baseline = try await peer.threadPosts(root: rootID)
        guard baseline.filter({
            $0.id == rootID && $0.channel_id == scenario.channelID
                && ($0.root_id ?? "").isEmpty && $0.message == scenario.sent
        }).count == 1, !baseline.contains(where: { $0.message == scenario.reply }) else {
            throw E2EFailure("The synthetic thread baseline did not match.")
        }
        ReplyFocusStage.compactPanel.report()
        let editor = try await until("the reply editor for the synthetic root", seconds: 8) {
            try checkProcess()
            guard channelTimelineHidden(), dailyThreadPanel(rootText: scenario.sent) != nil else { return nil as AXUIElement? }
            return replyEditor()
        }
        guard (editor.attribute(kAXValueAttribute) as String?) == "" else {
            throw E2EFailure("The synthetic reply editor is not empty at baseline.")
        }
        let draft = "Synthetic reply focus draft " + UUID().uuidString
        ReplyFocusStage.focusEditor.report()
        try await focus(editor)
        try checkProcess()
        ReplyFocusStage.writeDraft.report()
        guard exactFocus(editor), AXUIElementSetAttributeValue(
            editor, kAXValueAttribute as CFString, draft as CFString
        ) == .success else {
            throw E2EFailure("The focused reply editor refused the synthetic draft.")
        }
        ReplyFocusStage.readDraft.report()
        _ = try await until("the exact synthetic draft before the reply", seconds: 5) {
            try checkProcess()
            guard exactFocus(editor) else { throw E2EFailure("The reply editor lost focus before the peer replied.") }
            let value: String? = editor.attribute(kAXValueAttribute)
            return value?.utf8.elementsEqual(draft.utf8) == true ? true : nil
        }
        try assertDraft(editor, draft)

        ReplyFocusStage.peerReply.report()
        let answer = try await peer.dailyReply(to: rootID, in: scenario.channelID, text: scenario.reply)
        ReplyFocusStage.replyIdentity.report()
        guard validID(answer.id), answer.id != rootID, !baseline.contains(where: { $0.id == answer.id }),
              answer.root_id == rootID, answer.channel_id == scenario.channelID,
              answer.user_id == peerUserID, answer.message == scenario.reply else {
            throw E2EFailure("The new reply did not match the synthetic peer and root.")
        }
        ReplyFocusStage.replyVisible.report()
        _ = try await until("the new reply with focus and draft intact", seconds: 12) {
            try assertDraft(editor, draft)
            return showsDailyReply(scenario.reply, id: answer.id, rootText: scenario.sent) ? true : nil
        }
        try assertDraft(editor, draft)
        ReplyFocusStage.escape.report()
        try key(53) // Escape from the same verified editor, without refocusing.
        ReplyFocusStage.restoreOpener.report()
        var lastStage = ReplyFocusStage.restoreOpener
        func waitingFor(_ stage: ReplyFocusStage) -> Bool? {
            if stage != lastStage {
                stage.report()
                lastStage = stage
            }
            return nil
        }
        _ = try await until("Escape to restore focus to the original thread opener", seconds: 5) {
            do { try checkProcess() } catch {
                ReplyFocusStage.restoreWindow.report()
                throw error
            }
            guard replyEditor() == nil, replyFocusChannelEditor(in: window) != nil,
                  let restored = replyFocusOpener(rootID: rootID, rootText: scenario.sent, in: window) else {
                // Sample the blocked surface again before attributing a transient AX update.
                if replyEditor() != nil { return waitingFor(.restoreThreadClose) }
                if replyFocusChannelEditor(in: window) == nil { return waitingFor(.restoreChannel) }
                if replyFocusOpener(rootID: rootID, rootText: scenario.sent, in: window) == nil {
                    return waitingFor(.restoreOpenerMissing)
                }
                return waitingFor(.restoreOpener)
            }
            guard exactFocus(restored) else { return waitingFor(.restoreOpenerFocus) }
            return true
        }
        return ReplyFocusReceipt(answerID: answer.id)
    }
}
