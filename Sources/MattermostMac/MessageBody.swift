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

struct MessageBody: View {
    let bodyText: String
    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            ForEach(Array(MessageBlock.parse(bodyText).enumerated()), id: \.offset) { _, block in
                if block.code {
                    Text(verbatim: block.text).font(.system(.body, design: .monospaced))
                        .textSelection(.enabled).padding(8).frame(maxWidth: .infinity, alignment: .leading)
                        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 5))
                } else {
                    let formatted = (try? AttributedString(markdown: block.text,
                        options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(block.text)
                    Text(formatted).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                }
            }
        }.frame(maxWidth: .infinity, alignment: .leading)
    }
}
