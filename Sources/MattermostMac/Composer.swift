import AppKit
import SwiftUI

struct Composer: View {
    @ObservedObject var workspace: Workspace
    let channel: String
    let root: String?
    @StateObject private var completion = MentionCompletion()
    @State private var focus = 0
    @State private var confirmingDiscard = false
    var key: String { root ?? channel }
    var text: Binding<String> {
        Binding(get: { workspace.drafts[key] ?? "" }, set: { workspace.setDraft($0, key: key) })
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            if workspace.outbox[key] != nil, !workspace.pending.contains(key) {
                HStack {
                    Text("Previous send unconfirmed").foregroundStyle(.secondary)
                    Button("Check Delivery") { send() }
                    Button("Discard Attempt…") { confirmingDiscard = true }
                }.font(.caption)
            }
            ForEach(workspace.attachments[key] ?? []) { item in
                HStack {
                    Label(item.name, systemImage: "doc")
                    Button("Remove") { workspace.removeAttachment(key: key, id: item.id) }
                        .buttonStyle(.link)
                }.font(.caption)
            }
            MentionSuggestions(completion: completion)
            HStack(alignment: .bottom, spacing: 8) {
                Button { pickFile() } label: { Image(systemName: "paperclip") }
                    .buttonStyle(.borderless).accessibilityLabel("Attach file").help("Attach file")
                    .disabled(workspace.pending.contains(key))
                ZStack(alignment: .topLeading) {
                    if text.wrappedValue.isEmpty {
                        Text(root == nil ? "Write a message…" : "Reply in thread…")
                            .foregroundStyle(.tertiary).padding(.top, 5).padding(.leading, 5)
                            .allowsHitTesting(false).accessibilityHidden(true)
                    }
                    MessageEditor(text: text, focusRequest: focus, label: root == nil ? "Channel message" : "Thread reply",
                                  completion: completion, lookup: { [team = workspace.teamID] token in
                                      try await workspace.mentionOptions(for: token, channel: channel, team: team)
                                  }, submit: send) { urls in
                        Task { for url in urls { await workspace.upload(url, channel: channel, key: key) } }
                    }
                }.frame(height: 57)
                Button(action: send) { Image(systemName: "paperplane.fill") }
                    .buttonStyle(.borderedProminent).accessibilityIdentifier(root == nil ? "send-channel" : "send-thread").accessibilityLabel("Send message").help("Send message (Return)")
                    .disabled(workspace.pending.contains(key) || (text.wrappedValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        && (workspace.attachments[key] ?? []).isEmpty))
            }
        }
        .confirmationDialog("Discard the unconfirmed send?", isPresented: $confirmingDiscard) {
            Button("Discard Attempt", role: .destructive) { workspace.discardUnconfirmed(key: key) }
        } message: { Text("A copy may already exist on the server. Your draft will be kept.") }
        .padding(10)
        .background(.background, in: RoundedRectangle(cornerRadius: 10))
        .overlay { RoundedRectangle(cornerRadius: 10).stroke(.quaternary) }
        .padding(12)
        .onDisappear { completion.dismiss() }
        .onChange(of: workspace.teamID) { completion.dismiss() }
        .onReceive(NotificationCenter.default.publisher(for: .composeMessage)) { _ in
            if root != nil || workspace.threadID == nil { focus += 1 }
        }
    }

    private func send() { Task { await workspace.send(channel: channel, root: root) } }
    private func pickFile() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        Task { await workspace.upload(url, channel: channel, key: key) }
    }
}

struct MessageEditor: NSViewRepresentable {
    @Binding var text: String
    let focusRequest: Int
    let label: String
    let completion: MentionCompletion
    let lookup: (MentionToken) async throws -> [MentionOption]
    let submit: () -> Void
    let attach: ([URL]) -> Void
    func makeCoordinator() -> Coordinator { Coordinator(self) }

    final class Editor: NSTextView {
        weak var completion: MentionCompletion?
        var submit: (() -> Void)?
        var attach: (([URL]) -> Void)?

        private func files(_ board: NSPasteboard) -> [URL] {
            board.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL] ?? []
        }
        override func paste(_ sender: Any?) {
            let urls = files(.general)
            if urls.isEmpty { super.paste(sender) } else { attach?(urls) }
        }
        override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
            files(sender.draggingPasteboard).isEmpty ? super.draggingEntered(sender) : .copy
        }
        override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
            let urls = files(sender.draggingPasteboard)
            if urls.isEmpty { return super.performDragOperation(sender) }
            attach?(urls)
            return true
        }
        override func keyDown(with event: NSEvent) {
            if !hasMarkedText(), completion?.handle(event) == true { return }
            if [36, 76].contains(event.keyCode), !hasMarkedText() {
                if event.modifierFlags.intersection([.shift, .option]).isEmpty { submit?() }
                else { insertNewlineIgnoringFieldEditor(self) }
            } else { super.keyDown(with: event) }
        }
    }
    @MainActor
    final class Coordinator: NSObject, NSTextViewDelegate {
        var parent: MessageEditor
        var focus: Int
        init(_ parent: MessageEditor) { self.parent = parent; focus = parent.focusRequest }
        func textDidChange(_ notification: Notification) {
            guard let view = notification.object as? NSTextView else { return }
            parent.text = view.string
            parent.completion.update(view, lookup: parent.lookup)
        }
        func textViewDidChangeSelection(_ notification: Notification) {
            guard let view = notification.object as? NSTextView else { return }
            parent.completion.update(view, lookup: parent.lookup)
        }
        func textDidEndEditing(_ notification: Notification) {
            parent.completion.dismiss()
        }
    }

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSScrollView()
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        let editor = Editor()
        editor.setAccessibilityLabel(label)
        editor.isRichText = false
        editor.registerForDraggedTypes([.fileURL])
        editor.font = NSFont.systemFont(ofSize: NSFont.systemFontSize)
        editor.textColor = .labelColor
        editor.drawsBackground = false
        editor.allowsUndo = true
        editor.isAutomaticQuoteSubstitutionEnabled = false
        editor.isAutomaticDashSubstitutionEnabled = false
        editor.isVerticallyResizable = true
        editor.isHorizontallyResizable = false
        editor.autoresizingMask = [.width]
        editor.textContainer?.widthTracksTextView = true
        editor.textContainerInset = NSSize(width: 0, height: 4)
        editor.delegate = context.coordinator
        scroll.documentView = editor
        return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
        guard let editor = scroll.documentView as? Editor else { return }
        context.coordinator.parent = self
        editor.completion = completion
        editor.submit = submit
        editor.attach = attach
        if editor.string != text { editor.string = text }
        if context.coordinator.focus != focusRequest {
            context.coordinator.focus = focusRequest
            editor.window?.makeFirstResponder(editor)
        }
    }
}
