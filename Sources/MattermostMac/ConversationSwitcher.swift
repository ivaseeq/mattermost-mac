import AppKit
import MattermostSwift
import SwiftUI

struct ConversationSwitcher: View {
    @ObservedObject var workspace: Workspace
    let openRoom: (Room) -> Void
    let openPerson: (MattermostUser) -> Void
    let cancel: () -> Void

    @State private var query = ""
    @State private var selectedID: String?
    @State private var foundPeople: [MattermostUser] = []
    @State private var answeredQuery: String?
    @State private var searchError: String?

    private enum Match: Identifiable {
        case room(Room), person(MattermostUser)

        var id: String {
            switch self {
            case .room(let room): "room-" + room.id
            case .person(let person): "person-" + person.id
            }
        }
    }

    var body: some View {
        let term = query.trimmingCharacters(in: .whitespacesAndNewlines)
        let rooms = workspace.visibleRooms
        let matches = rooms.filter { term.isEmpty || workspace.title($0).localizedCaseInsensitiveContains(term) }
            .sorted { workspace.title($0).localizedStandardCompare(workspace.title($1)) == .orderedAscending }
        let existingPeers = Set(matches.filter { $0.type == "D" }.flatMap { $0.name.components(separatedBy: "__") })
        let people = answeredQuery == term ? foundPeople.filter { !existingPeers.contains($0.id) } : []
        let rows = matches.map(Match.room) + people.map(Match.person)
        let active = rows.first { $0.id == selectedID } ?? rows.first

        SwitcherSearchField(text: Binding(get: { query }, set: { query = $0; selectedID = nil }),
            move: { direction in
                guard !rows.isEmpty else { return }
                let index = rows.firstIndex { $0.id == selectedID } ?? 0
                selectedID = rows[min(max(index + direction, 0), rows.count - 1)].id
            }, submit: {
                if let row = rows.first(where: { $0.id == selectedID }) ?? rows.first { open(row) }
            }, cancel: cancel)
            .frame(height: 26)

        ScrollViewReader { reader in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 2) {
                    ForEach(rows) { row in
                        let selected = row.id == active?.id
                        Button { open(row) } label: {
                            HStack {
                                switch row {
                                case .room(let room): Label(workspace.title(room), systemImage: room.icon)
                                case .person(let user): Label("@" + user.username, systemImage: "person")
                                }
                                Spacer()
                                if selected { Image(systemName: "return").foregroundStyle(.secondary).accessibilityHidden(true) }
                            }
                            .padding(.horizontal, 8).padding(.vertical, 5)
                            .background(selected ? Color.accentColor.opacity(0.18) : .clear, in: RoundedRectangle(cornerRadius: 5))
                            .contentShape(Rectangle())
                        }.buttonStyle(.plain).accessibilityAddTraits(selected ? .isSelected : [])
                        .id(row.id)
                    }
                    if rows.isEmpty {
                        if term.count >= 2 && answeredQuery != term { ProgressView().controlSize(.small) }
                        else if searchError == nil { Text("No matching conversations").foregroundStyle(.secondary) }
                    }
                    if let searchError { Text(searchError).foregroundStyle(.secondary) }
                }
            }.frame(height: 280)
            .onChange(of: active?.id) { _, id in if let id { reader.scrollTo(id) } }
        }
        .task(id: term) {
            foundPeople = []
            answeredQuery = nil
            searchError = nil
            guard term.count >= 2 else { return }
            do {
                try await Task.sleep(for: .milliseconds(200))
                let users = try await workspace.client.searchUsers(term: term)
                try Task.checkCancellation()
                foundPeople = Array(users.prefix(12))
            } catch {
                guard !Task.isCancelled else { return }
                searchError = error.localizedDescription
            }
            answeredQuery = term
        }
    }

    private func open(_ row: Match) {
        switch row {
        case .room(let room): openRoom(room)
        case .person(let user): openPerson(user)
        }
    }
}

/// Route navigation commands through the field editor without interrupting input-method composition.
private struct SwitcherSearchField: NSViewRepresentable {
    @Binding var text: String
    let move: (Int) -> Void
    let submit: () -> Void
    let cancel: () -> Void

    final class Field: NSSearchField {
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            guard let window else { return }
            DispatchQueue.main.async { [weak self, weak window] in
                guard let self, let window, self.window === window else { return }
                window.makeFirstResponder(self)
            }
        }
    }

    @MainActor final class Coordinator: NSObject, NSSearchFieldDelegate {
        var input: SwitcherSearchField
        init(_ input: SwitcherSearchField) { self.input = input }

        func controlTextDidChange(_ notification: Notification) {
            guard let field = notification.object as? NSSearchField else { return }
            input.text = field.stringValue
        }

        func control(_ control: NSControl, textView: NSTextView, doCommandBy command: Selector) -> Bool {
            guard !textView.hasMarkedText() else { return false }
            switch command {
            case #selector(NSResponder.moveUp(_:)): input.move(-1)
            case #selector(NSResponder.moveDown(_:)): input.move(1)
            case #selector(NSResponder.insertNewline(_:)): input.submit()
            case #selector(NSResponder.cancelOperation(_:)): input.cancel()
            default: return false
            }
            return true
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeNSView(context: Context) -> NSSearchField {
        let field = Field()
        field.delegate = context.coordinator
        field.placeholderString = "Filter channels and direct messages"
        field.setAccessibilityLabel("Filter channels and direct messages")
        field.setAccessibilityHelp("Use the arrow keys to select a result, then press Return to open it.")
        return field
    }

    func updateNSView(_ field: NSSearchField, context: Context) {
        context.coordinator.input = self
        if field.stringValue != text { field.stringValue = text }
    }
}
