#if MMAC_BENCHMARK
import AppKit
import MattermostSwift
import QuartzCore
import SwiftUI

/// Standalone instrumented binary. Releases use the ordinary application entry point.
@main @MainActor
enum WindowBenchmark {
    static func main() {
        let app = NSApplication.shared
        let delegate = BenchmarkDelegate()
        app.delegate = delegate
        app.setActivationPolicy(.regular)
        withExtendedLifetime(delegate) { app.run() }
    }
}

@MainActor
private final class BenchmarkDelegate: NSObject, NSApplicationDelegate {
    var window: NSWindow?
    var workspace: Workspace?

    func applicationDidFinishLaunching(_ notification: Notification) {
        Task {
            do { try await run(); exit(0) }
            catch { print("Benchmark failed: \(error.localizedDescription)"); exit(1) }
        }
    }

    private func run() async throws {
        let env = ProcessInfo.processInfo.environment
        guard let url = URL(string: env["MM_TEST_URL"] ?? ""), url.scheme == "http", url.host == "127.0.0.1",
              let token = env["MM_TEST_TOKEN_A"] else { throw ClientError("Load the local fixture first.") }
        let transport = ServerTransport.session()
        let client = try MattermostClient(serverURL: url, token: token, urlSession: transport)
        let user = try await client.currentUser()
        guard user.username == "linden" else { throw ClientError("Expected the seeded synthetic account.") }
        let cache = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: cache) }
        let model = Workspace(account: Account(server: url, userID: user.id, username: user.username),
                              client: client, transport: transport, token: token, storageRoot: cache)
        workspace = model
        defer { model.stop() }
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1100, height: 760),
                              styleMask: [.titled, .resizable, .closable], backing: .buffered, defer: false)
        self.window = window
        window.title = "Mattermost Mac · synthetic benchmark"
        window.contentView = NSHostingView(rootView: WorkspaceView(workspace: model, signOut: {}))
        window.center()
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        await model.start()
        let rooms = model.rooms.filter { $0.name.hasPrefix("profile-") }.sorted { $0.name < $1.name }
        guard rooms.count == 100 else { throw ClientError("Expected the 100-channel benchmark fixture.") }

        var timings = [Double]()
        let workingSet = Array(rooms.prefix(12))
        for room in workingSet { await model.select(room.id) }
        for _ in 0..<3 {
            for room in workingSet {
                let start = CACurrentMediaTime()
                let request = Task { await model.select(room.id) }
                while !visible(channel: room.id) {
                    if CACurrentMediaTime() - start > 5 { throw ClientError("Timed out presenting a channel.") }
                    try await Task.sleep(for: .milliseconds(2))
                }
                timings.append((CACurrentMediaTime() - start) * 1000)
                await request.value
            }
        }

        guard let table = historyTable(), let scroll = table.enclosingScrollView else {
            throw ClientError("Could not find the native message list.")
        }
        let scrolling = FrameSampler(scroll: scroll)
        let intervals = await scrolling.measure()
        let before = cpuSeconds()
        let start = CACurrentMediaTime()
        try await Task.sleep(for: .seconds(12))
        let idle = (cpuSeconds() - before) * 100 / (CACurrentMediaTime() - start)
        let firstMemory = footprint()
        for room in workingSet { await model.select(room.id) }
        try await Task.sleep(for: .seconds(2))
        let result: [String: Any] = [
            "os": ProcessInfo.processInfo.operatingSystemVersionString,
            "channels": rooms.count, "seeded_posts": 50000, "working_set": workingSet.count,
            "warm_switch_samples": timings.count, "warm_switch_p95_ms": p95(timings),
            "frame_intervals": intervals.count, "scroll_frame_p95_ms": p95(intervals),
            "idle_cpu_percent": idle, "physical_footprint_mib": firstMemory,
            "after_repeat_footprint_mib": footprint()
        ]
        let data = try JSONSerialization.data(withJSONObject: result, options: [.prettyPrinted, .sortedKeys])
        print(String(decoding: data, as: UTF8.self))
    }

    private func historyTable() -> NSTableView? {
        func find(_ view: NSView) -> NSTableView? {
            if let table = view as? NSTableView, table.accessibilityLabel() == "Message history" { return table }
            for child in view.subviews { if let found = find(child) { return found } }
            return nil
        }
        return window?.contentView.flatMap(find)
    }

    private func visible(channel: String) -> Bool {
        guard let table = historyTable(), let scroll = table.enclosingScrollView else { return false }
        let index = table.rows(in: scroll.contentView.bounds).location
        guard index < table.numberOfRows,
              let cell = table.view(atColumn: 0, row: index, makeIfNecessary: false) as? NSHostingView<MessageRow>
        else { return false }
        return cell.rootView.message.channel == channel
    }

    private func p95(_ values: [Double]) -> Double {
        let sorted = values.sorted()
        return sorted[Int(ceil(0.95 * Double(sorted.count))) - 1]
    }

    private func cpuSeconds() -> Double {
        var usage = rusage()
        getrusage(RUSAGE_SELF, &usage)
        return Double(usage.ru_utime.tv_sec + usage.ru_stime.tv_sec)
            + Double(usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) / 1_000_000
    }

    private func footprint() -> Double {
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout.size(ofValue: info) / MemoryLayout<integer_t>.stride)
        let status = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
            }
        }
        precondition(status == KERN_SUCCESS)
        return Double(info.phys_footprint) / 1_048_576
    }
}

@MainActor
private final class FrameSampler: NSObject {
    let scroll: NSScrollView
    var link: CADisplayLink?
    var continuation: CheckedContinuation<[Double], Never>?
    var previous: CFTimeInterval?
    var intervals = [Double]()
    var direction: CGFloat = -1

    init(scroll: NSScrollView) { self.scroll = scroll }

    func measure() async -> [Double] {
        await withCheckedContinuation { completion in
            continuation = completion
            let link = scroll.displayLink(target: self, selector: #selector(tick))
            link.preferredFrameRateRange = .init(minimum: 60, maximum: 60, preferred: 60)
            self.link = link
            link.add(to: .main, forMode: .common)
        }
    }

    @objc func tick(_ link: CADisplayLink) {
        if let previous { intervals.append((link.timestamp - previous) * 1000) }
        previous = link.timestamp
        if intervals.count >= 240 {
            link.invalidate()
            continuation?.resume(returning: intervals)
            continuation = nil
            return
        }
        let clip = scroll.contentView
        let ceiling = max(0, (scroll.documentView?.bounds.height ?? 0) - clip.bounds.height)
        let y = min(ceiling, max(0, clip.bounds.minY + direction * 32))
        if y <= 0 { direction = 1 } else if y >= ceiling { direction = -1 }
        clip.scroll(to: .init(x: 0, y: y))
        scroll.reflectScrolledClipView(clip)
    }
}
#endif
