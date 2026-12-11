// Run with the main process ID of a macOS application.
import Darwin
import Foundation

struct MeasurementError: LocalizedError {
    let errorDescription: String?
    init(_ message: String) { errorDescription = message }
}

func processTree(root: pid_t) throws -> [pid_t] {
    let list = Process()
    let output = Pipe()
    list.executableURL = URL(fileURLWithPath: "/bin/ps")
    list.arguments = ["-axo", "pid=,ppid="]
    list.standardOutput = output
    try list.run()
    let data = output.fileHandleForReading.readDataToEndOfFile()
    list.waitUntilExit()
    guard list.terminationStatus == 0 else { throw MeasurementError("Could not list child processes.") }
    var children: [pid_t: [pid_t]] = [:]
    for line in String(decoding: data, as: UTF8.self).split(separator: "\n") {
        let pair = line.split(whereSeparator: \.isWhitespace)
        if pair.count == 2, let pid = pid_t(pair[0]), let parent = pid_t(pair[1]) {
            children[parent, default: []].append(pid)
        }
    }
    var tree = [root]
    var index = 0
    while index < tree.count {
        tree.append(contentsOf: children[tree[index]] ?? [])
        index += 1
    }
    return tree
}

func footprint(_ pid: pid_t) throws -> UInt64 {
    var usage = rusage_info_v2()
    let result = withUnsafeMutablePointer(to: &usage) { ptr in
        ptr.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) {
            proc_pid_rusage(pid, RUSAGE_INFO_V2, $0)
        }
    }
    guard result == 0 else { throw MeasurementError("Could not sample PID \(pid). Repeat with a live process tree.") }
    return usage.ri_phys_footprint
}

do {
    guard CommandLine.arguments.count == 2, let root = pid_t(CommandLine.arguments[1]), root > 1 else {
        throw MeasurementError("Usage: swift scripts/sample-app-footprint.swift MAIN_PROCESS_ID")
    }
    print("sample,processes,physical_footprint_mib")
    for sample in 1...3 {
        if sample > 1 { Thread.sleep(forTimeInterval: 5) }
        let tree = try processTree(root: root)
        let bytes = try tree.reduce(UInt64(0)) { try $0 + footprint($1) }
        print(String(format: "%d,%d,%.2f", sample, tree.count, Double(bytes) / 1_048_576))
    }
} catch {
    FileHandle.standardError.write(Data((error.localizedDescription + "\n").utf8))
    exit(1)
}
