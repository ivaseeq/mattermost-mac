import Darwin
import Foundation

enum ThreadAttachmentOpenState {
    case disabled, unavailable, actionable

    init(enabled: Bool?, pressable: Bool) {
        if enabled == false {
            self = .disabled
        } else if enabled == true && pressable {
            self = .actionable
        } else {
            self = .unavailable
        }
    }
}

struct ThreadAttachmentFolderEvidence {
    let role: String
    let modal: Bool
    let newSurface: Bool
    let folderLabel: Bool
    let newField: Bool
    let focusedInputInside: Bool
    let searchField: Bool

    var permitsInput: Bool {
        newSurface && (role == "AXSheet" || (role == "AXWindow" && modal))
            && folderLabel && newField && focusedInputInside && !searchField
    }
}

private func attachmentRealPath(_ path: String) -> String? {
    guard let resolved = path.withCString({ realpath($0, nil) }) else { return nil }
    defer { free(resolved) }
    return String(validatingUTF8: resolved)
}

func verifiedThreadAttachmentFile(_ path: String, scratch: String) -> URL? {
    guard path.hasPrefix("/"), scratch.hasPrefix("/"),
          (path as NSString).deletingLastPathComponent == scratch,
          attachmentRealPath(scratch) == scratch, attachmentRealPath(path) == path else { return nil }
    let url = URL(fileURLWithPath: path, isDirectory: false).standardizedFileURL.resolvingSymlinksInPath()
    // Darwin Foundation can strip /private from the POSIX spelling of the same file.
    guard attachmentRealPath(url.path) == path,
          (try? url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true else { return nil }
    return url
}

func matchesThreadAttachmentURL(_ observed: URL?, expected: URL) -> Bool {
    guard let observed, observed.isFileURL, expected.isFileURL,
          observed.host == nil || observed.host == "",
          observed.user == nil, observed.password == nil, observed.port == nil,
          observed.query == nil, observed.fragment == nil,
          let realPath = attachmentRealPath(expected.path),
          (observed.path == expected.path || observed.path == realPath),
          attachmentRealPath(observed.path) == realPath else { return false }
    return observed.standardizedFileURL.resolvingSymlinksInPath() == expected
}
