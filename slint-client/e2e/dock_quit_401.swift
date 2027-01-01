// Append to the scratch copy of macos.swift and compile with dock_quit.swift.
import Foundation

private enum Dock401Stage: String {
    case setup, fresh_profile, launch, identity, login, channel, arm, refresh, held
    case edit, release, expiry, expiry_fixture, expiry_focus, expiry_editor, expiry_login
    case expiry_fixture_io, expiry_fixture_status, expiry_fixture_framing, expiry_fixture_json
    case expiry_fixture_releasing, expiry_fixture_unexpected, expiry_fixture_failed
    case expiry_fixture_stopped, expiry_fixture_hold_timeout, expiry_fixture_release_state
    case expiry_fixture_client_closed, expiry_fixture_write_error, expiry_ax_tree
    case expiry_draft_read, expiry_draft_bytes, expiry_warning
    case first_dock_quit, first_outcome, keep_editing, reauthenticate
    case review, restore, restored_disk, second_dock_quit, exit, disk, relaunch, reopened
    case reopened_dock_quit, reopened_exit, receipt
    case first_command_quit, second_command_quit, reopened_command_quit
    case first_quit_timeout, first_draft_not_preserved, first_quit_unclassified
}

private enum Dock401PID: String {
    case original = "ORIGINAL_PID", reopened = "REOPENED_PID"
}

private enum Dock401Disk: String {
    case absent, exact, other

    init(_ bytes: Data?, expected: Data) {
        switch bytes {
        case nil: self = .absent
        case expected: self = .exact
        default: self = .other
        }
    }
}

private enum Dock401Quit: String {
    case warning, exited, timeout
}

private enum Dock401Outcome: String {
    case already_on_disk, saved_during_quit, held_restored

    static func classify(before: Dock401Disk, after: Dock401Disk, quit: Dock401Quit) -> Self? {
        switch (before, after, quit) {
        case (.absent, .absent, .warning): .held_restored
        case (.exact, .exact, .exited): .already_on_disk
        case (.absent, .exact, .exited): .saved_during_quit
        default: nil
        }
    }
}

extension MacOSE2E {
    @MainActor
    private static func runDockQuit401(_ app: URL, scenarioPath: String, commandQ: Bool = false) async throws {
        do {
            try await verifyDockQuit401(app, scenarioPath: scenarioPath, commandQ: commandQ)
        } catch {
            let action = commandQ ? "Command-Q" : "Dock Quit"
            throw E2EFailure("The \(action) 401 scenario did not complete.")
        }
    }

