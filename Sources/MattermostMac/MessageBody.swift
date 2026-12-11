import SwiftUI

struct MessageBlock: Equatable {
    let text: String
    let code: Bool

    static func parse(_ source: String) -> [Self] {
        var result: [Self] = []
        var lines: [Substring] = []
        var fence: String?
        func flush() {
            if !lines.isEmpty {
                result.append(Self(text: lines.joined(separator: "\n"), code: fence != nil))
                lines.removeAll(keepingCapacity: true)
            }
        }
        for line in source.split(separator: "\n", omittingEmptySubsequences: false) {
            let stripped = line.drop(while: { $0 == " " })
            if let delimiter = fence {
                if stripped.trimmingCharacters(in: .whitespaces) == delimiter {
                    flush()
                    fence = nil
                    continue
                }
            } else if let char = stripped.first, char == "`" || char == "~" {
                let marker = stripped.prefix(while: { $0 == char })
                if marker.count >= 3 {
                    flush()
                    fence = String(marker)
                    continue
                }
            }
            lines.append(line)
        }
        flush()
        return result
    }
}

struct FormattedBlock: Sendable {
    let text: AttributedString
    let code: Bool
}

actor MessageFormatter {
    private final class Entry {
        let blocks: [FormattedBlock]
        init(_ blocks: [FormattedBlock]) { self.blocks = blocks }
    }
    private let cache = NSCache<NSString, Entry>()
    init() {
        cache.totalCostLimit = 4 * 1_048_576
        cache.countLimit = 384
    }

    func format(_ body: String) -> [FormattedBlock] {
        if let hit = cache.object(forKey: body as NSString) { return hit.blocks }
        let blocks = MessageBlock.parse(body).map { block in
            let text = block.code ? AttributedString(block.text) :
                (try? AttributedString(markdown: block.text, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)))
                    ?? AttributedString(block.text)
            return FormattedBlock(text: text, code: block.code)
        }
        cache.setObject(Entry(blocks), forKey: body as NSString, cost: body.utf8.count * 3)
        return blocks
    }
}

struct MessageBody: View {
    @AppStorage("messageTextSize") private var textSize = 14.0
    let bodyText: String
    let formatter: MessageFormatter?
    @State private var rendered: (source: String, blocks: [FormattedBlock])?

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            if let rendered, rendered.source == bodyText {
                ForEach(Array(rendered.blocks.enumerated()), id: \.offset) { _, block in
                    if block.code {
                        Text(block.text).font(.system(size: textSize - 1, design: .monospaced))
                            .textSelection(.enabled).padding(8).frame(maxWidth: .infinity, alignment: .leading)
                            .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 5))
                    } else {
                        Text(block.text).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                    }
                }
            } else {
                Text(verbatim: bodyText).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
            }
        }
        .font(.system(size: textSize))
        .frame(maxWidth: .infinity, alignment: .leading)
        .task(id: bodyText) {
            guard bodyText.contains(where: { "*_`~[]<>".contains($0) }) || bodyText.contains("://"),
                  let blocks = await formatter?.format(bodyText), !Task.isCancelled else { return }
            rendered = (bodyText, blocks)
        }
    }
}
