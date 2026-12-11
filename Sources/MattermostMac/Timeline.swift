import AppKit
import SwiftUI

enum MessageAction {
    case thread, edit, delete, react, pin, save(Bool), download(String), copyLink, markUnread
}

struct MessageRow: View {
    let message: Message
    let author: String
    let width: CGFloat
    let saved: Bool?
    let own: Bool
    let previews: AttachmentPreviews?
    let formatter: MessageFormatter?
    let action: (MessageAction) -> Void
    private var authorColor: Color {
        let palette: [Color] = [.teal, .indigo, .purple, .orange, .cyan, .pink]
        let index = author.utf8.reduce(0) { ($0 * 31 + Int($1)) % palette.count }
        return palette[index]
    }

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Text(String(author.prefix(1)).uppercased())
                .font(.system(size: 14, weight: .semibold))
                .frame(width: 32, height: 32)
                .background(authorColor.opacity(0.16), in: RoundedRectangle(cornerRadius: 8))
                .foregroundStyle(authorColor).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 7) {
                    Text(author).fontWeight(.semibold).lineLimit(1).layoutPriority(1)
                    Text(message.date.formatted(date: width < 430 ? .omitted : .abbreviated, time: .shortened))
                        .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                        .help(message.date.formatted())
                    if message.pinned == true { Image(systemName: "pin.fill").font(.caption).accessibilityLabel("Pinned in channel") }
                    if saved == true { Image(systemName: "bookmark.fill").font(.caption).accessibilityLabel("Saved for later") }
                    if message.edited { Text("edited").font(.caption).foregroundStyle(.secondary) }
                    Spacer()
                    if width >= 340 {
                        Button { action(.thread) } label: { Image(systemName: "arrowshape.turn.up.left") }
                            .buttonStyle(.borderless).accessibilityLabel("Reply in thread").help("Reply in thread")
                        Button { action(.react) } label: { Image(systemName: "face.smiling") }
                            .buttonStyle(.borderless).accessibilityLabel("React to message").help("React to message")
                    }
                    Menu {
                        Button("Open Thread") { action(.thread) }
                        Button("React…") { action(.react) }
                        Button(message.pinned == true ? "Unpin from Channel" : "Pin to Channel") { action(.pin) }
                        Button(saved == true ? "Remove from Saved Messages" : "Save for Later") { action(.save(saved != true)) }
                            .disabled(saved == nil)
                        Button("Copy Link") { action(.copyLink) }
                        Button("Mark as Unread") { action(.markUnread) }
                        if own {
                            Divider()
                            Button("Edit Message…") { action(.edit) }
                            Button("Delete Message…", role: .destructive) { action(.delete) }
                        }
                    } label: { Image(systemName: "ellipsis") }
                    .menuStyle(.borderlessButton).fixedSize().accessibilityLabel("Message actions")
                    .accessibilityIdentifier("message-actions-" + message.id)
                }
                if !message.body.isEmpty {
                    MessageBody(bodyText: message.body, formatter: formatter)
                }
                ForEach(message.files, id: \.self) { file in
                    AttachmentButton(id: file, previews: previews) { action(.download(file)) }
                }
                if !message.reactions.isEmpty {
                    Button { action(.react) } label: {
                        Text(message.reactions.keys.sorted().map { "\(QuickReaction.display($0)) \(message.reactions[$0] ?? 0)" }.joined(separator: "  "))
                    }.buttonStyle(.link).font(.caption)
                }
                if message.replies > 0 || !message.root.isEmpty {
                    Button(message.root.isEmpty ? (message.replies == 1 ? "1 reply" : "\(message.replies) replies") : "View thread") { action(.thread) }
                        .buttonStyle(.link).font(.caption)
                }
            }
        }
        .padding(.horizontal, 16).padding(.vertical, 7)
        .frame(width: max(1, width), alignment: .leading)
        .accessibilityElement(children: .contain)
        .accessibilityAction(named: Text("Mark as Unread")) { action(.markUnread) }
    }
}

