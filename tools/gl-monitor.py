"""The performance monitor's pictures in gl_target: supplies them as the engine does and looks at what
the app shows.

python -I tools/gl-monitor.py <pid> <shot.ppm> [--second] [--refused] [--timing]

The hook must be in the app, which writes its screen to <shot.ppm> once a second (`--shot`).
--second: its second window must not get the pictures. --refused: nothing may be drawn. --timing
also measures the time on the presenting thread. Prints one JSON line; exit status 1 on failure.
"""
import ctypes
import json
import mmap
import os
import struct
import sys
import time

PIXEL_BYTES = 8 << 20
# MonitorHeader (latch-hook/src/monitor/mod.rs)
SEQUENCE, PICTURES, DRAWS, UPLOADS, ERROR, TIME, TIME_MAX, SIZE = 8, 12, 64, 72, 76, 80, 88, 112
# FrameRing (latch-hook/src/frames.rs)
WANTED, READER, API, HEAD = 4, 8, 12, 24

MAGENTA, GREEN, SHADE, BLUE = (255, 0, 255, 255), (0, 255, 0, 255), (0, 0, 0, 153), (10, 200, 250, 255)
CLAY = (200, 100, 50, 255)

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
kernel32.OpenEventW.restype = ctypes.c_void_p
kernel32.SetEvent.argtypes = [ctypes.c_void_p]


def bgra(color):
    red, green, blue, alpha = color
    return bytes((blue, green, red, alpha))


