// Appended to a scratch copy of macos.swift by run_account_switch.py.
extension MacOSE2E {
    @MainActor
    private static func runAccountSwitch(_ app: URL, scenarioPath: String) async throws {
        let env = ProcessInfo.processInfo.environment
        let diagnostics = OfflineSwitchDiagnostics(enabled: env["POSTROOM_OFFLINE_SWITCH"] == "1")
        do {
            try await performAccountSwitch(app, scenarioPath: scenarioPath, env: env, diagnostics: diagnostics)
        } catch where diagnostics.enabled {
            throw E2EFailure("Offline account switch failed.")
        }
    }

    @MainActor
    private static func performAccountSwitch(
        _ app: URL, scenarioPath: String, env: [String: String], diagnostics: OfflineSwitchDiagnostics
    ) async throws {
        diagnostics.mark(.setup)
        func required(_ key: String) throws -> String {
            guard let value = env[key], !value.isEmpty else {
                throw E2EFailure("Missing account-switch fixture configuration.")
            }
            return value
        }
        func origin(_ key: String) throws -> URL {
            guard let url = URL(string: try required(key)),
                  url.scheme == "http", url.host == "127.0.0.1",
                  let port = url.port, (1024...65535).contains(port),
                  url.path == "/", url.query == nil, url.fragment == nil,
                  url.user == nil, url.password == nil else {
                throw E2EFailure("Expected a numeric HTTP loopback origin.")
            }
            return url
        }
        let a = try origin("MM_TEST_SWITCH_A")
        let b = try origin("MM_TEST_SWITCH_B")
        let bundle = Bundle(url: app)
        let digest = try required("MM_TEST_DRAFT_EXIT_EXECUTABLE_SHA256")
        guard a.port != b.port,
              let portA = a.port.flatMap(UInt16.init(exactly:)),
              let executable = bundle?.executableURL?.resolvingSymlinksInPath(),
              digest.range(of: "^[a-f0-9]{64}$", options: .regularExpression) != nil else {
            throw E2EFailure("Expected two installations and an approved executable.")
        }
        let candidate = DraftExitCandidate(executable: executable, sha256: digest)
        let scenario = try JSONDecoder().decode(Scenario.self, from: Data(contentsOf: URL(fileURLWithPath: scenarioPath)))
        let user = try required("MM_TEST_SWITCH_USER_ID")
        let offlineToken = try diagnostics.enabled ? required("MM_TEST_SWITCH_TOKEN_A") : nil
        guard offlineToken.map(validSwitchToken) ?? true, [user, scenario.channelID].allSatisfy({
            $0.range(of: "^[a-f0-9]{26}$", options: .regularExpression) != nil
        }) else { throw E2EFailure("Invalid fixture identity.") }

        diagnostics.mark(.fresh_profile)
        try requireDraftExitSession(bundleID: bundle?.bundleIdentifier ?? "")
        guard try draftExitPath([], directory: true) == nil else {
            throw E2EFailure("The stock smoke requires an unused Postroom application-data directory.")
        }
        try requireFreshDraftExitProfile()
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        configuration.addsToRecentItems = false
        configuration.createsNewApplicationInstance = true
        diagnostics.mark(.launch)
        let running = try await NSWorkspace.shared.openApplication(at: app, configuration: configuration)
        diagnostics.mark(.identity)
        let process = try candidate.verify(running)
        diagnostics.verifiedPID(process.pid)
        defer { if !running.isTerminated { running.terminate() } }
        let ui = PostroomWindow(pid: process.pid)
        let login = try required("MM_TEST_SWITCH_LOGIN")
        let accountA = draftExitStorageKey("session-account-v2", [a.absoluteString, user])
        let accountB = draftExitStorageKey("session-account-v2", [b.absoluteString, user])

        func checkForeground() throws {
            guard !running.isTerminated,
                  NSWorkspace.shared.frontmostApplication?.processIdentifier == process.pid else {
                throw E2EFailure("The verified candidate lost the disposable console foreground.")
            }
        }
        func press(_ item: AXUIElement) throws {
            try checkForeground()
            var owner: pid_t = 0
            guard AXUIElementGetPid(item, &owner) == .success, owner == process.pid, ui.isAction(item) else {
                throw E2EFailure("The expected action is no longer available in the verified process.")
            }
            try ui.click(item)
        }
        func fill(_ item: AXUIElement, _ value: String, secret: Bool = false) async throws {
            try checkForeground()
            var owner: pid_t = 0
            guard AXUIElementGetPid(item, &owner) == .success, owner == process.pid else {
                throw E2EFailure("The input no longer belongs to the verified process.")
            }
            try await ui.fill(item, value, secret: secret)
        }
        func signIn(_ server: URL, password: String, adding: Bool = false) async throws {
            if adding { _ = try await ui.action(["Back to accounts"]) }
            try await fill(ui.input(["Server address"]), server.absoluteString)
            try await fill(ui.input(["Username or email", "Username"]), login)
            try await fill(ui.input(["Password"]), password, secret: true)
            try press(await ui.action(["Sign in"]))
        }
        func editor(marker: String) async throws -> AXUIElement {
            try press(await ui.roomAction(scenario.channel))
            _ = try await ui.wait("exact installation history") { $0.displays(marker) }
            return try await ui.wait("channel draft editor") {
                $0.isInput && ($0.attribute(kAXIdentifierAttribute) as String?) == "channel-draft-editor"
            }
        }
        func action(_ name: String, in root: AXUIElement) -> AXUIElement? {
            ui.find({ $0.named([name]) && ui.isAction($0) }, in: root)
        }
        func accountsPane() -> AXUIElement? {
            ui.find { $0.named(["Accounts"]) && action("Close accounts", in: $0) != nil }
        }
        func waitFor<Value>(_ stage: String, before deadline: ContinuousClock.Instant, _ read: () -> Value?) async throws -> Value {
            while ContinuousClock.now < deadline {
                try checkForeground()
                if let value = read() { return value }
                try await Task.sleep(for: .milliseconds(100))
            }
            throw E2EFailure("Timed out waiting for \(stage).")
        }
        func openAccounts(before deadline: ContinuousClock.Instant) async throws -> AXUIElement {
            let opener = try await waitFor("Workspace menu", before: deadline) {
                ui.find { $0.named(["Workspace menu"]) && ui.isAction($0) }
            }
            // The account tab overflow can expose a button with the same label.
            var existing = [AXUIElement]()
            _ = ui.find {
                if $0.named(["Accounts…"]) { existing.append($0) }
                return false
            }
            try press(opener)
            try press(await waitFor("Accounts menu item", before: deadline) {
                ui.find { item in
                    item.named(["Accounts…"]) && ui.isAction(item) && !existing.contains(where: { CFEqual($0, item) })
                }
            })
            return try await waitFor("Accounts panel", before: deadline) { accountsPane() }
        }
        func openAdd() async throws {
            let deadline = ContinuousClock.now + .seconds(25)
            while ContinuousClock.now < deadline {
                let pane = try await openAccounts(before: deadline)
                if let add = action("Add account", in: pane) {
                    try press(add)
                    return
                }
                guard let close = action("Close accounts", in: pane) else {
                    throw E2EFailure("The Accounts panel did not offer its Close action.")
                }
                // Accounts blocks startup handoff while open. Give the app
                // a closed-panel interval before probing again.
                try press(close)
                _ = try await waitFor("Accounts to close", before: deadline) { accountsPane() == nil ? true : nil }
                try await Task.sleep(for: .milliseconds(400))
            }
            throw E2EFailure("Add account did not become available for the remembered source account.")
        }
        func pair(active account: String, after revision: UInt64, source: DraftExitBinding) throws -> DraftExitSelection {
            guard let data = try readDraftExitFile(["sessions-v2", "index.json"]),
                  let index = try? JSONDecoder().decode(DraftExitIndex.self, from: data),
                  index.migrated, index.session_only.isEmpty, index.retired.isEmpty,
                  index.profiles.count == 2, index.profiles.contains(source),
                  Set(index.profiles.map(\.account)) == [accountA, accountB],
                  let active = index.active, active.account == account, index.profiles.contains(active),
                  index.active_revision > revision,
                  index.profiles.allSatisfy({
                      $0.generation.range(of: "^[a-f0-9]{64}$", options: .regularExpression) != nil
                  }) else {
                throw E2EFailure("The exact remembered account pair or current selection could not be confirmed.")
            }
            return DraftExitSelection(binding: active, revision: index.active_revision)
        }
        func draftPath(_ server: URL) -> [String] {
            ["drafts-v1", draftExitStorageKey("account", [server.absoluteString, user]),
             draftExitStorageKey("draft", [scenario.channelID])]
        }
        func draftGeneration(_ server: URL) throws -> Data {
            let path = Array(draftPath(server).dropLast()) + [".generation"]
            guard let generation = try readDraftExitFile(path), !generation.isEmpty else {
                throw E2EFailure("The exact fixture draft scope has no generation.")
            }
            return generation
        }
        func selectAccount(_ server: URL) async throws {
            let deadline = ContinuousClock.now + .seconds(20)
            let pane = try await openAccounts(before: deadline)
            let row = try await waitFor("the exact saved installation row", before: deadline) {
                action("\(login) · @\(login) · \(server.absoluteString)", in: pane)
            }
            try press(row)
            try press(await waitFor("Switch for the selected installation", before: deadline) {
                accountsPane().flatMap { action("Switch", in: $0) }
            })
        }

        diagnostics.mark(.login_a)
        try await signIn(a, password: required("MM_TEST_SWITCH_PASSWORD_A"))
        diagnostics.mark(.editor_a)
        let editorA = try await editor(marker: scenario.sent)
        let rememberedA = try requireExactDraftExitSelection(account: accountA)
        guard rememberedA.revision == 1 else {
            throw E2EFailure("The first manual sign-in did not select the sole remembered account.")
        }
        let initial = "Synthetic A baseline " + UUID().uuidString
        let latest = initial + " final"
        let draftB = "Synthetic B " + UUID().uuidString
        diagnostics.mark(.baseline_a)
        try await fill(editorA, initial)
        _ = try await until("baseline A draft on disk") {
            try readDraftExitFile(draftPath(a)) == Data(initial.utf8) ? true : nil
        }
        if offlineToken == nil { try await fill(editorA, latest) }
        diagnostics.mark(.open_add)
        try await openAdd()
        diagnostics.mark(.login_b)
        try await signIn(b, password: required("MM_TEST_SWITCH_PASSWORD_B"), adding: true)
        diagnostics.mark(.editor_b)
        let editorB = try await editor(marker: scenario.reply)
        let rememberedB = try pair(active: accountB, after: rememberedA.revision, source: rememberedA.binding)
        guard (editorB.attribute(kAXValueAttribute) as String?) == "" else {
            throw E2EFailure("B did not open an empty editor.")
        }
        var beforeReturn = rememberedB
        var offlineGenerations: [Data] = []
        if let token = offlineToken {
            diagnostics.mark(.baseline_b)
            let baselineB = "Synthetic B baseline " + UUID().uuidString
            try await fill(editorB, baselineB)
            _ = try await until("baseline B draft on disk") {
                try readDraftExitFile(draftPath(b)) == Data(baselineB.utf8) ? true : nil
            }
            offlineGenerations = try [draftGeneration(a), draftGeneration(b)]
            diagnostics.mark(.prepare_a)
            try await selectAccount(a)
            let currentA = try await editor(marker: scenario.sent)
            let beforeCut = try pair(active: accountA, after: rememberedB.revision, source: rememberedB.binding)
            guard beforeCut.binding == rememberedA.binding,
                  (currentA.attribute(kAXValueAttribute) as String?) == initial else {
                throw E2EFailure("The source draft was not ready before the offline switch.")
            }
            try checkForeground()
            diagnostics.mark(.initial_pong)
            _ = try await until("A's authenticated WebSocket Pong", pollMs: 200) {
                try checkForeground()
                let ready = try await Task.detached { try switchStatus(port: portA, token: token) }.value
                return ready.liveWebSocket ? true : nil
            }
            diagnostics.mark(.cut)
            _ = try await Task.detached { try requestSwitchFixture(.cut, port: portA, token: token) }.value
            func currentOfflineEditor() throws -> AXUIElement? {
                try checkForeground()
                guard try pair(active: accountA, after: rememberedB.revision, source: rememberedB.binding) == beforeCut else {
                    throw E2EFailure("The exact active account changed after the WebSocket cut.")
                }
                var editors: [AXUIElement] = []
                _ = ui.find {
                    if ($0.attribute(kAXIdentifierAttribute) as String?) == "channel-draft-editor" { editors.append($0) }
                    return false
                }
                guard let editor = editors.first else { return nil }
                var owner: pid_t = 0
                guard editors.count == 1, editor.isInput,
                      AXUIElementGetPid(editor, &owner) == .success, owner == process.pid else {
                    throw E2EFailure("The current editor is ambiguous or outside the verified process.")
                }
                // While rechecking REST access, the local draft editor shares
                // the AX identifier but does not publish the channel context.
                let help: String? = editor.attribute(kAXHelpAttribute)
                guard let channel = help?.components(separatedBy: " · ").first,
                      !channel.isEmpty else { return nil }
                guard channel == scenario.channel else {
                    throw E2EFailure("The current editor identifies a different channel.")
                }
                guard ui.find({ $0.displays(scenario.sent) }) != nil else { return nil }
                return editor
            }

            diagnostics.mark(.offline_edit_a_find)
            let offlineEditor = try await until("the current source editor after the cut", seconds: 5) {
                try currentOfflineEditor()
            }
            guard (offlineEditor.attribute(kAXValueAttribute) as String?) == initial else {
                throw E2EFailure("The current source editor did not retain its baseline.")
            }
            diagnostics.mark(.offline_edit_a_focus)
            try await ui.focus(offlineEditor)
            diagnostics.mark(.offline_edit_a_write)
            guard let target = try currentOfflineEditor(), CFEqual(target, offlineEditor), ui.isFocused(target),
                  (target.attribute(kAXValueAttribute) as String?) == initial,
                  AXUIElementSetAttributeValue(target, kAXValueAttribute as CFString, latest as CFString) == .success else {
                throw E2EFailure("The verified offline editor did not accept the edit.")
            }
            diagnostics.mark(.offline_edit_a_readback)
            _ = try await until("the exact edit in the same offline editor", seconds: 5) {
                guard let target = try currentOfflineEditor() else { return nil as Bool? }
                guard CFEqual(target, offlineEditor), ui.isFocused(target),
                      let value: String = target.attribute(kAXValueAttribute), value == initial || value == latest else {
                    throw E2EFailure("The verified offline editor changed during readback.")
                }
                return value == latest ? true : nil
            }
            diagnostics.mark(.switch_b)
            try await selectAccount(b)
            diagnostics.mark(.editor_b_offline)
            let currentB = try await editor(marker: scenario.reply)
            beforeReturn = try pair(active: accountB, after: beforeCut.revision, source: beforeCut.binding)
            guard beforeReturn.binding == rememberedB.binding,
                  (currentB.attribute(kAXValueAttribute) as String?) == baselineB else {
                throw E2EFailure("The target draft did not match its baseline after switching offline.")
            }
            diagnostics.mark(.edit_b)
            try await fill(currentB, draftB)
            try checkForeground()
            diagnostics.mark(.restore)
            _ = try await Task.detached { try requestSwitchFixture(.restore, port: portA, token: token) }.value
        } else {
            try await fill(editorB, draftB)
        }
        diagnostics.mark(.return_a)
        try await selectAccount(a)
        diagnostics.mark(.returned_a_editor)
        let returned = try await editor(marker: scenario.sent)
        let selectedA = try pair(active: accountA, after: beforeReturn.revision, source: rememberedB.binding)
        guard selectedA.binding == rememberedA.binding else {
            throw E2EFailure("Switch did not return to the original remembered account generation.")
        }
        guard (returned.attribute(kAXValueAttribute) as String?) == latest else {
            throw E2EFailure("Returning to A did not restore the last edit.")
        }
        if let token = offlineToken {
            diagnostics.mark(.restored_pong)
            _ = try await until("A's new authenticated WebSocket Pong after restore", seconds: 25, pollMs: 200) {
                try checkForeground()
                let ready = try await Task.detached { try switchStatus(port: portA, token: token) }.value
                return ready.restoredWebSocket ? true : nil
            }
        }
        diagnostics.mark(.pre_quit_identity)
        guard try candidate.verify(running).pid == process.pid else {
            throw E2EFailure("The account switch changed the verified process.")
        }
        diagnostics.mark(.quit_action)
        try ui.key(12, flags: .maskCommand)
        diagnostics.mark(.quit_wait)
        _ = try await until("verified process quits") { running.isTerminated ? true : nil }
        diagnostics.mark(.disk_readback)
        guard try readDraftExitFile(draftPath(a)) == Data(latest.utf8),
              try readDraftExitFile(draftPath(b)) == Data(draftB.utf8) else {
            throw E2EFailure("The two exact draft files did not survive Quit.")
        }
        var proof: [String: Any] = [
            "outcome": "accountsRestoredAndQuit", "pid": process.pid,
            "executableSHA256": process.sha256,
        ]
        if offlineToken != nil {
            let afterQuit = try pair(active: accountA, after: beforeReturn.revision, source: rememberedB.binding)
            guard afterQuit == selectedA, try [draftGeneration(a), draftGeneration(b)] == offlineGenerations else {
                throw E2EFailure("The exact account or draft scope changed at offline switch exit.")
            }
            proof["wsCutConfirmed"] = true
            proof["wsRestoreAcknowledged"] = true
            proof["wsRestoredBeforeQuit"] = true
            proof["exactDraftFilesAfterQuit"] = [true, true]
        }
        diagnostics.mark(.receipt)
        let json = try JSONSerialization.data(withJSONObject: proof, options: [.sortedKeys])
        print(String(decoding: json, as: UTF8.self))
    }
}


