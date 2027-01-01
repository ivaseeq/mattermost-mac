extension MacOSE2E {
    @MainActor
    private static func verifyOutboxThread(
        app: URL, configuration: NSWorkspace.OpenConfiguration, running: NSRunningApplication,
        candidate: DraftExitCandidate, original: DraftExitProcess, ui: PostroomWindow,
        peer: Peer, scenario: Scenario, author: String, peerID: String, armToken: String,
        base: URL, searchNames: [String], serverNames: [String], rootID: String,
        rootText: String, directory: URL
    ) async throws {
        let failed = E2EFailure("The isolated outbox thread proof did not complete.")
        struct Ack: Decodable { let id: String; let pending_post_id: String }
        struct Draft: Decodable {
            struct Pending: Decodable {
                struct Send: Decodable {
                    let pending_id: String
                    let channel_id: String
                    let root_id: String
                    let body: String
                }
                let send: Send
                let preserve_draft: Bool
            }
            let draft: String
            let pending: Pending
        }
        func stage(_ name: String) {
            FileHandle.standardError.write(Data("POSTROOM_DAILY_STAGE=\(name)\n".utf8))
        }
        func focused(_ target: PostroomWindow) throws -> AXUIElement {
            guard NSWorkspace.shared.frontmostApplication?.processIdentifier == target.pid,
                  let window: AXUIElement = target.application.attribute(kAXFocusedWindowAttribute),
                  window.role == "AXWindow", owned(window, target) else { throw failed }
            return window
        }
        func owned(_ element: AXUIElement, _ target: PostroomWindow) -> Bool {
            var pid: pid_t = 0
            return AXUIElementGetPid(element, &pid) == .success && pid == target.pid
        }
        func openThread(_ target: PostroomWindow) async throws -> AXUIElement {
            let window = try focused(target)
            let opener = try await until("the exact seeded thread opener") {
                target.replyFocusOpener(rootID: rootID, rootText: rootText, in: window)
            }
            guard CFEqual(try focused(target), window),
                  let exact = target.replyFocusOpener(rootID: rootID, rootText: rootText, in: window),
                  CFEqual(exact, opener) else { throw failed }
            try target.click(opener)
            _ = try await until("the seeded thread panel") { target.dailyThreadPanel(rootText: rootText) }
            return window
        }
        func editor(_ target: PostroomWindow, in window: AXUIElement) -> AXUIElement? {
            var matches: [AXUIElement] = []
            _ = target.find({
                if owned($0, target), $0.isInput,
                   ($0.attribute(kAXIdentifierAttribute) as String?) == "reply-draft-editor" {
                    matches.append($0)
                }
                return false
            }, in: window)
            return matches.count == 1 ? matches.first : nil
        }
        func sendAction(in window: AXUIElement) throws -> AXUIElement? {
            var matches: [AXUIElement] = []
            _ = ui.find({
                if owned($0, ui), $0.named(["Send reply"]), ui.isAction($0) { matches.append($0) }
                return false
            }, in: window)
            guard matches.count <= 1 else { throw failed }
            return matches.first
        }
        func write(_ value: String, to input: AXUIElement, in window: AXUIElement) async throws {
            try await ui.focus(input)
            guard CFEqual(try focused(ui), window), ui.dailyThreadPanel(rootText: rootText) != nil,
                  let current = editor(ui, in: window), CFEqual(input, current),
                  let focus: AXUIElement = ui.application.attribute(kAXFocusedUIElementAttribute),
                  CFEqual(focus, input),
                  AXUIElementSetAttributeValue(input, kAXValueAttribute as CFString, value as CFString) == .success,
                  (input.attribute(kAXValueAttribute) as String?) == value else { throw failed }
        }
        func independentlyRead(_ expected: String? = nil) async throws -> [Peer.Post] {
            guard try await peer.verifiedUserID() == peerID else { throw failed }
            let posts = try await peer.threadPosts(root: rootID)
            let roots = posts.filter { $0.id == rootID && $0.channel_id == scenario.channelID &&
                ($0.root_id ?? "").isEmpty && $0.message == rootText && $0.user_id == author }
            guard roots.count == 1 else { throw failed }
            if let expected {
                let replies = posts.filter { $0.id != rootID }
                guard replies.count == 1, let reply = replies.first, reply.id == expected,
                      reply.channel_id == scenario.channelID, reply.root_id == rootID,
                      reply.user_id == author, reply.message == scenario.reply else { throw failed }
            }
            return posts
        }
        guard let port = base.port, try await independentlyRead().count == 1 else { throw failed }
        let installation = "http://127.0.0.1:\(port)/"
        let account = draftExitStorageKey("session-account-v2", [installation, author])
        let binding = try requireExactDraftExitSelection(account: account).binding
        let path = ["drafts-v1", draftExitStorageKey("account", [installation, author]),
                    draftExitStorageKey("draft", [scenario.channelID, rootID])]
        let exactText = scenario.draft + " " + UUID().uuidString
        let prefix = Data([255] + Array("Postroom-outbox-v1\n".utf8))
        stage("outbox_thread_open")
        let window = try await openThread(ui)
        guard let input = editor(ui, in: window), (input.attribute(kAXValueAttribute) as String?) == "",
              try readDraftExitFile(path) == nil else { throw failed }
        try await write(scenario.reply, to: input, in: window)
        try await peer.armDailySend(token: armToken)
        stage("outbox_thread_send")
        let send = try await until("Send in the exact thread") {
            try sendAction(in: window)
        }
        guard CFEqual(try focused(ui), window), ui.dailyThreadPanel(rootText: rootText) != nil,
              let current = editor(ui, in: window), CFEqual(input, current),
              (current.attribute(kAXValueAttribute) as String?) == scenario.reply,
              let exactSend = try sendAction(in: window), CFEqual(exactSend, send) else { throw failed }
        try ui.click(exactSend)
        stage("outbox_thread_ack_lost")
        let ack = try await until("the lost response for the committed reply") { () -> Ack? in
            guard let bytes = try? Data(contentsOf: directory.appendingPathComponent("dropped-ack.json")) else {
                return nil
            }
            return try? JSONDecoder().decode(Ack.self, from: bytes)
        }
        _ = try await independentlyRead(ack.id)
        guard let pendingEditor = editor(ui, in: window), ui.dailyThreadPanel(rootText: rootText) != nil else {
            throw failed
        }
        stage("outbox_thread_new_edit")
        try await write(exactText, to: pendingEditor, in: window)
        guard try candidate.verify(running).pid == original.pid, CFEqual(try focused(ui), window) else {
            throw failed
        }
        try ui.key(12, flags: .maskCommand)
        _ = try await until("the original process to exit", seconds: 15) { running.isTerminated ? true : nil }
        stage("outbox_thread_pending_on_disk")
        guard let bytes = try readDraftExitFile(path), bytes.starts(with: prefix) else { throw failed }
        let persisted = try JSONDecoder().decode(Draft.self, from: bytes.dropFirst(prefix.count))
        let pending = persisted.pending.send
        guard persisted.draft == exactText, persisted.pending.preserve_draft,
              pending.pending_id == ack.pending_post_id, pending.channel_id == scenario.channelID,
              pending.root_id == rootID, pending.body == scenario.reply else { throw failed }

        stage("outbox_thread_reopen")
        try requireDraftExitSession(bundleID: Bundle(url: app)?.bundleIdentifier ?? "")
        try Data().write(to: directory.appendingPathComponent("reopened"), options: .withoutOverwriting)
        let resumed = try await NSWorkspace.shared.openApplication(at: app, configuration: configuration)
        defer { if !resumed.isTerminated { resumed.terminate() } }
        let newProcess = try candidate.verify(resumed)
        guard newProcess.pid != original.pid else { throw failed }
        let next = PostroomWindow(pid: newProcess.pid)
        try await openDailyChannel(next, searchNames: searchNames, scenario: scenario)
        let nextWindow = try await openThread(next)
        stage("outbox_thread_restored")
        _ = try await until("the same reply and the newer draft in the reopened thread") { () -> Bool? in
            guard CFEqual(try focused(next), nextWindow),
                  let current = editor(next, in: nextWindow),
                  (current.attribute(kAXValueAttribute) as String?) == exactText,
                  next.showsDailyReply(scenario.reply, id: ack.id, rootText: rootText),
                  try readDraftExitFile(path) == Data(exactText.utf8) else { return nil }
            return true
        }
        guard try requireExactDraftExitSelection(account: account).binding == binding else { throw failed }
        _ = try await independentlyRead(ack.id)
        guard try candidate.verify(resumed).pid == newProcess.pid else { throw failed }
        _ = try focused(next)
        try await signOut(ui: next, running: resumed, serverNames: serverNames, draftExit: true)
        guard try candidate.verify(resumed).pid == newProcess.pid else { throw failed }
        try next.key(12, flags: .maskCommand)
        _ = try await until("the reopened process to exit", seconds: 15) { resumed.isTerminated ? true : nil }
        _ = try await independentlyRead(ack.id)
        let evidence: [String: Any] = [
            "scenario": "outbox-thread", "executableSHA256": original.sha256,
            "oldPID": original.pid, "newPID": newProcess.pid,
            "pendingSurvivedFirstQuit": true, "confirmedWithoutRetry": true,
            "newerDraftRestored": true, "sameReplyReadIndependently": true,
        ]
        print(String(decoding: try JSONSerialization.data(withJSONObject: evidence), as: UTF8.self))
    }

}