    @MainActor
    private static func verifyDockQuit401(_ app: URL, scenarioPath: String, commandQ: Bool) async throws {
        func stage(_ stage: Dock401Stage) {
            FileHandle.standardError.write(Data("POSTROOM_DOCK401_STAGE=\(stage.rawValue)\n".utf8))
        }
        let denied = E2EFailure("Could not verify the isolated Dock Quit scenario.")
        let env = ProcessInfo.processInfo.environment
        func required(_ key: String) throws -> String {
            guard let value = env[key], !value.isEmpty else { throw denied }
            return value
        }

        stage(.setup)
        #if !arch(arm64)
        throw denied
        #endif
        guard env["GITHUB_ACTIONS"] == "true", env["RUNNER_ENVIRONMENT"] == "github-hosted",
              env["RUNNER_OS"] == "macOS", env["RUNNER_ARCH"] == "ARM64",
              let base = URL(string: try required("MM_TEST_URL")), base.scheme == "http", base.host == "127.0.0.1",
              let port = base.port.flatMap(UInt16.init(exactly:)), port >= 1024,
              base.path.isEmpty || base.path == "/", base.user == nil, base.password == nil,
              base.query == nil, base.fragment == nil,
              app.isFileURL, let bundle = Bundle(url: app),
              let executable = bundle.executableURL?.resolvingSymlinksInPath() else { throw denied }
        let token = try required("MM_TEST_DOCK401_CONTROL_TOKEN")
        let userID = try required("MM_TEST_DOCK401_USER_ID")
        let digest = try required("MM_TEST_DRAFT_EXIT_EXECUTABLE_SHA256")
        let login = try required("MM_TEST_USER_A")
        let password = try required("MM_TEST_PASSWORD_A")
        let scenario = try JSONDecoder().decode(Scenario.self, from: Data(contentsOf: URL(fileURLWithPath: scenarioPath)))
        guard scenario.serverVersion == "postroom-synthetic-http",
              [token, userID, scenario.channelID].allSatisfy({
                  $0.utf8.count == 26 && $0.utf8.allSatisfy { (48...57).contains($0) || (97...122).contains($0) }
              }),
              digest.range(of: "^[a-f0-9]{64}$", options: .regularExpression) != nil else { throw denied }
        let installation = "http://127.0.0.1:\(port)/"
        let account = draftExitStorageKey("session-account-v2", [installation, userID])
        let draft = ["drafts-v1", draftExitStorageKey("account", [installation, userID]),
                     draftExitStorageKey("draft", [scenario.channelID])]
        let candidate = DraftExitCandidate(executable: executable, sha256: digest)
        guard try candidate.executableDigest(at: executable) == digest else { throw denied }
        let fixture = Dock401Control(port: port, token: token)
        let scenarioName = commandQ ? "command-quit-401" : "dock-quit-401"
        let quitLabel = commandQ ? "Command-Q" : "Dock Quit"
        let retainedText = "Synthetic \(quitLabel) draft " + UUID().uuidString
        let expected = Data(retainedText.utf8)
        let serverLabel = ["Server address"]
        let quitWarning = "Some draft changes could not be saved."

        func foreground(_ running: NSRunningApplication, _ ui: PostroomWindow) throws {
            guard !running.isTerminated,
                  NSWorkspace.shared.frontmostApplication?.processIdentifier == ui.pid else { throw denied }
        }
        func owned(_ element: AXUIElement, _ ui: PostroomWindow) -> Bool {
            var pid: pid_t = 0
            return AXUIElementGetPid(element, &pid) == .success && pid == ui.pid
        }
        func press(_ button: AXUIElement, _ ui: PostroomWindow, _ running: NSRunningApplication) throws {
            try foreground(running, ui)
            guard owned(button, ui), ui.isAction(button) else { throw denied }
            try ui.click(button)
        }
        func exactActions(_ title: String, _ ui: PostroomWindow) -> [AXUIElement] {
            var buttons: [AXUIElement] = []
            _ = ui.find {
                if owned($0, ui), $0.named([title]), ui.isAction($0) { buttons.append($0) }
                return false
            }
            return buttons
        }
        func signIn(_ ui: PostroomWindow, _ running: NSRunningApplication) async throws {
            for (labels, value, secret) in [(serverLabel, installation, false),
                                            (["Username or email"], login, false), (["Password"], password, true)] {
                let field = try await ui.input(labels)
                try foreground(running, ui)
                guard owned(field, ui) else { throw denied }
                try await ui.fill(field, value, secret: secret)
            }
            try press(await ui.action(["Sign in"]), ui, running)
        }
        func isEditor(_ item: AXUIElement, _ ui: PostroomWindow) -> Bool {
            owned(item, ui) && item.isInput
                && (item.attribute(kAXIdentifierAttribute) as String?) == "channel-draft-editor"
        }
        func openChannel(_ ui: PostroomWindow, _ running: NSRunningApplication) async throws -> AXUIElement {
            try press(await ui.roomAction(scenario.channel), ui, running)
            _ = try await ui.wait("the expected fixture history") { $0.displays(scenario.sent) }
            return try await ui.wait("the exact channel draft editor") { isEditor($0, ui) }
        }
        func activeBinding() throws -> DraftExitBinding? {
            guard let data = try readDraftExitFile(["sessions-v2", "index.json"]) else { return nil }
            let index = try JSONDecoder().decode(DraftExitIndex.self, from: data)
            guard index.migrated, index.profiles.count == 1, let active = index.active,
                  index.profiles == [active], index.session_only.isEmpty,
                  active.account == account, active.generation.range(of: "^[a-f0-9]{64}$", options: .regularExpression) != nil else {
                return nil
            }
            return active
        }
        func launch() async throws -> NSRunningApplication {
            let configuration = NSWorkspace.OpenConfiguration()
            configuration.activates = true
            configuration.addsToRecentItems = false
            configuration.createsNewApplicationInstance = true
            return try await NSWorkspace.shared.openApplication(at: app, configuration: configuration)
        }
        func process(_ running: NSRunningApplication) throws -> DraftExitProcess {
            guard running.bundleURL?.resolvingSymlinksInPath().path == app.resolvingSymlinksInPath().path,
                  running.executableURL?.resolvingSymlinksInPath().path == executable.path else { throw denied }
            return try candidate.verify(running)
        }
        func requestQuit(_ verified: DraftExitProcess, _ running: NSRunningApplication,
                         _ ui: PostroomWindow, beforeKey: () throws -> Void = {}) async throws {
            if commandQ {
                try foreground(running, ui)
                guard ui.pid == verified.pid, try process(running).pid == verified.pid else { throw denied }
                try beforeKey()
                try ui.key(12, flags: .maskCommand)
            } else {
                try await DockQuitAX.request(pid: verified.pid, appURL: app, executableSHA256: digest)
            }
        }
        func verifiedPID(_ label: Dock401PID, _ process: DraftExitProcess) {
            FileHandle.standardError.write(Data("POSTROOM_DOCK401_\(label.rawValue)=\(process.pid)\n".utf8))
        }
        func state(_ name: String, seconds: Int = 8) async throws {
            _ = try await until("the exact expiry fixture phase", seconds: seconds, pollMs: 50) {
                let snapshot = try await fixture.state()
                guard snapshot.phase != "failed" else { throw denied }
                return snapshot.phase == name ? true : nil
            }
        }

        stage(.fresh_profile)
        try requireDraftExitSession(bundleID: bundle.bundleIdentifier ?? "")
        guard try draftExitPath([], directory: true) == nil else { throw denied }
        try requireFreshDraftExitProfile()
        try await state("waiting_for_login")

        stage(.launch)
        let running = try await launch()
        stage(.identity)
        let original = try process(running)
        verifiedPID(.original, original)
        let ui = PostroomWindow(pid: original.pid)
        stage(.login)
        try await signIn(ui, running)
        try await state("ready")
        stage(.channel)
        let editor = try await openChannel(ui, running)
        let originalBinding = try requireExactDraftExitSelection(account: account).binding
        guard editor.attribute(kAXValueAttribute) as String? == "", try readDraftExitFile(draft) == nil else { throw denied }

        stage(.arm)
        try await fixture.command(.arm)
        stage(.refresh)
        let toolbarRefresh = exactActions("Refresh", ui)
        guard toolbarRefresh.count <= 1 else { throw denied }
        if let refresh = toolbarRefresh.first {
            try press(refresh, ui, running)
        } else {
            try press(await ui.action(["Workspace menu"]), ui, running)
            _ = try await ui.action(["Refresh conversations"])
            let menuRefresh = exactActions("Refresh conversations", ui)
            guard menuRefresh.count == 1, let refresh = menuRefresh.first else { throw denied }
            try press(refresh, ui, running)
        }
        stage(.held)
        try await state("held")
        stage(.edit)
        try foreground(running, ui)
        guard let current = ui.find({ isEditor($0, ui) }), CFEqual(current, editor),
              editor.attribute(kAXValueAttribute) as String? == "",
              AXUIElementSetAttributeValue(editor, kAXValueAttribute as CFString, retainedText as CFString) == .success,
              editor.attribute(kAXValueAttribute) as String? == retainedText else { throw denied }

        stage(.release)
        try await fixture.command(.release)
        // Preserve the coarse stage for runners that only recognize the original markers.
        stage(.expiry)
        stage(.expiry_fixture)
        var fixtureWaitStage = Dock401Stage.expiry_fixture
        do {
            _ = try await until("the exact expiry fixture phase", seconds: 8, pollMs: 50) { () -> Bool? in
                let snapshot: Dock401Control.State
                fixtureWaitStage = .expiry_fixture_io
                do {
                    snapshot = try await fixture.state()
                } catch let failure as Dock401Control.Failure {
                    switch failure {
                    case .status: fixtureWaitStage = .expiry_fixture_status
                    case .framing: fixtureWaitStage = .expiry_fixture_framing
                    case .json: fixtureWaitStage = .expiry_fixture_json
                    case .io: break
                    }
                    throw denied
                }
                switch snapshot.phase {
                case "expired":
                    return true
                case "releasing":
                    fixtureWaitStage = .expiry_fixture_releasing
                    return nil
                case "failed":
                    switch snapshot.expiryFailure {
                    case "stopped": fixtureWaitStage = .expiry_fixture_stopped
                    case "hold_timeout": fixtureWaitStage = .expiry_fixture_hold_timeout
                    case "release_state": fixtureWaitStage = .expiry_fixture_release_state
                    case "client_closed": fixtureWaitStage = .expiry_fixture_client_closed
                    case "write_error": fixtureWaitStage = .expiry_fixture_write_error
                    default: fixtureWaitStage = .expiry_fixture_failed
                    }
                    throw denied
                default:
                    fixtureWaitStage = .expiry_fixture_unexpected
                    return nil
                }
            }
        } catch {
            stage(fixtureWaitStage)
            throw error
        }
        var loginWaitStage = Dock401Stage.expiry_login
        do {
            _ = try await until("the expired session to return to sign in", seconds: 12) {
                loginWaitStage = .expiry_focus
                try foreground(running, ui)
                loginWaitStage = .expiry_ax_tree
                guard let windows: [AXUIElement] = ui.application.attribute(kAXWindowsAttribute),
                      !windows.isEmpty, windows.allSatisfy({ owned($0, ui) }) else { return nil as Bool? }
                loginWaitStage = .expiry_editor
                guard !windows.contains(where: { ui.find({ isEditor($0, ui) }, in: $0) != nil }) else {
                    return nil as Bool?
                }
                loginWaitStage = .expiry_login
                return windows.contains(where: { window in
                    ui.find({ $0.isInput && owned($0, ui) && $0.named(serverLabel) }, in: window) != nil
                }) ? true : nil
            }
        } catch {
            stage(loginWaitStage)
            throw error
        }
        stage(.expiry_draft_read)
        var beforeQuit = Dock401Disk.absent
        if !commandQ {
            beforeQuit = try Dock401Disk(readDraftExitFile(draft), expected: expected)
            stage(.expiry_draft_bytes)
            guard beforeQuit != .other else { throw denied }
        }
        stage(.expiry_warning)
        guard ui.find({ $0.named(["Keep editing"]) && ui.isAction($0) }) == nil else { throw denied }
        if commandQ {
            guard ui.find({ owned($0, ui) && $0.named([quitWarning]) }) == nil else { throw denied }
        }

        stage(commandQ ? .first_command_quit : .first_dock_quit)
        let exitNote = commandQ ? DraftExitNote(process: original) : nil
        guard !commandQ || exitNote != nil else { throw denied }
        try await requestQuit(original, running, ui) {
            beforeQuit = try Dock401Disk(readDraftExitFile(draft), expected: expected)
            FileHandle.standardError.write(Data("POSTROOM_DOCK401_FIRST_BEFORE=\(beforeQuit.rawValue)\n".utf8))
        }
        stage(.first_outcome)
        let firstResult: Dock401Quit
        do {
            firstResult = try await until("the quit warning or process exit", seconds: 15) {
                if running.isTerminated {
                    return !commandQ || exitNote?.observedAt() != nil ? .exited : nil
                }
                guard ui.find({ owned($0, ui) && $0.named([quitWarning]) }) != nil,
                      ui.find({ owned($0, ui) && $0.named(["Keep editing"]) && ui.isAction($0) }) != nil else {
                    return nil
                }
                return .warning
            }
        } catch {
            if !commandQ || Task.isCancelled { throw error }
            firstResult = .timeout
        }
        if commandQ {
            FileHandle.standardError.write(Data("POSTROOM_DOCK401_FIRST_QUIT=\(firstResult.rawValue)\n".utf8))
        }
        let afterQuit = try Dock401Disk(readDraftExitFile(draft), expected: expected)
        if commandQ {
            FileHandle.standardError.write(Data("POSTROOM_DOCK401_FIRST_AFTER=\(afterQuit.rawValue)\n".utf8))
        }
        guard let outcome = Dock401Outcome.classify(before: beforeQuit, after: afterQuit, quit: firstResult) else {
            if commandQ {
                if firstResult == .timeout { stage(.first_quit_timeout) }
                else if firstResult == .exited && afterQuit != .exact { stage(.first_draft_not_preserved) }
                else { stage(.first_quit_unclassified) }
            }
            throw denied
        }
        if outcome == .held_restored {
            stage(.keep_editing)
            _ = try await until("the verified dialog process to regain focus", seconds: 3) {
                NSWorkspace.shared.frontmostApplication?.processIdentifier == ui.pid ? true : nil
            }
            if commandQ {
                let actions = exactActions("Keep editing", ui)
                guard actions.count == 1, let keepEditing = actions.first else { throw denied }
                try press(keepEditing, ui, running)
            } else {
                try press(await ui.action(["Keep editing"]), ui, running)
            }
            _ = try await until("the quit warning to close", seconds: 5) {
                try foreground(running, ui)
                return ui.find({ $0.named([quitWarning]) }) == nil ? true : nil
            }
            guard try process(running).pid == original.pid, try readDraftExitFile(draft) == nil else { throw denied }
            stage(.reauthenticate)
            try await signIn(ui, running)
            try await state("reauthenticated")
            let empty = try await openChannel(ui, running)
            _ = try await until("the renewed remembered account") {
                guard let binding = try activeBinding(), binding != originalBinding else { return nil as Bool? }
                return true
            }
            guard empty.attribute(kAXValueAttribute) as String? == "", try readDraftExitFile(draft) == nil else { throw denied }
            stage(.review)
            try press(await ui.action(["Review retained draft"]), ui, running)
            stage(.restore)
            try press(await ui.action(["Restore to editor"]), ui, running)
            stage(.restored_disk)
            _ = try await until("the restored editor and exact draft file") {
                try foreground(running, ui)
                guard let restored = ui.find({ isEditor($0, ui) }),
                      restored.attribute(kAXValueAttribute) as String? == retainedText,
                      try readDraftExitFile(draft) == expected else { return nil as Bool? }
                return true
            }
            stage(commandQ ? .second_command_quit : .second_dock_quit)
            try await requestQuit(original, running, ui)
        }
        stage(.exit)
        _ = try await until("the verified original process to exit", seconds: 15) {
            running.isTerminated ? true : nil
        }
        stage(.disk)
        guard try readDraftExitFile(draft) == expected else { throw denied }
        stage(.relaunch)
        let restarted = try await launch()
        let renewed = try process(restarted)
        guard renewed.pid != original.pid else { throw denied }
        verifiedPID(.reopened, renewed)
        if outcome != .held_restored {
            stage(.reauthenticate)
            try await signIn(PostroomWindow(pid: renewed.pid), restarted)
            try await state("reauthenticated")
        }
        stage(.reopened)
        let reopenedUI = PostroomWindow(pid: renewed.pid)
        _ = try await openChannel(reopenedUI, restarted)
        _ = try await until("the exact draft in the new process", seconds: 12) {
            try foreground(restarted, reopenedUI)
            guard let binding = try activeBinding(), binding != originalBinding,
                  let reopened = reopenedUI.find({ isEditor($0, reopenedUI) }),
                  reopened.attribute(kAXValueAttribute) as String? == retainedText,
                  try readDraftExitFile(draft) == expected else { return nil as Bool? }
            return true
        }
        try await state("reauthenticated")
        stage(commandQ ? .reopened_command_quit : .reopened_dock_quit)
        try await requestQuit(renewed, restarted, reopenedUI)
        stage(.reopened_exit)
        _ = try await until("the verified reopened process to exit", seconds: 15) {
            restarted.isTerminated ? true : nil
        }
        stage(.receipt)
        var proof: [String: Any] = [
            "scenario": scenarioName, "outcome": outcome.rawValue,
            "oldPID": original.pid, "newPID": renewed.pid, "executableSHA256": original.sha256,
            "quitVetoConfirmed": outcome == .held_restored, "exactFileAfterExit": true,
            "exactEditorAfterRelaunch": true, "oldPIDExited": true, "newPIDExited": true,
        ]
        if commandQ {
            proof["draftBeforeFirstQuit"] = beforeQuit.rawValue
            proof["draftAfterFirstQuit"] = afterQuit.rawValue
            proof["firstQuitResult"] = firstResult.rawValue
            proof["freshLoginInNewPID"] = outcome != .held_restored
        }
        let data = try JSONSerialization.data(withJSONObject: proof, options: [.sortedKeys])
        print(String(decoding: data, as: UTF8.self))
    }
}

