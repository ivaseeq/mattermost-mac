import AppKit
import ApplicationServices

extension PostroomWindow {
    func reportAttachmentHistoryFailure(channel: String) {
        let stage: String
        if NSWorkspace.shared.frontmostApplication?.processIdentifier == pid,
           let window: AXUIElement = application.attribute(kAXFocusedWindowAttribute),
           window.role == "AXWindow", attachmentOwned(window),
           let selected = try? attachmentUnique(in: window, {
               isRoomAction($0, named: channel) && ($0.attribute(kAXSelectedAttribute) as Bool?) == true
           }), attachmentOwned(selected) {
            stage = "attachment_history_post_unconfirmed"
        } else {
            stage = "attachment_history_channel_unconfirmed"
        }
        FileHandle.standardError.write(Data("POSTROOM_DAILY_STAGE=\(stage)\n".utf8))
    }

    private func attachmentOwned(_ item: AXUIElement) -> Bool {
        var owner: pid_t = 0
        return AXUIElementGetPid(item, &owner) == .success && owner == pid
    }

    private func attachmentElements(in root: AXUIElement, requireCompleteChildren: Bool = false) throws -> [AXUIElement] {
        var pending = [root]
        var result: [AXUIElement] = []
        while let item = pending.popLast() {
            guard result.count < 1500, attachmentOwned(item) else {
                throw E2EFailure("Attachment AX scope could not be verified.")
            }
            result.append(item)
            if requireCompleteChildren {
                var raw: CFTypeRef?
                switch AXUIElementCopyAttributeValue(item, kAXChildrenAttribute as CFString, &raw) {
                case .success:
                    guard let children = raw as? [AXUIElement] else {
                        throw E2EFailure("Go to Folder AX children could not be verified.")
                    }
                    pending.append(contentsOf: children)
                case .attributeUnsupported, .noValue:
                    break
                default:
                    throw E2EFailure("Go to Folder AX children could not be read.")
                }
            } else {
                pending.append(contentsOf: item.children)
            }
        }
        return result
    }

    private func attachmentUnique(in root: AXUIElement, _ match: (AXUIElement) -> Bool) throws -> AXUIElement? {
        let matches = try attachmentElements(in: root).filter(match)
        guard matches.count <= 1 else { throw E2EFailure("Attachment AX target is ambiguous.") }
        return matches.first
    }

