import Foundation

func matchesThreadAttachmentURL(_ observed: URL?, expected: URL) -> Bool {
    guard let observed, observed.isFileURL, expected.isFileURL,
          observed.host == nil || observed.host == "",
          observed.user == nil, observed.password == nil, observed.port == nil,
          observed.query == nil, observed.fragment == nil else { return false }
    return observed == expected && observed == observed.standardizedFileURL.resolvingSymlinksInPath()
}
