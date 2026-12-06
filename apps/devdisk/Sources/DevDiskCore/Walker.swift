import Foundation

/// Measures allocated disk space with `getattrlistbulk`, which returns a whole directory's
/// entries and sizes in one system call instead of one `stat` per file.
///
/// This is the only file in devdisk that reads raw memory. The kernel fills a byte buffer
/// with variable-length records; every read below is bounds-checked against the record and
/// the buffer before it happens, and nothing outside this file sees a pointer.
enum Walker {
    struct Measurement: Equatable {
        /// Allocated bytes under the root, hard links counted once, other volumes excluded.
        var total: Int64 = 0
        /// Subtree totals for the watched directories found under the root.
        var watched: [String: Int64] = [:]
        /// Directories that could not be opened (permission), when asked for. Their size is unknown.
        var unreadable: [String] = []
        /// False when the deadline cut the walk short: `total` is then a lower bound.
        var complete = true
        /// Subtree totals of every directory down to `recordDepth` levels below the root whose
        /// walk finished, keyed by path.
        var recorded: [String: Int64] = [:]
    }

    /// Now on a monotonic clock, in nanoseconds.
    static func clock() -> UInt64 { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) }

    /// A deadline `seconds` from now on `clock()`.
    static func deadline(in seconds: TimeInterval) -> UInt64 { clock() + UInt64(max(0, seconds) * 1e9) }

    /// Sizes `root` and, in the same pass, any `watch` directories nested inside it.
    static func measure(_ root: String, watch: Set<String> = [], recordUnreadable: Bool = false,
                        recordDepth: Int = -1, deadline: UInt64? = nil) -> Measurement {
        _ = noDownloads
        var info = stat()
        guard lstat(root, &info) == 0 else { return Measurement() }
        guard info.st_mode & S_IFMT == S_IFDIR else {
            return Measurement(total: Int64(info.st_blocks) * 512)
        }
        let fd = open(root, O_RDONLY | O_DIRECTORY | O_NOFOLLOW)
        guard fd >= 0 else { return Measurement(unreadable: recordUnreadable ? [root] : []) }
        let pass = Pass(device: info.st_dev, watch: watch)
        pass.recordUnreadable = recordUnreadable
        pass.recordDepth = recordDepth
        pass.deadline = deadline
        defer { pass.buffer.deallocate() }
        let tracked = !watch.isEmpty || recordUnreadable || recordDepth >= 0
        let (total, complete) = pass.walk(fd: fd, path: tracked ? root : nil, depth: 0)
        return Measurement(total: total, watched: pass.watched, unreadable: pass.unreadable,
                           complete: complete, recorded: pass.recorded)
    }

    /// Cloud-only files (iCloud Drive, file providers) are placeholders that take no local space.
    /// Opening one would make macOS download it and block the walk on the network, so the whole
    /// process refuses to materialize them; such folders then fail to open and count as zero.
    static let noDownloads: Void = {
        // IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES, IOPOL_SCOPE_PROCESS, IOPOL_MATERIALIZE_DATALESS_FILES_OFF
        _ = setiopolicy_np(3, IOPOL_SCOPE_PROCESS, 1)
    }()

    // Attribute bits from <sys/attr.h>, spelled out because Swift imports some as signed.
    private static let commonReturned: UInt32 = 0x8000_0000
    private static let commonName: UInt32 = 0x0000_0001
    private static let commonDevice: UInt32 = 0x0000_0002
    private static let commonType: UInt32 = 0x0000_0008
    private static let commonFileID: UInt32 = 0x0200_0000
    private static let fileLinkCount: UInt32 = 0x0000_0001
    private static let fileAllocSize: UInt32 = 0x0000_0004
    private static let typeDirectory: UInt32 = 2

    private final class Pass {
        let device: dev_t
        let watch: Set<String>
        var watched: [String: Int64] = [:]
        var recordUnreadable = false
        var unreadable: [String] = []
        var seenLinks: Set<UInt64> = []
        var recordDepth = -1
        var recorded: [String: Int64] = [:]
        var deadline: UInt64?
        let capacity = 256 * 1024
        let buffer: UnsafeMutableRawPointer

        init(device: dev_t, watch: Set<String>) {
            self.device = device
            self.watch = watch
            buffer = UnsafeMutableRawPointer.allocate(byteCount: capacity, alignment: 8)
        }

        /// Returns the subtree total, and whether the walk finished before the deadline, and
        /// closes `fd`. `path` is tracked only when something is watched or recorded.
        func walk(fd: Int32, path: String?, depth: Int) -> (Int64, Bool) {
            if let deadline, Walker.clock() >= deadline {
                close(fd)
                return (0, false)
            }
            var total: Int64 = 0
            var subdirectories: [String] = []
            var request = attrlist()
            request.bitmapcount = UInt16(ATTR_BIT_MAP_COUNT)
            request.commonattr = Walker.commonReturned | Walker.commonName | Walker.commonDevice
                | Walker.commonType | Walker.commonFileID
            request.fileattr = Walker.fileLinkCount | Walker.fileAllocSize

            // The buffer is fully consumed before recursing, so one buffer serves the whole pass.
            while true {
                let count = getattrlistbulk(fd, &request, buffer, capacity, 0)
                guard count > 0 else { break }
                var offset = 0
                for _ in 0..<count {
                    guard offset + 4 <= capacity else { break }
                    let length = Int(buffer.loadUnaligned(fromByteOffset: offset, as: UInt32.self))
                    guard length >= 24, offset + length <= capacity else { break }
                    let end = offset + length
                    var field = offset + 4

                    // attribute_set_t: which of the requested attributes this record carries.
                    let common = buffer.loadUnaligned(fromByteOffset: field, as: UInt32.self)
                    let file = buffer.loadUnaligned(fromByteOffset: field + 12, as: UInt32.self)
                    field += 20

                    var name = ""
                    var entryDevice = device
                    var type: UInt32 = 0
                    var fileID: UInt64 = 0
                    if common & Walker.commonName != 0, field + 8 <= end {
                        let dataOffset = Int(buffer.loadUnaligned(fromByteOffset: field, as: Int32.self))
                        let dataLength = Int(buffer.loadUnaligned(fromByteOffset: field + 4, as: UInt32.self))
                        let start = field + dataOffset
                        if dataLength > 0, start >= offset, start + dataLength <= end {
                            // The length includes the trailing NUL.
                            let bytes = UnsafeRawBufferPointer(start: buffer + start, count: dataLength - 1)
                            name = String(decoding: bytes, as: UTF8.self)
                        }
                        field += 8
                    }
                    if common & Walker.commonDevice != 0, field + 4 <= end {
                        entryDevice = buffer.loadUnaligned(fromByteOffset: field, as: dev_t.self)
                        field += 4
                    }
                    if common & Walker.commonType != 0, field + 4 <= end {
                        type = buffer.loadUnaligned(fromByteOffset: field, as: UInt32.self)
                        field += 4
                    }
                    if common & Walker.commonFileID != 0, field + 8 <= end {
                        fileID = buffer.loadUnaligned(fromByteOffset: field, as: UInt64.self)
                        field += 8
                    }

                    if type == Walker.typeDirectory {
                        // Like `du -x`: do not descend into other mounted volumes.
                        if entryDevice == device, !name.isEmpty { subdirectories.append(name) }
                    } else {
                        var links: UInt32 = 1
                        var allocated: Int64 = 0
                        if file & Walker.fileLinkCount != 0, field + 4 <= end {
                            links = buffer.loadUnaligned(fromByteOffset: field, as: UInt32.self)
                            field += 4
                        }
                        if file & Walker.fileAllocSize != 0, field + 8 <= end {
                            allocated = buffer.loadUnaligned(fromByteOffset: field, as: Int64.self)
                        }
                        if links > 1, !seenLinks.insert(fileID).inserted { allocated = 0 }
                        total += allocated
                    }
                    offset = end
                }
            }

            var complete = true
            for name in subdirectories {
                let child = openat(fd, name, O_RDONLY | O_DIRECTORY | O_NOFOLLOW)
                let childPath = path.map { $0 + "/" + name }
                guard child >= 0 else {
                    if recordUnreadable, errno == EACCES || errno == EPERM, let childPath { unreadable.append(childPath) }
                    continue
                }
                let (size, finished) = walk(fd: child, path: childPath, depth: depth + 1)
                if let childPath, watch.contains(childPath) { watched[childPath] = size }
                complete = complete && finished
                total += size
            }
            close(fd)
            if complete, depth <= recordDepth, let path { recorded[path] = total }
            return (total, complete)
        }
    }
}
