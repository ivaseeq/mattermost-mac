import Darwin
import Foundation

@main
struct TestThreadAttachmentSelection {
    static func main() throws {
        func allowsFolderInput(role: String = "AXSheet", modal: Bool = false,
                               newSurface: Bool = true, folderLabel: Bool = true,
                               newField: Bool = true, inside: Bool = true, search: Bool = false) -> Bool {
            ThreadAttachmentFolderEvidence(
                role: role, modal: modal, newSurface: newSurface, folderLabel: folderLabel,
                newField: newField, focusedInputInside: inside, searchField: search
            ).permitsInput
        }
        precondition(!allowsFolderInput(newSurface: false, newField: false, search: true))
        precondition(!allowsFolderInput(role: "AXWindow"))
        precondition(!allowsFolderInput(role: "AXGroup", modal: true))
        precondition(!allowsFolderInput(folderLabel: false))
        precondition(!allowsFolderInput(newField: false))
        precondition(!allowsFolderInput(inside: false))
        precondition(!allowsFolderInput(search: true))
        precondition(allowsFolderInput())
        precondition(allowsFolderInput(role: "AXWindow", modal: true))

        precondition(ThreadAttachmentOpenState(enabled: false, pressable: false) == .disabled)
        precondition(ThreadAttachmentOpenState(enabled: false, pressable: true) == .disabled)
        precondition(ThreadAttachmentOpenState(enabled: true, pressable: false) == .unavailable)
        precondition(ThreadAttachmentOpenState(enabled: nil, pressable: true) == .unavailable)
        precondition(ThreadAttachmentOpenState(enabled: true, pressable: true) == .actionable)
        let files = FileManager.default
        let scratch = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("postroom-fixture-" + UUID().uuidString)
        try files.createDirectory(at: scratch, withIntermediateDirectories: false)
        defer { try? files.removeItem(at: scratch) }
        let posixDirectory = scratch.path.withCString { realpath($0, nil) }!
        defer { free(posixDirectory) }
        let root = String(cString: posixDirectory)
        let input = URL(fileURLWithPath: root, isDirectory: true).appendingPathComponent("reply.txt")
        try Data("synthetic".utf8).write(to: input, options: .withoutOverwriting)
        guard let expected = verifiedThreadAttachmentFile(input.path, scratch: root) else {
            fatalError("The live Python-style POSIX path must be accepted.")
        }
        precondition(matchesThreadAttachmentURL(expected, expected: expected))
        precondition(matchesThreadAttachmentURL(input, expected: expected))
        precondition(!matchesThreadAttachmentURL(nil, expected: expected), "Missing AXURL must stop Open.")
        let otherDirectory = input.deletingLastPathComponent().appendingPathComponent("other", isDirectory: true)
        try files.createDirectory(at: otherDirectory, withIntermediateDirectories: false)
        let other = otherDirectory.appendingPathComponent(input.lastPathComponent)
        try Data("synthetic".utf8).write(to: other, options: .withoutOverwriting)
        precondition(!matchesThreadAttachmentURL(other, expected: expected), "The same filename cannot authorize Open.")
        precondition(verifiedThreadAttachmentFile(other.path, scratch: root) == nil)
        precondition(verifiedThreadAttachmentFile(otherDirectory.path, scratch: root) == nil)
        let link = input.deletingLastPathComponent().appendingPathComponent("alias.txt")
        try files.createSymbolicLink(at: link, withDestinationURL: input)
        precondition(verifiedThreadAttachmentFile(link.path, scratch: root) == nil)
        precondition(!matchesThreadAttachmentURL(link, expected: expected))
        precondition(!matchesThreadAttachmentURL(URL(string: "https://fixture.invalid/reply.txt"), expected: expected))
        try files.removeItem(at: input)
        precondition(verifiedThreadAttachmentFile(input.path, scratch: root) == nil)
        precondition(!matchesThreadAttachmentURL(expected, expected: expected))
    }
}