private struct OfflineSwitchDiagnostics {
    enum Stage: String, CaseIterable {
        case setup, fresh_profile, launch, identity
        case login_a, editor_a, baseline_a, open_add, login_b, editor_b, baseline_b
        case prepare_a, initial_pong, cut
        case offline_edit_a_find, offline_edit_a_focus, offline_edit_a_write, offline_edit_a_readback
        case switch_b, editor_b_offline, edit_b
        case restore, return_a, returned_a_editor, restored_pong
        case pre_quit_identity, quit_action, quit_wait, disk_readback, receipt
    }

    let enabled: Bool

    func mark(_ stage: Stage) {
        guard enabled else { return }
        FileHandle.standardError.write(Data("POSTROOM_OFFLINE_SWITCH_STAGE=\(stage.rawValue)\n".utf8))
    }

    func verifiedPID(_ pid: pid_t) {
        guard enabled, pid > 0 else { return }
        FileHandle.standardError.write(Data("POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=\(pid)\n".utf8))
    }
}

private enum SwitchControl: String, Sendable {
    case cut, restore, status
}

private struct SwitchStatus: Decodable, Sendable {
    let liveWebSocket: Bool
    let restoredWebSocket: Bool
}

private func switchStatus(port: UInt16, token: String) throws -> SwitchStatus {
    try JSONDecoder().decode(SwitchStatus.self, from: requestSwitchFixture(.status, port: port, token: token))
}

