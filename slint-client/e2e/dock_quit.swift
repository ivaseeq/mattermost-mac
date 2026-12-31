import AppKit
import ApplicationServices
import CryptoKit
import Darwin
import SystemConfiguration

enum DockQuitFailure: String, Error {
    case environment, candidate, dock, accessibility, tile, menu, quitItem, press
}

enum DockQuitAX {
    private static let appID = "io.github.ivaseeq.postroom"
    private static let dockID = "com.apple.dock"

    // Call after independently verifying the packaged candidate. Returning
    // confirms AXPress succeeded; the caller must observe the Quit outcome.
    @MainActor
    static func request(pid: pid_t, appURL: URL, executableSHA256: String) async throws {
        try verifyEnvironment()
        let package = appURL.standardizedFileURL.resolvingSymlinksInPath()
        guard appURL.isFileURL, NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else {
            throw DockQuitFailure.candidate
        }
        let launch = try candidateLaunch(pid, package: package, digest: executableSHA256)
        let dockPID = try verifiedDockPID()
        let dock = AXUIElementCreateApplication(dockPID)
        guard AXUIElementSetMessagingTimeout(dock, 0.5) == .success else { throw DockQuitFailure.accessibility }
        let tile = try findTile(in: dock, dockPID: dockPID, package: package)
        try Task.checkCancellation()
        try verifyEnvironment()
        guard try verifiedDockPID() == dockPID,
              NSWorkspace.shared.frontmostApplication?.processIdentifier == pid,
              try candidateLaunch(pid, package: package, digest: executableSHA256) == launch else {
            throw DockQuitFailure.candidate
        }
        guard try shownMenus(of: tile).isEmpty else { throw DockQuitFailure.menu }
        guard try actions(of: tile).contains(kAXShowMenuAction as String),
              AXUIElementPerformAction(tile, kAXShowMenuAction as CFString) == .success else { throw DockQuitFailure.tile }

        let deadline = ContinuousClock.now + .seconds(3)
        repeat {
            try verifyEnvironment()
            try checkForeground(pid: pid, dockPID: dockPID)
            let menus = try shownMenus(of: tile)
            if !menus.isEmpty {
                guard let menu = unique(menus), owns(menu, pid: dockPID),
                      try attribute(menu, kAXRoleAttribute) as? String == kAXMenuRole as String else {
                    throw DockQuitFailure.menu
                }
                let item = try quitItem(in: menu, dockPID: dockPID)
                guard try candidateLaunch(pid, package: package, digest: executableSHA256) == launch,
                      CFEqual(try findTile(in: dock, dockPID: dockPID, package: package), tile),
                      let shown = unique(try shownMenus(of: tile)), CFEqual(shown, menu),
                      CFEqual(try quitItem(in: menu, dockPID: dockPID), item) else {
                    throw DockQuitFailure.quitItem
                }
                try Task.checkCancellation()
                try verifyEnvironment()
                try checkForeground(pid: pid, dockPID: dockPID)
                guard AXUIElementPerformAction(item, kAXPressAction as CFString) == .success else {
                    throw DockQuitFailure.press
                }
                return
            }
            try await Task.sleep(for: .milliseconds(50))
        } while ContinuousClock.now < deadline
        throw DockQuitFailure.menu
    }

    static func unique<T>(_ matches: [T]) -> T? { matches.count == 1 ? matches.first : nil }

    static func matchesTile(role: String?, subrole: String?, url: URL?, package: URL) -> Bool {
        role == kAXDockItemRole as String && subrole == kAXApplicationDockItemSubrole as String
            && url?.isFileURL == true && url?.standardizedFileURL.resolvingSymlinksInPath().path == package.path
    }

    static func isQuit(role: String?, title: String?) -> Bool {
        role == kAXMenuItemRole as String && title == "Quit"
    }

    static func canPressQuit(enabled: Bool?, actions: [String]) -> Bool {
        enabled == true && actions.contains(kAXPressAction as String)
    }

    private static func verifyEnvironment() throws {
        let env = ProcessInfo.processInfo.environment
        var uid: uid_t = 0
        guard env["GITHUB_ACTIONS"] == "true", env["RUNNER_ENVIRONMENT"] == "github-hosted",
              env["RUNNER_OS"] == "macOS", env["RUNNER_ARCH"] == "ARM64",
              let user = SCDynamicStoreCopyConsoleUser(nil, &uid, nil) as String?, user != "loginwindow",
              uid != 0, uid == getuid(), uid == geteuid(), user == NSUserName(),
              env["MM_TEST_DRAFT_EXIT_UID"].flatMap({ uid_t($0) }) == uid,
              let home = env["MM_TEST_DRAFT_EXIT_HOME"], home.hasPrefix("/"),
              home == NSHomeDirectory(), env["HOME"] == home,
              let graphics = CGSessionCopyCurrentDictionary() as? [String: Any],
              (graphics[kCGSessionUserIDKey] as? NSNumber)?.uint32Value == uid,
              graphics[kCGSessionOnConsoleKey] as? Bool == true,
              graphics[kCGSessionLoginDoneKey] as? Bool == true,
              AXIsProcessTrusted() else { throw DockQuitFailure.environment }
        #if !arch(arm64)
        throw DockQuitFailure.environment
        #endif
    }