def quarters(width, height, colors):
    """Top left, top right, bottom left, bottom right."""
    half = width // 2
    rows = [bgra(a) * half + bgra(b) * (width - half) for a, b in (colors[:2], colors[2:])]
    return rows[0] * (height // 2) + rows[1] * (height - height // 2)


class Feed:
    def __init__(self, pid):
        self.block = mmap.mmap(-1, SIZE + PIXEL_BYTES, tagname=rf"Local\LatchMonitor-{pid}")
        struct.pack_into("<II", self.block, 0, 2, os.getpid())
        self.event = kernel32.OpenEventW(2, False, rf"Local\LatchMonitorEvent-{pid}")
        self.change = 0
        if not self.event:
            raise SystemExit("the hook is not in the app")

    def read(self, kind, place):
        return struct.unpack_from("<" + kind, self.block, place)[0]

    def write(self, kind, place, value):
        struct.pack_into("<" + kind, self.block, place, value)

    def show(self, pictures):
        """(x, y, width, height, pixels) each."""
        sequence = self.read("I", SEQUENCE)
        self.write("I", SEQUENCE, sequence + 1)
        place = SIZE
        for index in range(2):
            if index >= len(pictures):
                struct.pack_into("<I", self.block, PICTURES + 24 * index, 0)
                continue
            x, y, width, height, pixels = pictures[index]
            self.change += 1
            struct.pack_into("<IIiiII", self.block, PICTURES + 24 * index, 1, self.change, x, y, width, height)
            self.block[place:place + len(pixels)] = pixels
            place += len(pixels)
        self.write("I", SEQUENCE, sequence + 2)
        kernel32.SetEvent(self.event)

    def timing(self, seconds, changes=None):
        """Mean and longest time on the presenting thread in microseconds."""
        before = self.read("Q", DRAWS), self.read("Q", TIME), self.read("I", UPLOADS)
        self.write("Q", TIME_MAX, 0)
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if changes:
                self.show(next(changes))
            time.sleep(0.02)
        draws, spent = self.read("Q", DRAWS) - before[0], self.read("Q", TIME) - before[1]
        return {"frames": draws, "uploads": self.read("I", UPLOADS) - before[2],
                "mean_us": round(spent / max(draws, 1) / 10, 1),
                "max_us": self.read("Q", TIME_MAX) / 10}


def screen(path):
    """The next one that the app writes."""
    old = os.stat(path).st_mtime_ns if os.path.exists(path) else 0
    for _ in range(60):
        time.sleep(0.1)
        if os.path.exists(path) and os.stat(path).st_mtime_ns != old:
            time.sleep(0.1)
            data = open(path, "rb").read()
            _, size, _, pixels = data.split(b"\n", 3)
            width, height = map(int, size.split())
            return width, height, pixels
    raise SystemExit("the app writes no picture of its screen")


def frame_rate(pid):
    ring = mmap.mmap(-1, 32, tagname=rf"Local\LatchFrames-{pid}")
    struct.pack_into("<I", ring, READER, os.getpid())
    struct.pack_into("<I", ring, WANTED, 1)
    time.sleep(0.2)
    first, start = struct.unpack_from("<Q", ring, HEAD)[0], time.monotonic()
    time.sleep(1.5)
    rate = (struct.unpack_from("<Q", ring, HEAD)[0] - first) / (time.monotonic() - start)
    api = struct.unpack_from("<I", ring, API)[0]
    struct.pack_into("<I", ring, WANTED, 0)
    return round(rate, 1), api


def main(pid, path, *options):
    failures, result = [], {}
    feed = Feed(pid)
    draws = feed.read("Q", DRAWS)
    result["fps"], api = frame_rate(pid)
    # Two windows that wait for the display in turn are slow.
    if not ((10 if "--second" in options else 20) < result["fps"] < 250 and api == 3):
        failures.append(f"frame ring: {result['fps']} FPS, API {api}")

    width, height, _ = screen(path)
    x, y, w, h = 21, 33, 121, 81
    panel = (x, y, w, h, quarters(w, h, (MAGENTA, GREEN, SHADE, BLUE)))
    sign = (width - 74, height - 50, 64, 40, quarters(64, 40, (CLAY,) * 4))
    feed.show([panel, sign])
    time.sleep(0.3)
    width, height, pixels = screen(path)

    def at(px, py):
        return tuple(pixels[(py * width + px) * 3:][:3])

    def near(name, px, py, *wanted):
        found = at(px, py)
        if not any(all(abs(a - b) <= 2 for a, b in zip(found, color)) for color in wanted):
            failures.append(f"{name}: {found} instead of {wanted}")

    if "--refused" in options:
        if feed.read("Q", DRAWS) != draws:
            failures.append("drawn")
        result["error"] = hex(feed.read("I", ERROR))
    else:
        time.sleep(0.2)
        if feed.read("Q", DRAWS) - draws < 20:
            failures.append(f"not drawn: {hex(feed.read('I', ERROR))}")
        # The four corners, their inner edges and the pixels around the panel.
        right, bottom, half, middle = x + w - 1, y + h - 1, x + w // 2, y + h // 2
        for name, px, py, color in (
            ("top left", x, y, MAGENTA), ("top left, inner", half - 1, middle - 1, MAGENTA),
            ("top right", right, y, GREEN), ("top right, inner", half, middle - 1, GREEN),
            ("bottom right", right, bottom, BLUE), ("bottom right, inner", half, middle, BLUE),
            ("second picture", width - 74, height - 50, CLAY), ("its end", width - 11, height - 11, CLAY),
        ):
            near(name, px, py, color[:3])
        around = at(x - 1, bottom)
        for name, px, py in (("shade", x, bottom), ("shade, inner", half - 1, middle)):
            near(name, px, py, tuple(round(value * 0.4) for value in around))
        for px, py in ((x - 1, y), (x, y - 1), (right + 1, bottom), (right, bottom + 1)):
            found = at(px, py)
            if found[0] < 250 or found[2] > 5:
                failures.append(f"beside the panel: {found}")
        near("beside the second picture", width - 75, height - 50, (0, 0, 255))
    if "--second" in options:
        _, _, other = screen(path + ".second")
        if any(other[i] > 150 and other[i + 2] > 150 for i in range(0, len(other), 3)):
            failures.append("a picture in the second window")

    if "--timing" in options:
        result["first frames, max_us"] = feed.read("Q", TIME_MAX) / 10
        result["unchanged"] = feed.timing(4)
        for tw, th in ((400, 500), (800, 1000)):
            two = [quarters(tw, th, colors) for colors in ((MAGENTA,) * 4, (GREEN,) * 4)]

            def changes():
                while True:
                    for picture in two:
                        yield [(0, 0, tw, th, picture)]
            result[f"changed {tw}x{th}"] = feed.timing(4, changes())
            result[f"unchanged {tw}x{th}"] = feed.timing(2)
        feed.show([panel, sign])

    # Moved and alone; then nothing.
    feed.show([(5, 7, w, h, panel[4])])
    time.sleep(0.3)
    width, height, pixels = screen(path)
    if "--refused" not in options:
        near("moved", 5, 7, MAGENTA[:3])
        near("second picture gone", width - 40, height - 30, (0, 0, 255))
    feed.show([])
    time.sleep(0.3)
    width, height, pixels = screen(path)
    if any(pixels[i] > 150 and pixels[i + 2] > 150 for i in range(0, len(pixels), 3)):
        failures.append("the picture is still there when hidden")
    result.update(ok=not failures, failures=failures)
    print(json.dumps(result))
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main(int(sys.argv[1]), *sys.argv[2:]))
