import Darwin
import Foundation

@main
struct TestRevokedSavePaths {
    static func main() throws {
        let files = FileManager.default
        let base = URL(fileURLWithPath: "/private/tmp", isDirectory: true)
            .appendingPathComponent("postroom-save-path-test-" + UUID().uuidString, isDirectory: true)
        try files.createDirectory(at: base, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? files.removeItem(at: base) }
        let scratch = base.path
        let root = scratch + "/postroom-revoked-save-fixture"
        let output = root + "/output"
        for directory in [root, output] {
            try files.createDirectory(atPath: directory, withIntermediateDirectories: false,
                                      attributes: [.posixPermissions: 0o700])
        }
        let name = "fixture-directory-witness.txt"
        let marker = URL(fileURLWithPath: output + "/" + name)
        let payload = Data("Synthetic scratch witness\n".utf8)
        try payload.write(to: marker, options: .withoutOverwriting)

        guard let paths = RevokedSavePaths.verified(root: root, runnerScratch: scratch) else {
            fatalError("A live canonical POSIX scratch directory must be accepted.")
        }
        precondition(paths.directoryPath == output)
        precondition(paths.matchesWitness(marker))
        precondition(paths.matchesWitness(marker.standardizedFileURL.resolvingSymlinksInPath()))
        precondition(!paths.matchesWitness(nil))
        precondition(!paths.matchesWitness(URL(string: "https://fixture.invalid/" + name)))
        precondition(!paths.matchesWitness(URL(string: marker.absoluteString + "?extra=1")))
        let noncanonicalScratch = "/tmp/" + base.lastPathComponent
        precondition(RevokedSavePaths.verified(root: root, runnerScratch: noncanonicalScratch) == nil)
        precondition(RevokedSavePaths.verified(root: noncanonicalScratch + "/postroom-revoked-save-fixture",
                                               runnerScratch: noncanonicalScratch) == nil)
        precondition(RevokedSavePaths.verified(root: root, runnerScratch: "/private/tmp") == nil)

        let other = base.appendingPathComponent(name)
        try payload.write(to: other, options: .withoutOverwriting)
        precondition(!paths.matchesWitness(other), "The same filename elsewhere cannot authorize Save.")
        let markerAlias = base.appendingPathComponent("alias.txt")
        try files.createSymbolicLink(at: markerAlias, withDestinationURL: marker)
        precondition(!paths.matchesWitness(markerAlias))

        let rootAlias = scratch + "/postroom-revoked-save-alias"
        try files.createSymbolicLink(atPath: rootAlias, withDestinationPath: root)
        precondition(RevokedSavePaths.verified(root: rootAlias, runnerScratch: scratch) == nil)

        try files.setAttributes([.posixPermissions: 0o755], ofItemAtPath: output)
        precondition(RevokedSavePaths.verified(root: root, runnerScratch: scratch) == nil)
        precondition(!paths.matchesWitness(marker))
        try files.setAttributes([.posixPermissions: 0o700], ofItemAtPath: output)

        let extraLink = base.appendingPathComponent("hardlink.txt")
        try files.linkItem(at: marker, to: extraLink)
        precondition(RevokedSavePaths.verified(root: root, runnerScratch: scratch) == nil)
        precondition(!paths.matchesWitness(marker))
        try files.removeItem(at: extraLink)

        try files.removeItem(at: marker)
        try files.createSymbolicLink(at: marker, withDestinationURL: other)
        precondition(RevokedSavePaths.verified(root: root, runnerScratch: scratch) == nil)
        precondition(!paths.matchesWitness(marker))
        try files.removeItem(at: marker)
        precondition(!paths.matchesWitness(marker))

        let moved = scratch + "/moved-output"
        try files.moveItem(atPath: output, toPath: moved)
        try payload.write(to: URL(fileURLWithPath: moved + "/" + name), options: .withoutOverwriting)
        try files.createSymbolicLink(atPath: output, withDestinationPath: moved)
        precondition(RevokedSavePaths.verified(root: root, runnerScratch: scratch) == nil)
    }
}