private struct Dock401Control: Sendable {
    enum Action: String, Sendable { case arm, release, state }
    enum Failure: Error { case io, status, framing, json }

    struct State: Decodable {
        let phase: String
        let expiryFailure: String?
    }

    let port: UInt16
    let token: String

    func state() async throws -> State {
        try await Task.detached {
            let body = try request(.state)
            guard let state = try? JSONDecoder().decode(State.self, from: body) else { throw Failure.json }
            return state
        }.value
    }

    func command(_ action: Action) async throws {
        _ = try await Task.detached { try request(action) }.value
    }

    private func request(_ action: Action) throws -> Data {
        guard port >= 1024, token.utf8.count == 26,
              token.utf8.allSatisfy({ (48...57).contains($0) || (97...122).contains($0) }) else {
            throw E2EFailure("Invalid Dock Quit fixture input.")
        }
        let failure = Failure.io
        // One HTTP request over a new numeric loopback socket. No URL loading,
        // proxy discovery, redirects, cookies or credential storage.
        let fd = Darwin.socket(AF_INET, SOCK_STREAM, IPPROTO_TCP)
        guard fd >= 0 else { throw failure }
        defer { Darwin.close(fd) }
        var suppressSIGPIPE: Int32 = 1
        guard setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &suppressSIGPIPE, socklen_t(MemoryLayout<Int32>.size)) == 0,
              fcntl(fd, F_SETFL, O_NONBLOCK) == 0 else { throw failure }
        let deadline = DispatchTime.now().uptimeNanoseconds + 3_000_000_000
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
        let method = action == .state ? "GET" : "POST"
        let request = Array(("\(method) /__dock401/\(action.rawValue) HTTP/1.1\r\n"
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
            guard length > 0 else { throw response.isEmpty ? failure : Failure.framing }
            response.append(contentsOf: buffer.prefix(length))
            if let headers = response.range(of: Data("\r\n\r\n".utf8)) {
                guard headers.upperBound <= 4096,
                      let lines = String(data: response[..<headers.lowerBound], encoding: .ascii)?
                        .components(separatedBy: "\r\n"), let line = lines.first else { throw Failure.framing }
                let words = line.split(separator: " ", maxSplits: 2)
                guard words.count == 3, words[0] == "HTTP/1.0" || words[0] == "HTTP/1.1" else {
                    throw Failure.framing
                }
                guard words[1] == (action == .state ? "200" : "204") else { throw Failure.status }
                if action != .state { return Data() }
                let lengths = lines.filter { $0.lowercased().hasPrefix("content-length:") }
                guard lengths.count == 1, let length = Int(lengths[0].dropFirst("content-length:".count)
                    .trimmingCharacters(in: .whitespaces)), (1...512).contains(length) else { throw Failure.framing }
                let body = response[headers.upperBound...]
                if body.count == length { return Data(body) }
                if body.count > length { throw Failure.framing }
            }
        }
        throw Failure.framing
    }
}
