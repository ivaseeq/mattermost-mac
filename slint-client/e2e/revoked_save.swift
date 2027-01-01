import AppKit
import ApplicationServices
import Foundation

func revokedSaveStage(_ name: String) {
    FileHandle.standardError.write(Data("POSTROOM_DAILY_STAGE=\(name)\n".utf8))
}

@MainActor
extension PostroomWindow {
    private func saveOwned(_ element: AXUIElement) -> Bool {
        var owner: pid_t = 0
        return AXUIElementGetPid(element, &owner) == .success && owner == pid
    }

    private func saveTree(_ root: AXUIElement) throws -> [AXUIElement] {
        var pending = [root]
        var result: [AXUIElement] = []
        while let item = pending.popLast() {
            guard result.count < 1500, saveOwned(item) else {
                throw E2EFailure("Save AX scope could not be verified.")
            }
            result.append(item)
            pending.append(contentsOf: item.children)
        }
        return result
    }

    private func saveUnique(_ root: AXUIElement, matching: (AXUIElement) -> Bool) throws -> AXUIElement? {
        let matches = try saveTree(root).filter(matching)
        guard matches.count <= 1 else { throw E2EFailure("Save AX target is ambiguous.") }
        return matches.first
    }

    private func saveFocusedWindow(_ verify: () throws -> Void) throws -> AXUIElement {
        try verify()
        guard let window: AXUIElement = application.attribute(kAXFocusedWindowAttribute), saveOwned(window) else {
            throw E2EFailure("Save window ownership could not be verified.")
        }
        return window
    }

    private func nativeSave(
        filename: String, in main: AXUIElement, paths: RevokedSavePaths, verify: () throws -> Void,
        beforeSave: () async throws -> Void
    ) async throws {
        let label = "Save attachment \(filename)"
        let opener = try await until("the exact attachment Save action", seconds: 8) {
            guard CFEqual(try saveFocusedWindow(verify), main) else {
                throw E2EFailure("The attachment window lost focus.")
            }
            return try saveUnique(main) { $0.named([label]) && isAction($0) }
        }
        try verify()
        try click(opener)
        let panel = try await until("the owned native Save panel", seconds: 6) {
            let focused = try saveFocusedWindow(verify)
            let candidates = CFEqual(focused, main)
                ? try saveTree(main).filter { $0.role == "AXSheet" }
                : [focused]
            guard candidates.count <= 1 else { throw E2EFailure("Save panel is ambiguous.") }
            guard let pane = candidates.first,
                  pane.role == "AXSheet" || (pane.attribute(kAXModalAttribute) as Bool?) == true,
                  try saveUnique(pane, matching: { $0.role == "AXButton" && $0.named(["Save"]) && isAction($0) }) != nil,
                  try saveUnique(pane, matching: { $0.role == "AXButton" && $0.named(["Cancel"]) && isAction($0) }) != nil
            else { return nil as AXUIElement? }
            return pane
        }

        func requirePanel() throws {
            let focused = try saveFocusedWindow(verify)
            if CFEqual(focused, panel) { return }
            if panel.role == "AXSheet", CFEqual(focused, main),
               try saveTree(main).contains(where: { CFEqual($0, panel) }) { return }
            if try saveTree(panel).contains(where: { CFEqual($0, focused) }) { return }
            throw E2EFailure("The verified Save panel lost focus.")
        }

        try requirePanel()
        if let expand = try saveUnique(panel, matching: {
            $0.role == "AXDisclosureTriangle" && $0.named(["Show Details"]) && isAction($0)
        }) {
            try click(expand)
        }
        try requirePanel()
        try key(5, flags: [.maskCommand, .maskShift])
        let location = try await until("the owned Save location field", seconds: 5) {
            try requirePanel()
            return try saveUnique(panel) { $0.isInput && isFocused($0)
                && ($0.role == "AXComboBox" || $0.named(["Go to Folder"]) || $0.named(["Go to the folder:"])) }
        }
        let directoryPath = paths.directoryPath
        try requirePanel()
        guard isFocused(location),
              AXUIElementSetAttributeValue(location, kAXValueAttribute as CFString, directoryPath as CFString) == .success,
              (location.attribute(kAXValueAttribute) as String?) == directoryPath else {
            throw E2EFailure("The Save folder could not be entered exactly.")
        }
        try requirePanel()
        guard isFocused(location) else { throw E2EFailure("The Save location field lost focus.") }
        try key(36)

        func exactSave() throws -> AXUIElement? {
            try requirePanel()
            let name = try saveUnique(panel) {
                $0.role == "AXTextField" && ($0.attribute(kAXValueAttribute) as String?) == filename
            }
            let marker = try saveUnique(panel) { item in
                item.role == "AXRow"
                    && paths.matchesWitness(item.attribute(kAXURLAttribute))
            }
            guard name != nil, marker != nil,
                  !FileManager.default.fileExists(atPath: paths.directory.appendingPathComponent(filename).path)
            else { return nil }
            return try saveUnique(panel) {
                $0.role == "AXButton" && $0.named(["Save"]) && isAction($0)
                    && ($0.attribute(kAXEnabledAttribute) as Bool?) == true
            }
        }

        let save = try await until("the exact scratch folder and Save name", seconds: 8, exactSave)
        try await beforeSave()
        guard let confirmed = try exactSave(), CFEqual(confirmed, save) else {
            throw E2EFailure("The verified Save destination changed before acceptance.")
        }
        try requirePanel()
        try click(confirmed)
        _ = try await until("the verified Save panel closed", seconds: 6) {
            guard CFEqual(try saveFocusedWindow(verify), main) else { return nil as Bool? }
            return try saveTree(main).contains(where: { CFEqual($0, panel) }) ? nil : true
        }
    }

