import Darwin

// Use the same named clock as the Python fixture, with no process-local origin.
func threadAttachmentClockNs() -> UInt64 {
    var stamp = timespec()
    guard clock_gettime(CLOCK_MONOTONIC, &stamp) == 0 else { return 0 }
    return UInt64(stamp.tv_sec) * 1_000_000_000 + UInt64(stamp.tv_nsec)
}