    @MainActor
    func sendThreadAttachment(rootID: String, rootText: String, file: URL, reply: String,
                              channelDraft: String, verify: () throws -> Void,
                              armSend: () async throws -> Void) async throws -> UInt64 {
        func stage(_ name: String) {
            FileHandle.standardError.write(Data("POSTROOM_DAILY_STAGE=\(name)\n".utf8))
        }

        func focusedWindow() throws -> AXUIElement {
            try verify()
            guard let window: AXUIElement = application.attribute(kAXFocusedWindowAttribute),
                  attachmentOwned(window) else { throw E2EFailure("Attachment window is unavailable.") }
            return window
        }

        func action(_ label: String, in root: AXUIElement) throws -> AXUIElement? {
            try attachmentUnique(in: root) { $0.named([label]) && isAction($0)
                && ($0.attribute(kAXEnabledAttribute) as Bool?) == true }
        }
        func button(_ label: String, in root: AXUIElement) throws -> AXUIElement? {
            try attachmentUnique(in: root) { $0.role == "AXButton" && $0.named([label]) }
        }
        func openState(_ item: AXUIElement) -> ThreadAttachmentOpenState {
            ThreadAttachmentOpenState(enabled: item.attribute(kAXEnabledAttribute), pressable: isAction(item))
        }

        stage("attachment_root")
        let main = try focusedWindow()
        guard main.role == "AXWindow", let channel = replyFocusChannelEditor(in: main),
              (channel.attribute(kAXValueAttribute) as String?) == "",
              let opener = replyFocusOpener(rootID: rootID, rootText: rootText, in: main) else {
            throw E2EFailure("Expected the seeded channel editor and exact thread opener.")
        }
        try await fill(channel, channelDraft)
        try verify()
        try click(opener)
        _ = try await until("the exact attachment thread", seconds: 8) {
            try verify()
            return dailyThreadPanel(rootText: rootText)
        }
        let editor = try await until("the exact reply editor", seconds: 8) {
            try verify()
            return try attachmentUnique(in: main) {
                $0.isInput && ($0.attribute(kAXIdentifierAttribute) as String?) == "reply-draft-editor"
            }
        }
        try await fill(editor, reply)
        let attach = try await until("Attach file to reply", seconds: 5) {
            try verify()
            return try action("Attach file to reply", in: main)
        }

        stage("attachment_panel_press")
        guard CFEqual(try focusedWindow(), main), let currentAttach = try action("Attach file to reply", in: main),
              CFEqual(currentAttach, attach) else {
            throw E2EFailure("The verified attachment action changed before the chooser press.")
        }
        try click(attach)
        stage("attachment_panel")
        let (panel, initialOpen) = try await until("the native Open panel", seconds: 6) {
            () -> (AXUIElement, AXUIElement)? in
            let window = try focusedWindow()
            let candidates = CFEqual(window, main)
                ? try attachmentElements(in: main).filter { $0.role == "AXSheet" }
                : [window]
            guard candidates.count <= 1 else { throw E2EFailure("File panel ownership is ambiguous.") }
            guard let pane = candidates.first, pane.role == "AXSheet" ||
                (pane.attribute(kAXModalAttribute) as Bool?) == true,
                  let open = try button("Open", in: pane), let cancel = try button("Cancel", in: pane),
                  isAction(cancel), (cancel.attribute(kAXEnabledAttribute) as Bool?) == true else { return nil }
            return (pane, open)
        }
        if openState(initialOpen) == .disabled { stage("attachment_panel_open_disabled") }
        func requirePanelFocus() throws {
            let window = try focusedWindow()
            guard attachmentOwned(panel), panel.role == "AXSheet" ||
                (panel.attribute(kAXModalAttribute) as Bool?) == true else {
                throw E2EFailure("The verified file panel is unavailable.")
            }
            if CFEqual(window, panel) { return }
            if panel.role == "AXSheet", CFEqual(window, main),
               try attachmentElements(in: main).contains(where: { CFEqual($0, panel) }) {
                return
            }
            if try attachmentElements(in: panel).contains(where: { CFEqual($0, window) }) { return }
            throw E2EFailure("The verified file panel lost focus.")
        }
        stage("attachment_directory")
        try requirePanelFocus()
        guard let currentOpen = try button("Open", in: panel), CFEqual(currentOpen, initialOpen),
              let cancel = try button("Cancel", in: panel), isAction(cancel),
              (cancel.attribute(kAXEnabledAttribute) as Bool?) == true else {
            throw E2EFailure("The verified file panel controls changed before folder navigation.")
        }
        let priorElements = try attachmentElements(in: panel, requireCompleteChildren: true)
        let priorFocus: AXUIElement? = application.attribute(kAXFocusedUIElementAttribute)
        try requirePanelFocus()
        try key(5, flags: [.maskCommand, .maskShift]) // Go to Folder inside the verified panel.
        func focusedLocation() throws -> (surface: AXUIElement, field: AXUIElement)? {
            try requirePanelFocus()
            guard let focus: AXUIElement = application.attribute(kAXFocusedUIElementAttribute),
                  attachmentOwned(focus), focus.isInput else { return nil }
            let newField = !priorElements.contains(where: { CFEqual($0, focus) })
                && !(priorFocus.map { CFEqual($0, focus) } ?? false)
            let folderLabels = ["Go to Folder", "Go to the folder:"]
            var surfaces: [AXUIElement] = []
            let elements = try attachmentElements(in: panel, requireCompleteChildren: true)
            for candidate in elements where candidate.role == "AXSheet" || candidate.role == "AXWindow" {
                let newSurface = !priorElements.contains { CFEqual($0, candidate) }
                guard newSurface else { continue }
                let inside = try attachmentElements(in: candidate, requireCompleteChildren: true)
                let focusedInputInside = inside.contains { CFEqual($0, focus) }
                let evidence = ThreadAttachmentFolderEvidence(
                    role: candidate.role,
                    modal: (candidate.attribute(kAXModalAttribute) as Bool?) == true,
                    newSurface: newSurface,
                    folderLabel: candidate.named(folderLabels) || inside.contains {
                        $0.role == "AXStaticText" && folderLabels.contains(where: $0.displays)
                    } || (focusedInputInside && focus.named(folderLabels)),
                    newField: newField,
                    focusedInputInside: focusedInputInside,
                    searchField: (focus.attribute(kAXSubroleAttribute) as String?) == "AXSearchField"
                        || focus.named(["Search"])
                )
                if evidence.permitsInput { surfaces.append(candidate) }
            }
            guard surfaces.count <= 1 else { throw E2EFailure("Go to Folder ownership is ambiguous.") }
            return surfaces.first.map { ($0, focus) }
        }
        stage("attachment_directory_field")
        let location = try await until("the file panel location field", seconds: 5) {
            try focusedLocation()
        }
        let directory = file.deletingLastPathComponent().path
        guard let current = try focusedLocation(),
              CFEqual(current.surface, location.surface), CFEqual(current.field, location.field),
              AXUIElementSetAttributeValue(location.field, kAXValueAttribute as CFString, directory as CFString) == .success else {
            throw E2EFailure("Could not verify the exact file location field and value.")
        }
        func exactLocation() throws -> Bool {
            guard let readback = try focusedLocation(),
                  CFEqual(readback.surface, location.surface), CFEqual(readback.field, location.field) else {
                throw E2EFailure("The verified file location field lost focus.")
            }
            return (readback.field.attribute(kAXValueAttribute) as String?) == directory
        }
        _ = try await until("the exact folder in the verified panel", seconds: 5) {
            try exactLocation() ? true : nil
        }
        stage("attachment_directory_confirm")
        guard try exactLocation() else { throw E2EFailure("The verified file location changed.") }
        try key(36)

        stage("attachment_selection")
        let row = try await until("the one private fixture file", seconds: 8) {
            try requirePanelFocus()
            return try attachmentUnique(in: panel) { row in
                row.role == "AXRow" && (row.named([file.lastPathComponent]) ||
                    row.children.contains { $0.named([file.lastPathComponent]) || $0.displays(file.lastPathComponent) })
            }
        }
        try requirePanelFocus()
        guard matchesThreadAttachmentURL(row.attribute(kAXURLAttribute), expected: file) else {
            throw E2EFailure("The file row has no exact canonical fixture URL.")
        }
        guard AXUIElementSetAttributeValue(row, kAXSelectedAttribute as CFString, kCFBooleanTrue) == .success else {
            throw E2EFailure("Native file row could not be selected.")
        }
        func exactSelection() throws -> Bool {
            try requirePanelFocus()
            let selected = try attachmentElements(in: panel).flatMap {
                ($0.attribute(kAXSelectedRowsAttribute) as [AXUIElement]?) ?? []
            }
            return !selected.isEmpty && selected.allSatisfy { attachmentOwned($0) && CFEqual($0, row) }
                && (row.attribute(kAXSelectedAttribute) as Bool?) == true
                && matchesThreadAttachmentURL(row.attribute(kAXURLAttribute), expected: file)
        }
        var reportedDisabledOpen = false
        let open = try await until("Open with the exact selected file", seconds: 5) { () -> AXUIElement? in
            guard try exactSelection(), let open = try button("Open", in: panel) else { return nil }
            let state = openState(open)
            if state == .disabled && !reportedDisabledOpen {
                stage("attachment_open_disabled")
                reportedDisabledOpen = true
            }
            return state == .actionable ? open : nil
        }
        guard try exactSelection(), let current = try button("Open", in: panel), CFEqual(current, open),
              openState(current) == .actionable else {
            throw E2EFailure("The selected fixture file changed before Open.")
        }
        stage("attachment_open_press")
        try click(open)

        stage("attachment_send")
        func currentSend() throws -> AXUIElement? {
            guard CFEqual(try focusedWindow(), main), dailyThreadPanel(rootText: rootText) != nil,
                  (editor.attribute(kAXValueAttribute) as String?) == reply,
                  try attachmentUnique(in: main, { $0.displays(file.lastPathComponent) }) != nil else {
                return nil as AXUIElement?
            }
            return try action("Send reply", in: main)
        }
        let send = try await until("the selected reply attachment and enabled Send reply", seconds: 20) {
            try currentSend()
        }
        try verify()
        stage("attachment_arm")
        try await armSend()
        try verify()
        guard let current = try currentSend(), CFEqual(current, send) else {
            throw E2EFailure("The exact Send reply action changed after the server arm.")
        }
        let pressStartedNs = threadAttachmentClockNs()
        guard pressStartedNs > 0 else { throw E2EFailure("The attachment clock is unavailable.") }
        guard AXUIElementPerformAction(send, kAXPressAction as CFString) == .success else {
            throw E2EFailure("The window rejected the verified Send reply press.")
        }
        _ = try await until("the explicit attachment reply", seconds: 15) {
            try verify()
            return try attachmentUnique(in: main) { $0.displays(reply) && !$0.isInput }
        }
        stage("attachment_channel_draft")
        guard let close = try action("Close thread", in: main) else {
            throw E2EFailure("The exact thread cannot be closed.")
        }
        try verify()
        try click(close)
        _ = try await until("the original channel draft after closing the thread", seconds: 8) {
            try verify()
            return replyFocusChannelEditor(in: main).flatMap {
                ($0.attribute(kAXValueAttribute) as String?) == channelDraft ? true : nil
            }
        }
        return pressStartedNs
    }
}
