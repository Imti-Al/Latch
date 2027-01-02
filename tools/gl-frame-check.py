"""Orientation check of a replay made from gl_target: python -I tools/gl-frame-check.py <file.mkv>

gl_target draws the top half red, the bottom half blue and a yellow block in the bottom-left
quarter. The last frame of the file is decoded and sampled; an upside-down (or mirrored) capture
fails. Exit status 1 on failure. Prints one JSON line.
--clean: instead, no frame may contain the monitor's picture that tools/gl-monitor.py had put there.
"""
import json
import os
import subprocess
import sys
import tempfile


def last_frame(path):
    with tempfile.TemporaryDirectory() as folder:
        ppm = os.path.join(folder, "last.ppm")
        # image2 with -update 1 rewrites the one file for every frame; the last one remains.
        subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-update", "1", "-y", ppm],
                       check=True, capture_output=True)
        data = open(ppm, "rb").read()
    parts = data.split(maxsplit=4)
    assert parts[0] == b"P6", "not a binary PPM"
    width, height, maxval = int(parts[1]), int(parts[2]), int(parts[3])
    assert maxval == 255
    pixels = parts[4][-width * height * 3:]
    return width, height, pixels


def clean(path):
    # Inside the magenta quarter at each of its places; the app is red there.
    data = subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-vf", "crop=8:8:32:40", "-f", "rawvideo",
                           "-pix_fmt", "rgb24", "-"], check=True, capture_output=True).stdout
    frames = [data[start:start + 192] for start in range(0, len(data), 192)]
    marked = sum(max(frame[2::3]) > 60 for frame in frames)
    red = sum(min(frame[0::3]) > 150 for frame in frames)
    ok = len(frames) > 100 and marked == 0 and red == len(frames)
    print(json.dumps({"file": path, "ok": ok, "frames": len(frames), "with the picture": marked, "red": red}))
    return 0 if ok else 1


def main(path):
    width, height, pixels = last_frame(path)

    def at(fx, fy):
        offset = (int(height * fy) * width + int(width * fx)) * 3
        return tuple(pixels[offset:offset + 3])

    red, green, blue = 0, 1, 2
    checks = {
        "top is red": (at(0.6, 0.1), lambda p: p[red] > 150 and p[blue] < 110 and p[green] < 110),
        "bottom is blue": (at(0.6, 0.9), lambda p: p[blue] > 150 and p[red] < 110 and p[green] < 110),
        "bottom-left is yellow": (at(0.1, 0.9), lambda p: p[red] > 150 and p[green] > 150 and p[blue] < 110),
        "top-left is not yellow": (at(0.1, 0.1), lambda p: p[blue] < 110 and p[green] < 110),
    }
    results = {name: {"rgb": rgb, "ok": bool(test(rgb))} for name, (rgb, test) in checks.items()}
    ok = all(entry["ok"] for entry in results.values())
    print(json.dumps({"file": path, "size": [width, height], "ok": ok, "samples": results}))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit((clean if "--clean" in sys.argv else main)(sys.argv[1]))
