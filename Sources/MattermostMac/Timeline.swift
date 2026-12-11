import AppKit
import SwiftUI

enum MessageAction {
    case thread, edit, delete, react, download(String), copyLink
}

struct MessageRow: View {
    let message: Message
    let author: String
    let own: Bool
    let action: (MessageAction) -> Void
    private var markdown: AttributedString {
        (try? AttributedString(markdown: message.body,
                              options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(message.body)
    }

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Text(String(author.prefix(1)).uppercased())
                .font(.system(size: 14, weight: .semibold))
                .frame(width: 32, height: 32)
                .background(.tint.opacity(0.13), in: RoundedRectangle(cornerRadius: 8))
                .foregroundStyle(.tint).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 7) {
                    Text(author).fontWeight(.semibold)
                    Text(message.date.formatted(date: .abbreviated, time: .shortened)).font(.caption).foregroundStyle(.secondary)
                    if message.edited { Text("edited").font(.caption).foregroundStyle(.secondary) }
                    Spacer()
                    Menu {
                        Button("Open Thread") { action(.thread) }
                        Button("React…") { action(.react) }
                        Button("Copy Link") { action(.copyLink) }
                        if own {
                            Divider()
                            Button("Edit Message…") { action(.edit) }
                            Button("Delete Message…", role: .destructive) { action(.delete) }
                        }
                    } label: { Image(systemName: "ellipsis") }
                    .menuStyle(.borderlessButton).fixedSize().accessibilityLabel("Message actions")
                }
                if !message.body.isEmpty {
                    Text(markdown).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                ForEach(Array(message.files.enumerated()), id: \.element) { index, file in
                    Button { action(.download(file)) } label: {
                        Label("Download attachment\(message.files.count > 1 ? " \(index + 1)" : "")", systemImage: "arrow.down.doc")
                    }.buttonStyle(.link)
                }
                if !message.reactions.isEmpty {
                    Button { action(.react) } label: {
                        Text(message.reactions.keys.sorted().map { ":\($0): \(message.reactions[$0] ?? 0)" }.joined(separator: "  "))
                    }.buttonStyle(.link).font(.caption)
                }
                if message.replies > 0 || !message.root.isEmpty {
                    Button(message.root.isEmpty ? "\(message.replies) replies" : "View thread") { action(.thread) }
                        .buttonStyle(.link).font(.caption)
                }
            }
        }
        .padding(.horizontal, 16).padding(.vertical, 7)
        .accessibilityElement(children: .contain)
    }
}

struct Timeline: NSViewRepresentable {
    let channel: String
    let rows: [Message]
    let names: [String: String]
    let currentUser: String
    let highlighted: String?
    let action: (Message, MessageAction) -> Void
    let onBottom: (Bool) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSScrollView()
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        let table = NSTableView()
        let column = NSTableColumn(identifier: .init("conversation"))
        column.resizingMask = .autoresizingMask
        table.addTableColumn(column)
        table.headerView = nil
        table.columnAutoresizingStyle = .uniformColumnAutoresizingStyle
        table.style = .plain
        table.intercellSpacing = .zero
        table.usesAutomaticRowHeights = true
        table.rowHeight = 64
        table.setAccessibilityLabel("Message history")
        table.dataSource = context.coordinator
        table.delegate = context.coordinator
        scroll.documentView = table
        context.coordinator.attach(table, scroll)
        return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) { context.coordinator.update(self) }

    @MainActor
    final class Coordinator: NSObject, NSTableViewDataSource, NSTableViewDelegate {
        var input: Timeline
        weak var table: NSTableView?
        weak var scroll: NSScrollView?
        private var installed = false
        private var lastBottom: Bool?
        private var pendingLayout = 0

        init(_ input: Timeline) { self.input = input }
        func attach(_ table: NSTableView, _ scroll: NSScrollView) {
            self.table = table
            self.scroll = scroll
            scroll.contentView.postsBoundsChangedNotifications = true
            NotificationCenter.default.addObserver(self, selector: #selector(scrolled),
                name: NSView.boundsDidChangeNotification, object: scroll.contentView)
        }
        func numberOfRows(in tableView: NSTableView) -> Int { input.rows.count }

        func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
            guard input.rows.indices.contains(row) else { return nil }
            let message = input.rows[row]
            let author = input.names[message.user] ?? String(message.user.prefix(8))
            let view = MessageRow(message: message, author: author, own: input.currentUser == message.user) { [weak self] in
                self?.input.action(message, $0)
            }
            let identifier = NSUserInterfaceItemIdentifier("message")
            if let host = tableView.makeView(withIdentifier: identifier, owner: self) as? NSHostingView<MessageRow> {
                host.rootView = view
                return host
            }
            let host = NSHostingView(rootView: view)
            host.identifier = identifier
            return host
        }

        private var isAtBottom: Bool {
            guard let table, let scroll else { return false }
            return table.bounds.maxY - scroll.contentView.bounds.maxY < 20
        }

        @objc func scrolled() {
            guard installed, pendingLayout == 0 else { return }
            let bottom = isAtBottom
            guard lastBottom != bottom else { return }
            lastBottom = bottom
            DispatchQueue.main.async { [weak self] in
                if self?.lastBottom == bottom { self?.input.onBottom(bottom) }
            }
        }

        func update(_ value: Timeline) {
            guard let table, let scroll else { return }
            let replacing = !installed || input.channel != value.channel
            let jump = input.highlighted != value.highlighted || replacing
            let changed = replacing || input.rows != value.rows || input.names != value.names
            guard changed || jump else { input = value; return }
            let wasBottom = isAtBottom
            let top = table.rows(in: scroll.contentView.bounds).location
            let anchor = input.rows.indices.contains(top) ? input.rows[top].id : nil
            let offset = anchor == nil ? 0 : scroll.contentView.bounds.minY - table.rect(ofRow: top).minY
            input = value
            installed = true
            pendingLayout += 1
            if changed { table.reloadData() }
            table.layoutSubtreeIfNeeded()
            if let id = value.highlighted, jump, let index = value.rows.firstIndex(where: { $0.id == id }) {
                table.scrollRowToVisible(index)
                table.selectRowIndexes(IndexSet(integer: index), byExtendingSelection: false)
            } else if (replacing || wasBottom), !value.rows.isEmpty {
                table.scrollRowToVisible(value.rows.count - 1)
            } else if let anchor, let index = value.rows.firstIndex(where: { $0.id == anchor }) {
                scroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, table.rect(ofRow: index).minY + offset)))
                scroll.reflectScrolledClipView(scroll.contentView)
            }
            pendingLayout -= 1
            if replacing { lastBottom = nil }
            scrolled()
        }
    }
}
