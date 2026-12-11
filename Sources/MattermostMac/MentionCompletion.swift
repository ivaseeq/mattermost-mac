import AppKit
import MattermostSwift
import SwiftUI

struct MentionToken: Equatable {
    let marker: Character
    let query: String
    let range: NSRange

    init?(in text: String, selection: NSRange) {
        guard selection.length == 0, let cursor = Range(selection, in: text)?.lowerBound else { return nil }
        var start = cursor
        while start > text.startIndex, Self.isName(text[text.index(before: start)]) {
            text.formIndex(before: &start)
        }
        guard start > text.startIndex else { return nil }
        let trigger = text.index(before: start)
        let marker = text[trigger]
        guard marker == "@" || marker == "~" else { return nil }
        if trigger > text.startIndex {
            let previous = text[text.index(before: trigger)]
            guard previous.isWhitespace || "([{“‘\"'".contains(previous) else { return nil }
        }
        var end = cursor
        while end < text.endIndex, Self.isName(text[end]) { text.formIndex(after: &end) }
        // A terminal period following the caret usually ends a sentence.
        while end > cursor, text[text.index(before: end)] == "." { text.formIndex(before: &end) }
        self.marker = marker
        query = String(text[start..<cursor])
        range = NSRange(trigger..<end, in: text)
    }

    private static func isName(_ character: Character) -> Bool {
        character.isLetter || character.isNumber || character == "-" || character == "_" || character == "."
    }
}

struct MentionOption: Identifiable, Equatable {
    let value: String
    let detail: String
    var id: String { value }
}

extension Workspace {
    func mentionOptions(for token: MentionToken, channel: String, team: String) async throws -> [MentionOption] {
        if token.marker == "@" {
            let matches = try await client.autocompleteUsers(name: token.query, teamID: team, channelID: channel, limit: 8)
            var seen = Set<String>()
            return (matches.inChannel + matches.users + matches.outOfChannel).filter { seen.insert($0.id).inserted }
                .prefix(8).map { user in
                    let detail = [user.firstName, user.lastName].compactMap { $0 }.joined(separator: " ")
                        .trimmingCharacters(in: .whitespaces)
                    return MentionOption(value: "@" + user.username, detail: detail.isEmpty ? user.nickname ?? "" : detail)
                }
        }
        let local = rooms.filter {
            $0.team == team && $0.type == "O" && (token.query.isEmpty ||
                $0.name.localizedCaseInsensitiveContains(token.query) || $0.title.localizedCaseInsensitiveContains(token.query))
        }.sorted { $0.title.localizedStandardCompare($1.title) == .orderedAscending }
        var options = local.map { MentionOption(value: "~" + $0.name, detail: $0.title) }
        if !token.query.isEmpty, options.count < 8 {
            let more = try? await client.searchTeamChannels(teamID: team, term: token.query)
            var seen = Set(options.map(\.value))
            for room in more ?? [] where room.teamId == team && room.type == "O" && !room.isDeleted {
                if seen.insert("~" + room.name).inserted {
                    options.append(MentionOption(value: "~" + room.name, detail: room.displayName))
                }
            }
        }
        return Array(options.prefix(8))
    }
}

@MainActor
final class MentionCompletion: ObservableObject {
    @Published private(set) var options: [MentionOption] = []
    @Published private(set) var selected = 0
    private var token: MentionToken?
    private var request: Task<Void, Never>?
    private weak var editor: NSTextView?

    func update(_ editor: NSTextView, lookup: @escaping (MentionToken) async throws -> [MentionOption]) {
        guard !editor.hasMarkedText(), editor.window?.firstResponder === editor,
              let next = MentionToken(in: editor.string, selection: editor.selectedRange()) else {
            dismiss()
            return
        }
        guard next != token || self.editor !== editor else { return }
        dismiss()
        self.editor = editor
        token = next
        request = Task { [weak self] in
            do {
                try await Task.sleep(for: .milliseconds(120))
                let result = try await lookup(next)
                try Task.checkCancellation()
                guard let self, self.token == next else { return }
                self.options = result
            } catch { /* Suggestions are optional; the typed draft stays editable. */ }
        }
    }

    func dismiss() {
        request?.cancel()
        request = nil
        token = nil
        editor = nil
        if !options.isEmpty { options = [] }
        if selected != 0 { selected = 0 }
    }

    func choose(_ option: MentionOption) {
        guard let editor, !editor.hasMarkedText(), let token,
              token == MentionToken(in: editor.string, selection: editor.selectedRange()),
              options.contains(option) else { dismiss(); return }
        let source = editor.string as NSString
        var range = token.range
        var replacement = option.value
        let end = NSMaxRange(range)
        if end == source.length || source.character(at: end) == 32 {
            if end < source.length { range.length += 1 }
            replacement += " "
        }
        dismiss()
        editor.window?.makeFirstResponder(editor)
        editor.insertText(replacement, replacementRange: range)
    }

    func handle(_ event: NSEvent) -> Bool {
        guard event.modifierFlags.intersection([.command, .control, .option, .shift]).isEmpty, token != nil else { return false }
        if event.keyCode == 53 { dismiss(); return true }
        guard !options.isEmpty else { return false }
        switch event.keyCode {
        case 125: selected = min(selected + 1, options.count - 1)
        case 126: selected = max(selected - 1, 0)
        case 36, 48, 76: choose(options[selected])
        default: return false
        }
        return true
    }
}

struct MentionSuggestions: View {
    @ObservedObject var completion: MentionCompletion

    var body: some View {
        if !completion.options.isEmpty {
            ScrollViewReader { scroll in
                ScrollView {
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(completion.options.enumerated()), id: \.element.id) { index, option in
                            Button { completion.choose(option) } label: {
                                HStack {
                                    Text(option.value).lineLimit(1)
                                    if !option.detail.isEmpty {
                                        Text(option.detail).foregroundStyle(.secondary).lineLimit(1)
                                    }
                                    Spacer(minLength: 0)
                                }
                                .padding(.horizontal, 6).frame(height: 25).contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .background(completion.selected == index ? Color.accentColor.opacity(0.18) : .clear)
                            .accessibilityAddTraits(completion.selected == index ? .isSelected : [])
                            .id(option.id)
                        }
                    }
                }
                .frame(height: CGFloat(min(4, completion.options.count)) * 25)
                .onChange(of: completion.selected) { _, index in
                    if completion.options.indices.contains(index) { scroll.scrollTo(completion.options[index].id) }
                }
            }
            .accessibilityElement(children: .contain).accessibilityLabel("Mention suggestions")
        }
    }
}