/// Edge constraints let NSTableView derive row height from the wrapped message at the current column width.
@MainActor
final class MessageTableCell: NSTableCellView {
    let host: NSHostingView<MessageRow>

    init(_ row: MessageRow) {
        host = NSHostingView(rootView: row)
        super.init(frame: .zero)
        host.translatesAutoresizingMaskIntoConstraints = false
        addSubview(host)
        NSLayoutConstraint.activate([
            host.leadingAnchor.constraint(equalTo: leadingAnchor),
            host.trailingAnchor.constraint(equalTo: trailingAnchor),
            host.topAnchor.constraint(equalTo: topAnchor),
            host.bottomAnchor.constraint(equalTo: bottomAnchor)
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }
}

@MainActor
final class ReadingPositions {
    struct Anchor: Codable {
        let messageID: String
        let offset: CGFloat
    }
    var channels: [String: Anchor] = [:]

    func snapshot(_ messages: [Message], channel: String) -> [Message] {
        let limit = 240
        guard messages.count > limit else { return messages }
        if let anchor = channels[channel], let index = messages.firstIndex(where: { $0.id == anchor.messageID }) {
            let start = min(messages.count - limit, max(0, index - limit / 2))
            return Array(messages[start..<(start + limit)])
        }
        return Array(messages.suffix(limit))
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
    var previews: AttachmentPreviews? = nil
    var formatter: MessageFormatter? = nil
    var positions: ReadingPositions? = nil
    var jumpToLatest = 0
    var savedIDs: Set<String>? = nil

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
        private var lastWidth: CGFloat = 0
        private var resizeQueued = false
        private var lastBottom: Bool?
        private var pendingLayout = 0
        private var scrollUpdateQueued = false

        init(_ input: Timeline) { self.input = input }
        func attach(_ table: NSTableView, _ scroll: NSScrollView) {
            self.table = table
            self.scroll = scroll
            scroll.contentView.postsFrameChangedNotifications = true
            NotificationCenter.default.addObserver(self, selector: #selector(resized),
                name: NSView.frameDidChangeNotification, object: scroll.contentView)
            scroll.contentView.postsBoundsChangedNotifications = true
            NotificationCenter.default.addObserver(self, selector: #selector(scrolled),
                name: NSView.boundsDidChangeNotification, object: scroll.contentView)
        }
        @objc private func resized() {
            guard !resizeQueued else { return }
            resizeQueued = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                resizeQueued = false
                guard let table, let width = table.tableColumns.first?.width, abs(width - lastWidth) > 0.5 else { return }
                lastWidth = width
                let anchor = currentAnchor()
                let bottom = isAtBottom
                pendingLayout += 1
                table.reloadData()
                table.layoutSubtreeIfNeeded()
                if bottom, !input.rows.isEmpty { table.scrollRowToVisible(input.rows.count - 1) }
                else if let anchor, let scroll, let row = input.rows.firstIndex(where: { $0.id == anchor.messageID }) {
                    scroll.contentView.scroll(to: .init(x: 0, y: max(0, table.rect(ofRow: row).minY + anchor.offset)))
                    scroll.reflectScrolledClipView(scroll.contentView)
                }
                pendingLayout -= 1
                scrolled()
            }
        }

        func numberOfRows(in tableView: NSTableView) -> Int { input.rows.count }

        func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
            guard input.rows.indices.contains(row) else { return nil }
            let message = input.rows[row]
            let author = input.names[message.user] ?? String(message.user.prefix(8))
            let view = MessageRow(message: message, author: author, width: tableColumn?.width ?? tableView.bounds.width, saved: input.savedIDs?.contains(message.id), own: input.currentUser == message.user,
                                  previews: input.previews, formatter: input.formatter) { [weak self] in
                self?.input.action(message, $0)
            }
            let identifier = NSUserInterfaceItemIdentifier("message")
            if let cell = tableView.makeView(withIdentifier: identifier, owner: self) as? MessageTableCell {
                cell.host.rootView = view
                return cell
            }
            let cell = MessageTableCell(view)
            cell.identifier = identifier
            return cell
        }

        private var isAtBottom: Bool {
            guard let table, let scroll else { return false }
            return table.bounds.maxY - scroll.contentView.bounds.maxY < 20
        }

        @objc func scrolled() {
            guard installed, pendingLayout == 0, !scrollUpdateQueued else { return }
            scrollUpdateQueued = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                scrollUpdateQueued = false
                updateReadingPosition()
            }
        }

