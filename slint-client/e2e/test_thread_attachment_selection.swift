import Foundation

@main
struct TestThreadAttachmentSelection {
    static func main() {
        let expected = URL(fileURLWithPath: "/tmp/postroom-fixture/reply.txt")
            .standardizedFileURL.resolvingSymlinksInPath()
        let other = expected.deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("somewhere-else").appendingPathComponent(expected.lastPathComponent)
        precondition(matchesThreadAttachmentURL(expected, expected: expected))
        precondition(!matchesThreadAttachmentURL(nil, expected: expected), "Missing AXURL must stop Open.")
        precondition(!matchesThreadAttachmentURL(other, expected: expected), "The same filename cannot authorize Open.")
        precondition(!matchesThreadAttachmentURL(URL(string: "https://fixture.invalid/reply.txt"), expected: expected))
    }
}
