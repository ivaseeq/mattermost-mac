import Darwin
import Foundation

private func revokedSaveRealPath(_ path: String) -> String? {
    guard path.hasPrefix("/"), !path.utf8.contains(0),
          let resolved = path.withCString({ realpath($0, nil) }) else { return nil }
    defer { free(resolved) }
    return String(validatingUTF8: resolved)
}

private func revokedSavePathInfo(_ path: String) -> stat? {
    var info = stat()
    guard revokedSaveRealPath(path) == path,
          path.withCString({ lstat($0, &info) }) == 0 else { return nil }
    return info
}

struct RevokedSavePaths {
    let root: URL
    let directory: URL
    let directoryPath: String
    private let witnessPath: String

    private static func isPrivateDirectory(_ path: String) -> Bool {
        guard let info = revokedSavePathInfo(path) else { return false }
        return info.st_mode & S_IFMT == S_IFDIR && info.st_uid == getuid() && info.st_mode & 0o7777 == 0o700
    }

    private static func isWitness(_ path: String) -> Bool {
        guard let info = revokedSavePathInfo(path) else { return false }
        return info.st_mode & S_IFMT == S_IFREG && info.st_uid == getuid() && info.st_nlink == 1
    }

    static func verified(root: String, runnerScratch: String) -> Self? {
        let directoryPath = root + "/output"
        let witnessPath = directoryPath + "/fixture-directory-witness.txt"
        let witness = URL(fileURLWithPath: witnessPath, isDirectory: false)
        guard let scratch = revokedSavePathInfo(runnerScratch), scratch.st_mode & S_IFMT == S_IFDIR,
              (root as NSString).deletingLastPathComponent == runnerScratch,
              (root as NSString).lastPathComponent.hasPrefix("postroom-revoked-save-"),
              isPrivateDirectory(root), isPrivateDirectory(directoryPath), isWitness(witnessPath),
              (try? Data(contentsOf: witness)) == Data("Synthetic scratch witness\n".utf8)
        else { return nil }
        return Self(root: URL(fileURLWithPath: root, isDirectory: true),
                    directory: URL(fileURLWithPath: directoryPath, isDirectory: true),
                    directoryPath: directoryPath, witnessPath: witnessPath)
    }

    func matchesWitness(_ observed: URL?) -> Bool {
        guard let observed, observed.isFileURL, observed.host == nil || observed.host == "",
              observed.user == nil, observed.password == nil, observed.port == nil,
              observed.query == nil, observed.fragment == nil else { return false }
        let foundationPath = URL(fileURLWithPath: witnessPath, isDirectory: false)
            .standardizedFileURL.resolvingSymlinksInPath().path
        // Foundation may omit /private. Accept only its spelling or the
        // original POSIX spelling, never an arbitrary alias to the witness.
        return (observed.path == witnessPath || observed.path == foundationPath)
            && Self.isPrivateDirectory((directoryPath as NSString).deletingLastPathComponent)
            && Self.isPrivateDirectory(directoryPath)
            && Self.isWitness(witnessPath)
            && revokedSaveRealPath(observed.path) == witnessPath
    }
}