    @MainActor
    private static func candidateLaunch(_ pid: pid_t, package: URL, digest: String) throws -> Date {
        guard pid > 0, package.pathExtension == "app",
              let bundle = Bundle(url: package), bundle.bundleIdentifier == appID,
              let executable = bundle.executableURL?.resolvingSymlinksInPath(),
              let candidate = unique(NSRunningApplication.runningApplications(withBundleIdentifier: appID)),
              candidate.processIdentifier == pid, !candidate.isTerminated,
              let launch = candidate.launchDate,
              candidate.bundleURL?.resolvingSymlinksInPath().path == package.path else { throw DockQuitFailure.candidate }
        var buffer = [CChar](repeating: 0, count: 4 * Int(MAXPATHLEN))
        let length = buffer.withUnsafeMutableBytes { proc_pidpath(pid, $0.baseAddress, UInt32($0.count)) }
        guard length > 0, buffer.contains(0),
              let path = buffer.withUnsafeBufferPointer({ $0.baseAddress.flatMap(String.init(validatingCString:)) }),
              URL(fileURLWithPath: path).resolvingSymlinksInPath() == executable,
              let contents = try? Data(contentsOf: executable, options: .mappedIfSafe),
              SHA256.hash(data: contents).map({ String(format: "%02x", $0) }).joined() == digest,
              !candidate.isTerminated else { throw DockQuitFailure.candidate }
        return launch
    }

    @MainActor
    private static func verifiedDockPID() throws -> pid_t {
        guard let dock = unique(NSRunningApplication.runningApplications(withBundleIdentifier: dockID)),
              !dock.isTerminated, dock.processIdentifier > 0,
              dock.bundleURL?.resolvingSymlinksInPath().path == "/System/Library/CoreServices/Dock.app" else {
            throw DockQuitFailure.dock
        }
        return dock.processIdentifier
    }

    @MainActor
    private static func checkForeground(pid: pid_t, dockPID: pid_t) throws {
        let foreground = NSWorkspace.shared.frontmostApplication?.processIdentifier
        guard foreground == pid || foreground == dockPID, try verifiedDockPID() == dockPID else {
            throw DockQuitFailure.dock
        }
    }

    private static func findTile(in dock: AXUIElement, dockPID: pid_t, package: URL) throws -> AXUIElement {
        var pending = [dock]
        var matches: [AXUIElement] = []
        let deadline = ContinuousClock.now + .seconds(3)
        for _ in 0..<512 {
            guard ContinuousClock.now < deadline else { throw DockQuitFailure.tile }
            guard let node = pending.popLast() else {
                guard let tile = unique(matches),
                      try attribute(tile, kAXIsApplicationRunningAttribute) as? Bool == true else {
                    throw DockQuitFailure.tile
                }
                return tile
            }
            guard owns(node, pid: dockPID) else { throw DockQuitFailure.dock }
            let role = try attribute(node, kAXRoleAttribute) as? String
            if role == kAXDockItemRole as String {
                if matchesTile(role: role, subrole: try attribute(node, kAXSubroleAttribute) as? String,
                               url: try attribute(node, kAXURLAttribute) as? URL, package: package) {
                    matches.append(node)
                }
            } else if role != kAXMenuRole as String {
                pending.append(contentsOf: try children(of: node))
            }
        }
        throw DockQuitFailure.tile
    }

    private static func quitItem(in menu: AXUIElement, dockPID: pid_t) throws -> AXUIElement {
        let items = try children(of: menu).filter {
            guard owns($0, pid: dockPID) else { throw DockQuitFailure.menu }
            return isQuit(role: try attribute($0, kAXRoleAttribute) as? String,
                          title: try attribute($0, kAXTitleAttribute) as? String)
        }
        guard let item = unique(items),
              let parent = try element(attribute(item, kAXParentAttribute)), CFEqual(parent, menu),
              canPressQuit(enabled: try attribute(item, kAXEnabledAttribute) as? Bool,
                           actions: try actions(of: item)) else {
            throw DockQuitFailure.quitItem
        }
        return item
    }

    private static func owns(_ element: AXUIElement, pid: pid_t) -> Bool {
        var owner: pid_t = 0
        return AXUIElementGetPid(element, &owner) == .success && owner == pid
    }

    private static func attribute(_ element: AXUIElement, _ name: String) throws -> CFTypeRef? {
        var value: CFTypeRef?
        switch AXUIElementCopyAttributeValue(element, name as CFString, &value) {
        case .success: return value
        case .noValue, .attributeUnsupported: return nil
        default: throw DockQuitFailure.accessibility
        }
    }

    private static func element(_ value: CFTypeRef?) throws -> AXUIElement? {
        guard let value else { return nil }
        guard CFGetTypeID(value) == AXUIElementGetTypeID() else { throw DockQuitFailure.accessibility }
        return (value as! AXUIElement)
    }

    private static func children(of node: AXUIElement) throws -> [AXUIElement] {
        guard let value = try attribute(node, kAXChildrenAttribute) else { return [] }
        guard let entries = value as? [CFTypeRef] else { throw DockQuitFailure.accessibility }
        return try entries.compactMap { try element($0) }
    }

    private static func shownMenus(of tile: AXUIElement) throws -> [AXUIElement] {
        guard let value = try attribute(tile, kAXShownMenuUIElementAttribute) else { return [] }
        if let entries = value as? [CFTypeRef] { return try entries.compactMap { try element($0) } }
        return try element(value).map { [$0] } ?? []
    }

    private static func actions(of element: AXUIElement) throws -> [String] {
        var result: CFArray?
        guard AXUIElementCopyActionNames(element, &result) == .success,
              let actions = result as? [String] else { throw DockQuitFailure.accessibility }
        return actions
    }
}
