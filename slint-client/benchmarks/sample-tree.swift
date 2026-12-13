import Darwin
import Foundation

struct SamplingError: Error, CustomStringConvertible {
    let description: String
    init(_ description: String) { self.description = description }
}

struct ProcessReading: Encodable {
    let pid: pid_t
    let parent_pid: pid_t
    let start_abstime: UInt64
    let user_ticks: UInt64
    let system_ticks: UInt64
    let footprint_bytes: UInt64
}

struct Snapshot: Encodable {
    let begin_ns: UInt64
    let end_ns: UInt64
    let processes: [ProcessReading]
}

struct Capture: Encodable {
    let sampler = "macos-rusage-v2"
    let root_pid: pid_t
    let settle_ms: UInt64
    let interval_ms: UInt64
    let host: [String: String]
    let timebase: [String: UInt32]
    var snapshots: [Snapshot] = []
    // A failed capture still preserves each complete snapshot on stdout.
    var error: String?
}

func command(_ path: String, _ arguments: [String]) throws -> String {
    let task = Process()
    let pipe = Pipe()
    task.executableURL = URL(fileURLWithPath: path)
    task.arguments = arguments
    task.standardOutput = pipe
    try task.run()
    let bytes = pipe.fileHandleForReading.readDataToEndOfFile()
    task.waitUntilExit()
    guard task.terminationStatus == 0 else { throw SamplingError("\(path) failed") }
    return String(decoding: bytes, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
}

func tree(root: pid_t) throws -> [pid_t: pid_t] {
    let listing = try command("/bin/ps", ["-axo", "pid=,ppid="])
    var parents: [pid_t: pid_t] = [:]
    var children: [pid_t: [pid_t]] = [:]
    for line in listing.split(separator: "\n") {
        let pair = line.split(whereSeparator: \.isWhitespace)
        guard pair.count == 2, let pid = pid_t(pair[0]), let parent = pid_t(pair[1]) else {
            throw SamplingError("Could not parse process listing")
        }
        children[parent, default: []].append(pid)
        parents[pid] = parent
    }
    guard let rootParent = parents[root] else { throw SamplingError("Root PID \(root) exited") }
    var result = [root: rootParent]
    var pending = [root]
    while let pid = pending.popLast() {
        for child in children[pid] ?? [] where result[child] == nil {
            result[child] = pid
            pending.append(child)
        }
    }
    guard result[getpid()] == nil else { throw SamplingError("Sampler is inside the target tree") }
    return result
}

func read(_ pid: pid_t, parent: pid_t) throws -> ProcessReading {
    var usage = rusage_info_v2()
    let result = withUnsafeMutablePointer(to: &usage) { pointer in
        pointer.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) {
            proc_pid_rusage(pid, RUSAGE_INFO_V2, $0)
        }
    }
    guard result == 0, usage.ri_proc_start_abstime > 0, usage.ri_proc_exit_abstime == 0 else {
        throw SamplingError("Could not read rusage for PID \(pid)")
    }
    return ProcessReading(pid: pid, parent_pid: parent, start_abstime: usage.ri_proc_start_abstime,
                          user_ticks: usage.ri_user_time, system_ticks: usage.ri_system_time,
                          footprint_bytes: usage.ri_phys_footprint)
}

func snapshot(root: pid_t) throws -> Snapshot {
    let before = try tree(root: root)
    let begin = DispatchTime.now().uptimeNanoseconds
    let readings = try before.sorted { $0.key < $1.key }.map { try read($0.key, parent: $0.value) }
    let end = DispatchTime.now().uptimeNanoseconds
    guard before == (try tree(root: root)) else {
        throw SamplingError("Process membership changed during snapshot")
    }
    return Snapshot(begin_ns: begin, end_ns: end, processes: readings)
}

func run() throws -> Bool {
    let args = CommandLine.arguments
    guard args.count == 5, let root = pid_t(args[1]), root > 1,
          let count = Int(args[2]), (2...100_000).contains(count),
          let interval = UInt64(args[3]), (1...3_600_000).contains(interval),
          let settle = UInt64(args[4]), settle <= 3_600_000 else {
        throw SamplingError("Usage: sample-tree ROOT_PID SAMPLE_COUNT INTERVAL_MS SETTLE_MS")
    }
    #if arch(arm64)
    let architecture = "arm64"
    #else
    let architecture = "x86_64"
    #endif
    let host = [
        "model": try command("/usr/sbin/sysctl", ["-n", "hw.model"]),
        "memory_bytes": try command("/usr/sbin/sysctl", ["-n", "hw.memsize"]),
        "os_build": try command("/usr/bin/sw_vers", ["-buildVersion"]),
        "sampler_arch": architecture,
    ]
    var timebase = mach_timebase_info_data_t()
    guard mach_timebase_info(&timebase) == KERN_SUCCESS, timebase.numer > 0, timebase.denom > 0 else {
        throw SamplingError("Could not read Mach timebase")
    }
    var capture = Capture(root_pid: root, settle_ms: settle, interval_ms: interval, host: host,
                          timebase: ["numer": timebase.numer, "denom": timebase.denom])
    do {
        let rootIdentity = try read(root, parent: 0).start_abstime
        Thread.sleep(forTimeInterval: Double(settle) / 1000)
        let start = DispatchTime.now().uptimeNanoseconds
        for index in 0..<count {
            let deadline = start + UInt64(index) * interval * 1_000_000
            let now = DispatchTime.now().uptimeNanoseconds
            if now < deadline {
                Thread.sleep(forTimeInterval: Double(deadline - now) / 1_000_000_000)
            }
            let reading = try snapshot(root: root)
            guard reading.processes.first(where: { $0.pid == root })?.start_abstime == rootIdentity else {
                throw SamplingError("Root PID \(root) was replaced")
            }
            capture.snapshots.append(reading)
        }
    } catch {
        capture.error = String(describing: error)
        fputs("\(error)\n", stderr)
    }
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.sortedKeys]
    print(String(decoding: try encoder.encode(capture), as: UTF8.self))
    return capture.error == nil
}

do {
    exit(try run() ? 0 : 1)
} catch {
    fputs("\(error)\n", stderr)
    exit(1)
}