private func validSwitchToken(_ token: String) -> Bool {
    token.utf8.count == 32 && token.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
}

private func requestSwitchFixture(_ action: SwitchControl, port: UInt16, token: String) throws -> Data {
    guard port >= 1024, validSwitchToken(token) else {
        throw E2EFailure("Invalid offline switch fixture input.")
    }
    let failure = E2EFailure("The loopback fixture did not acknowledge \(action.rawValue).")
    // One HTTP request over a new numeric loopback socket. No URL loading,
    // proxy discovery, redirects, cookies or credential storage.
    let fd = Darwin.socket(AF_INET, SOCK_STREAM, IPPROTO_TCP)
    guard fd >= 0 else { throw failure }
    defer { Darwin.close(fd) }
    var suppressSIGPIPE: Int32 = 1
    guard setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &suppressSIGPIPE, socklen_t(MemoryLayout<Int32>.size)) == 0,
          fcntl(fd, F_SETFL, O_NONBLOCK) == 0 else { throw failure }
    let deadline = DispatchTime.now().uptimeNanoseconds + (action == .cut ? 6_000_000_000 : 3_000_000_000)
    func wait(_ events: Int16) throws {
        while true {
            let now = DispatchTime.now().uptimeNanoseconds
            guard now < deadline else { throw failure }
            let remaining = Int32((deadline - now + 999_999) / 1_000_000)
            var descriptor = pollfd(fd: fd, events: events, revents: 0)
            let result = poll(&descriptor, 1, remaining)
            if result > 0 { return }
            guard result < 0 && errno == EINTR else { throw failure }
        }
    }

    var destination = sockaddr_in()
    destination.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    destination.sin_family = sa_family_t(AF_INET)
    destination.sin_addr = in_addr(s_addr: INADDR_LOOPBACK.bigEndian)
    destination.sin_port = port.bigEndian
    let connected = withUnsafePointer(to: &destination) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
        }
    }
    if connected != 0 {
        guard errno == EINPROGRESS else { throw failure }
        try wait(Int16(POLLOUT))
        var error: Int32 = 0
        var size = socklen_t(MemoryLayout<Int32>.size)
        guard getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size) == 0, error == 0 else {
            throw failure
        }
    }
    let method = action == .status ? "GET" : "POST"
    let request = Array(("\(method) /__switch/\(action.rawValue) HTTP/1.1\r\n"
        + "Host: 127.0.0.1:\(port)\r\nAuthorization: Bearer \(token)\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").utf8)
    try request.withUnsafeBytes { bytes in
        guard let start = bytes.baseAddress else { throw failure }
        var offset = 0
        while offset < bytes.count {
            try wait(Int16(POLLOUT))
            let sent = Darwin.send(fd, start.advanced(by: offset), bytes.count - offset, 0)
            if sent < 0 && (errno == EINTR || errno == EAGAIN) { continue }
            guard sent > 0 else { throw failure }
            offset += sent
        }
    }
    var response = Data()
    var buffer = [UInt8](repeating: 0, count: 512)
    while response.count < 4096 {
        try wait(Int16(POLLIN))
        let length = buffer.withUnsafeMutableBytes { Darwin.recv(fd, $0.baseAddress, $0.count, 0) }
        if length < 0 && (errno == EINTR || errno == EAGAIN) { continue }
        guard length > 0 else { throw failure }
        response.append(contentsOf: buffer.prefix(length))
        if let headers = response.range(of: Data("\r\n\r\n".utf8)) {
            guard headers.upperBound <= 4096,
                  let lines = String(data: response[..<headers.lowerBound], encoding: .ascii)?
                    .components(separatedBy: "\r\n"), let line = lines.first else { throw failure }
            let words = line.split(separator: " ", maxSplits: 2)
            guard words.count == 3, words[0] == "HTTP/1.0" || words[0] == "HTTP/1.1",
                  words[1] == (action == .status ? "200" : "204") else { throw failure }
            if action != .status { return Data() }
            let lengths = lines.filter { $0.lowercased().hasPrefix("content-length:") }
            guard lengths.count == 1, let length = Int(lengths[0].dropFirst("content-length:".count)
                .trimmingCharacters(in: .whitespaces)), (1...512).contains(length) else { throw failure }
            let body = response[headers.upperBound...]
            if body.count == length { return Data(body) }
            if body.count > length { throw failure }
        }
    }
    throw failure
}
