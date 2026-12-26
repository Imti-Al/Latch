"""Packet-level MKV check: python -I tools/verify-mkv.py <file.mkv>...

Per stream: packet count, first-video-keyframe, strictly increasing DTS (no duplicates or
reordering), gaps larger than 1.5x the nominal packet interval, and a full decode error count.
Exit status 1 if any file fails a hard check.
"""
import json
import subprocess
import sys


def probe(path):
    out = subprocess.run(
        ["ffprobe", "-v", "error", "-show_streams", "-show_packets", "-of", "json", path],
        capture_output=True, text=True, check=True).stdout
    return json.loads(out)


def check(path):
    data = probe(path)
    streams = {s["index"]: s for s in data["streams"]}
    report, ok = {"file": path}, True
    for index, stream in streams.items():
        packets = [p for p in data["packets"] if p["stream_index"] == index]
        dts = [float(p["dts_time"]) for p in packets if p.get("dts_time") not in (None, "N/A")]
        kind = stream["codec_type"]
        nominal = 1 / 60 if kind == "video" else 1024 / int(stream.get("sample_rate", 48000))
        increasing = all(b > a for a, b in zip(dts, dts[1:]))
        gaps = sum(1 for a, b in zip(dts, dts[1:]) if b - a > nominal * 1.5)
        entry = {"packets": len(packets), "dts_strictly_increasing": increasing, "gaps": gaps,
                 "span_s": round(dts[-1] - dts[0], 3) if dts else 0}
        if kind == "video":
            entry["first_is_key"] = bool(packets) and "K" in packets[0].get("flags", "")
            entry["keyframes"] = sum("K" in p.get("flags", "") for p in packets)
            ok &= entry["first_is_key"]
        ok &= increasing and len(packets) > 0
        report[f"{index}:{kind}"] = entry
    decode = subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-f", "null", "-"],
                            capture_output=True, text=True)
    report["decode_errors"] = len([l for l in decode.stderr.splitlines() if l.strip()])
    ok &= decode.returncode == 0 and report["decode_errors"] == 0
    report["ok"] = ok
    return report, ok


if __name__ == "__main__":
    all_ok = True
    for file in sys.argv[1:]:
        result, ok = check(file)
        all_ok &= ok
        print(json.dumps(result))
    sys.exit(0 if all_ok else 1)
