// Companion to check-dock-macos.py. Only inspect windows from the test process.
import Cocoa

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

guard let pid = Int(CommandLine.arguments[1]) else { fail("Missing app PID") }
let folder = URL(fileURLWithPath: CommandLine.arguments[2])
func dock() -> (CGWindowID, CGRect)? {
    let rows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                         kCGNullWindowID) as? [[String: Any]] ?? []
    for row in rows where row[kCGWindowOwnerPID as String] as? Int == pid {
        guard row[kCGWindowLayer as String] as? Int == 5,
              let id = row[kCGWindowNumber as String] as? CGWindowID,
              let frame = CGRect(dictionaryRepresentation: row[kCGWindowBounds as String] as! CFDictionary),
              frame.width >= 40, frame.height >= 70 else { continue }
        return (id, frame)
    }
    return nil
}

func capture(_ name: String) -> CGRect {
    guard let (id, frame) = dock() else { fail("No visible dock at " + name) }
    print(name, frame)
    let proc = Process()
    proc.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
    proc.arguments = ["-x", "-o", "-l" + String(id), folder.appendingPathComponent(name + ".png").path]
    do { try proc.run() } catch { fail(error.localizedDescription) }
    proc.waitUntilExit()
    guard proc.terminationStatus == 0 else { fail("Check Screen Recording access.") }
    return frame
}

func move(_ point: CGPoint) {
    CGWarpMouseCursorPosition(point)
    CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: point,
            mouseButton: .left)?.post(tap: .cghidEventTap)
}

for _ in 0..<90 {
    if dock() != nil { break }
    usleep(100_000)
}
usleep(700_000)
let rest = capture("rest")
guard rest.width <= 64 && rest.height < 95 else { fail("Expected the collapsed handle. Check rest.png.") }
let start = CGEvent(source: nil)!.location
guard !rest.contains(start) else { fail("Move the pointer away from the dock before testing.") }
let point = CGPoint(x: rest.midX, y: rest.midY)
let focused = NSWorkspace.shared.frontmostApplication?.processIdentifier
guard focused != pid_t(pid) else { fail("The test needs an inactive app.") }
move(point)
usleep(110_000)
_ = capture("enter")
usleep(125_000)
_ = capture("opening")
usleep(630_000)
if CommandLine.arguments.contains("--threshold") {
    let four = capture("four")
    guard four.width >= 400 else { move(start); fail("The four-swarm panel never opened.") }
    FileManager.default.createFile(atPath: folder.appendingPathComponent("ready").path, contents: nil)
    for _ in 0..<90 {
        if let (_, frame) = dock(), frame.height > four.height + 35 { break }
        usleep(100_000)
    }
    usleep(450_000)
    let three = capture("three")
    if three.height <= four.height + 35 {
        move(start)
        fail("Expected the three remaining swarms to expand.")
    }
}
let peek = capture("peek")
if peek.width >= 400 {
    for delta in stride(from: 5, through: 150, by: 5) {
        move(CGPoint(x: point.x - CGFloat(delta), y: point.y))
        usleep(9_000)
    }
}
usleep(520_000)
let row = capture("row")
// The original cursor can be inside the expanded sheet even though it was
// outside the handle. Leave the window first, then return the pointer.
move(CGPoint(x: row.minX - 40, y: row.midY))
usleep(1_100_000)
let closed = capture("leave")
move(start)
guard peek.width >= 400 && peek.height > rest.height else { fail("Hover failed to open the list.") }
guard row.size == peek.size else { fail("Lost the panel crossing to a task.") }
guard closed.size == rest.size else { fail("The dock did not collapse.") }
guard NSWorkspace.shared.frontmostApplication?.processIdentifier == focused else { fail("Focus changed.") }
