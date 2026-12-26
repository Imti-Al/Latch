"""Exactly-once join check: python -I tools/compare-join.py <recording.mkv> <later_replay.mkv>

Every stream of the recording must appear as one contiguous, exact run of the later replay's
packets (same relative PTS sequence): no duplicated and no omitted packets at the pre-roll join.
"""
import json
import subprocess
import sys


def pts(path):
    out = subprocess.run(
        ["ffprobe", "-v", "error", "-show_entries", "packet=stream_index,pts", "-of", "json", path],
        capture_output=True, text=True, check=True).stdout
    streams = {}
    for packet in json.loads(out)["packets"]:
        streams.setdefault(packet["stream_index"], []).append(int(packet["pts"]))
    return streams


recording, replay = pts(sys.argv[1]), pts(sys.argv[2])
ok = True
for stream in sorted(recording):
    # Each file rebases to its own first packet; align on this stream's first PTS.
    rec, rep = recording[stream], replay[stream]
    # ±1 tick: each file rounds microsecond timestamps to the 1 ms MKV base from its own origin.
    # A missing or duplicated packet still shows as a whole-packet (≥16 ms) offset.
    candidates = [i for i in range(len(rep) - len(rec) + 1)
                  if all(abs((a - rep[i]) - (b - rec[0])) <= 1
                         for a, b in zip(rep[i:i + len(rec)], rec))]
    match = bool(candidates)
    ok &= match and len(rec) == len(set(rec))
    print(f"stream {stream}: packets={len(rec)} contiguous_exact_run={match} "
          f"duplicates={len(rec) - len(set(rec))}")
sys.exit(0 if ok else 1)
