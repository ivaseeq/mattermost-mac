// Appended to a scratch copy of macos.swift by run_account_switch.py.
extension MacOSE2E {
    @MainActor
    private static func runAccountSwitch(_ app: URL, scenarioPath: String) async throws {
        let env = ProcessInfo.processInfo.environment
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
              let executable = bundle?.executableURL?.resolvingSymlinksInPath(),
              digest.range(of: "^[a-f0-9]{64}$", options: .regularExpression) != nil else {
            throw E2EFailure("Expected two installations and an approved executable.")
        }
        let candidate = DraftExitCandidate(executable: executable, sha256: digest)
        let scenario = try JSONDecoder().decode(Scenario.self, from: Data(contentsOf: URL(fileURLWithPath: scenarioPath)))
        let user = try required("MM_TEST_SWITCH_USER_ID")
        guard [user, scenario.channelID].allSatisfy({
            $0.range(of: "^[a-f0-9]{26}$", options: .regularExpression) != nil
        }) else { throw E2EFailure("Invalid fixture identity.") }

        try requireDraftExitSession(bundleID: bundle?.bundleIdentifier ?? "")
        guard try draftExitPath([], directory: true) == nil else {
            throw E2EFailure("The stock smoke requires an unused Postroom application-data directory.")
        }
        try requireFreshDraftExitProfile()
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        configuration.addsToRecentItems = false
        configuration.createsNewApplicationInstance = true
        let running = try await NSWorkspace.shared.openApplication(at: app, configuration: configuration)
        let process = try candidate.verify(running)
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

        try await signIn(a, password: required("MM_TEST_SWITCH_PASSWORD_A"))
        let editorA = try await editor(marker: scenario.sent)
        let rememberedA = try requireExactDraftExitSelection(account: accountA)
        guard rememberedA.revision == 1 else {
            throw E2EFailure("The first manual sign-in did not select the sole remembered account.")
        }
        let initial = "Synthetic A baseline " + UUID().uuidString
        let latest = initial + " final"
        let draftB = "Synthetic B " + UUID().uuidString
        try await fill(editorA, initial)
        _ = try await until("baseline A draft on disk") {
            try readDraftExitFile(draftPath(a)) == Data(initial.utf8) ? true : nil
        }
        try await fill(editorA, latest)
        try await openAdd()
        try await signIn(b, password: required("MM_TEST_SWITCH_PASSWORD_B"), adding: true)
        let editorB = try await editor(marker: scenario.reply)
        let rememberedB = try pair(active: accountB, after: rememberedA.revision, source: rememberedA.binding)
        guard (editorB.attribute(kAXValueAttribute) as String?) == "" else {
            throw E2EFailure("B did not open an empty editor.")
        }
        try await fill(editorB, draftB)
        let switchDeadline = ContinuousClock.now + .seconds(20)
        _ = try await openAccounts(before: switchDeadline)
        let source = try await waitFor("the row for installation A", before: switchDeadline) {
            accountsPane().flatMap { pane in
                action("\(login) · @\(login) · \(a.absoluteString)", in: pane)
            }
        }
        try press(source)
        try press(await waitFor("Switch for installation A", before: switchDeadline) {
            accountsPane().flatMap { action("Switch", in: $0) }
        })
        let returned = try await editor(marker: scenario.sent)
        let selectedA = try pair(active: accountA, after: rememberedB.revision, source: rememberedB.binding)
        guard selectedA.binding == rememberedA.binding else {
            throw E2EFailure("Switch did not return to the original remembered account generation.")
        }
        guard (returned.attribute(kAXValueAttribute) as String?) == latest else {
            throw E2EFailure("Returning to A did not restore the last edit.")
        }
        guard try candidate.verify(running).pid == process.pid else {
            throw E2EFailure("The account switch changed the verified process.")
        }
        try ui.key(12, flags: .maskCommand)
        _ = try await until("verified process quits") { running.isTerminated ? true : nil }
        guard try readDraftExitFile(draftPath(a)) == Data(latest.utf8),
              try readDraftExitFile(draftPath(b)) == Data(draftB.utf8) else {
            throw E2EFailure("The two exact draft files did not survive Quit.")
        }
        let proof: [String: Any] = [
            "outcome": "accountsRestoredAndQuit", "pid": process.pid,
            "executableSHA256": process.sha256,
        ]
        let json = try JSONSerialization.data(withJSONObject: proof, options: [.sortedKeys])
        print(String(decoding: json, as: UTF8.self))
    }
}