        private func updateReadingPosition() {
            guard installed, pendingLayout == 0 else { return }
            let bottom = isAtBottom
            if bottom {
                input.positions?.channels[input.channel] = nil
            } else if let anchor = currentAnchor() {
                input.positions?.channels[input.channel] = anchor
            }
            guard lastBottom != bottom else { return }
            lastBottom = bottom
            DispatchQueue.main.async { [weak self] in
                if self?.lastBottom == bottom { self?.input.onBottom(bottom) }
            }
        }

        private func currentAnchor() -> ReadingPositions.Anchor? {
            guard let table, let scroll else { return nil }
            let top = table.rows(in: scroll.contentView.bounds).location
            guard input.rows.indices.contains(top) else { return nil }
            return .init(messageID: input.rows[top].id,
                         offset: scroll.contentView.bounds.minY - table.rect(ofRow: top).minY)
        }

        private func updateRows(in table: NSTableView, previous: Timeline) {
            let oldByID = Dictionary(uniqueKeysWithValues: previous.rows.map { ($0.id, $0) })
            let newIDs = Set(input.rows.map(\.id))
            let removed = IndexSet(previous.rows.indices.filter { !newIDs.contains(previous.rows[$0].id) })
            let inserted = IndexSet(input.rows.indices.filter { oldByID[input.rows[$0].id] == nil })
            if !removed.isEmpty || !inserted.isEmpty {
                table.beginUpdates()
                table.removeRows(at: removed, withAnimation: [])
                table.insertRows(at: inserted, withAnimation: [])
                table.endUpdates()
            }
            let changed = IndexSet(input.rows.indices.filter { i in
                let row = input.rows[i]
                guard let old = oldByID[row.id] else { return false }
                return old != row || previous.names[row.user] != input.names[row.user]
                    || previous.savedIDs?.contains(row.id) != input.savedIDs?.contains(row.id)
            })
            if !changed.isEmpty {
                table.reloadData(forRowIndexes: changed, columnIndexes: IndexSet(integer: 0))
                table.noteHeightOfRows(withIndexesChanged: changed)
            }
        }

        func update(_ value: Timeline) {
            guard let table, let scroll else { return }
            let previous = input
            let replacing = !installed || input.channel != value.channel
            let jump = input.highlighted != value.highlighted || replacing
            let latest = input.jumpToLatest != value.jumpToLatest
            let changed = replacing || input.rows != value.rows || input.names != value.names || input.savedIDs != value.savedIDs
            guard changed || jump || latest else { input = value; return }
            let wasBottom = isAtBottom
            let anchor = replacing ? value.positions?.channels[value.channel] : currentAnchor()
            input = value
            installed = true
            pendingLayout += 1
            if replacing { table.reloadData() }
            else if changed { updateRows(in: table, previous: previous) }
            table.layoutSubtreeIfNeeded()
            if !latest, let id = value.highlighted, jump, let index = value.rows.firstIndex(where: { $0.id == id }) {
                table.scrollRowToVisible(index)
                table.selectRowIndexes(IndexSet(integer: index), byExtendingSelection: false)
            } else if !latest, (replacing || !wasBottom), let anchor,
                      let index = value.rows.firstIndex(where: { $0.id == anchor.messageID }) {
                scroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, table.rect(ofRow: index).minY + anchor.offset)))
                scroll.reflectScrolledClipView(scroll.contentView)
            } else if (latest || replacing || wasBottom), !value.rows.isEmpty {
                table.scrollRowToVisible(value.rows.count - 1)
            }
            pendingLayout -= 1
            if replacing { lastBottom = nil }
            scrolled()
        }
    }
}