    func exerciseRevokedSave(
        scenario: Scenario, root: String, runnerScratch: String, searchNames: [String], verify: () throws -> Void
    ) async throws {
        guard let paths = RevokedSavePaths.verified(root: root, runnerScratch: runnerScratch)
        else { throw E2EFailure("The scratch Save directory could not be verified.") }
        let directory = paths.directory
        let main = try saveFocusedWindow(verify)
        guard main.role == "AXWindow", !(try saveTree(main)).contains(where: { $0.role == "AXSheet" })
        else { throw E2EFailure("Expected the unblocked Postroom window.") }

        revokedSaveStage("revoked_save_private_panel")
        try await nativeSave(filename: "revoked.txt", in: main, paths: paths, verify: verify) {
            revokedSaveStage("revoked_save_middle")
            try Data("open\n".utf8).write(to: paths.root.appendingPathComponent("save-open"), options: .withoutOverwriting)
            _ = try await until("the exact fixture reconnect and access refusal", seconds: 25) {
                try verify()
                return (try? Data(contentsOf: paths.root.appendingPathComponent("save-denied"))) == Data("denied\n".utf8)
                    ? true : nil
            }
            revokedSaveStage("revoked_save_accept_stale")
        }
        guard !FileManager.default.fileExists(atPath: directory.appendingPathComponent("revoked.txt").path) else {
            throw E2EFailure("The stale Save published a file.")
        }

        revokedSaveStage("revoked_save_neighbor_open")
        guard CFEqual(try saveFocusedWindow(verify), main),
              let search = try saveUnique(main, matching: { $0.isInput && $0.named(searchNames) })
        else { throw E2EFailure("Channel search is unavailable after Save.") }
        try await focus(search)
        try verify()
        guard CFEqual(try saveFocusedWindow(verify), main), isFocused(search),
              AXUIElementSetAttributeValue(search, kAXValueAttribute as CFString, "" as CFString) == .success
        else { throw E2EFailure("Could not clear the exact channel search.") }

        let neighbor = try await until("the neighbor after private access was revoked", seconds: 12) {
            guard CFEqual(try saveFocusedWindow(verify), main),
                  (search.attribute(kAXValueAttribute) as String?) == "" else {
                throw E2EFailure("Channel search changed during the access check.")
            }
            let tree = try saveTree(main)
            guard !tree.contains(where: { isRoomAction($0, named: scenario.channel)
                || $0.displays("The launch checklist is in this channel. Can you take the smoke tests?")
                || $0.named(["Save attachment revoked.txt"]) }) else { return nil as AXUIElement? }
            return try saveUnique(main) { isRoomAction($0, named: scenario.alternate) }
        }
        try verify()
        try click(neighbor)
        _ = try await until("the exact neighboring attachment post", seconds: 10) {
            guard CFEqual(try saveFocusedWindow(verify), main) else {
                throw E2EFailure("The neighbor window lost focus.")
            }
            return try saveUnique(main) { $0.displays("Synthetic neighbor attachment") }
        }
        revokedSaveStage("revoked_save_neighbor_panel")
        try await nativeSave(filename: "neighbor.txt", in: main, paths: paths, verify: verify) { }
        revokedSaveStage("revoked_save_neighbor_file")
        _ = try await until("neighbor download at the scratch destination", seconds: 12) {
            try verify()
            return FileManager.default.fileExists(atPath: directory.appendingPathComponent("neighbor.txt").path)
                ? true : nil
        }
    }
}
