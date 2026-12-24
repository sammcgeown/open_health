#!/usr/bin/env python3
"""Estimate cardiovascular age + pulse-wave velocity from the ring's raw PPG.

Decodes the `cva_raw_ppg_data` events (BLE tag 0x81) the ring emits when the
`cva_ppg` (CAP_CVA_PPG_SAMPLER, id 13) feature is enabled, reconstructs the PPG
waveform, segments it the way the app does (groups of 1500 samples), and runs
Oura's decrypted `cva_1_3_0.pt` model.

Model choice (Oura app 7.32.0): the app ships `cva_2_1_5.pt` and `cva_1_3_0.pt`.
`cva_2_1_5` is NOT usable offline — it consumes PPG *embeddings* from a separate
"PPG foundation" model that is not in the APK (its validator rejects raw PPG with
error 112). `cva_1_3_0` takes raw PPG directly and is the one wired here.

Decode: each 0x81 body is a stateful delta stream. Byte 0x80 marks the next
three bytes as a signed 24-bit absolute ADC sample; every other byte is a signed
int8 delta from the previous sample. A measurement = a run of events <2 s apart.
The ring's PPG is ~50 Hz, so a 1500-sample segment is ≈30 s; the model wants
segments of exactly 1500 samples and sampling_rates == 50.

Model I/O (cva_1_3_0, validator reverse-engineered — codes 110/111 bad PPG,
112 shape mismatch, 113 sampling_rate != 50, 120-124 demographics out of range):
  forward(ppg_segments [n,1500] f32, sampling_rates [n] f32 (==50),
          timestamps [n] f32, demographics [1,4] f32)
    demographics = [sex(-1 F / +1 M / 0 other), height_m, age_years(15-120),
                    ring_size(4-15)]   # NOTE: 4 columns, no weight
  -> (daily_cva, quality, raw_quality, daily_pwv, ppg_segment_metrics[n,11])

NOTE: daily_cva tracks the input age (it is a *vascular* age anchored to your
chronological age and adjusted by PPG morphology), so pass real demographics for a
meaningful number. daily_pwv (m/s) is PPG-only.

Usage: python tools/run_cva_model.py [DB] [--sex M|F|O] [--age Y] [--height M]
                                      [--ring N] [--since-cursor DS] [--daily --tz H]

--daily adds one estimate per local day (`daily` in the JSON) from that day's PPG
alone, for the dashboard's vascular-age history. Days are dated with the shared ring
clock (epoch_time), so undated PPG belongs to no day.
(--weight is accepted but unused: cva_1_3_0's demographics has no weight column.)
"""
import argparse
import sqlite3
import sys
from pathlib import Path

import numpy as np
import torch

from _common import model_fingerprint, resolve_db, resolve_model
from epoch_time import build_epochs, clock_rows, is_dated, make_unix_s
from result_cache import MISS, ResultCache, digest

REPO = Path(__file__).resolve().parent.parent
MODEL_NAME = "cva_1_3_0.pt"
MODEL = resolve_model(REPO, "cva", MODEL_NAME)  # models.json may point the slot elsewhere
SEG_LEN = 1500          # samples per segment (hard model constant)
GAP_DS = 20             # >2 s (deciseconds) splits two PPG measurements
# A day's estimate from fewer segments (≈30 s each) than this is noise, not a reading.
MIN_DAY_SEGMENTS = 4
# Bump when the cached estimate's fields or the model call change.
CACHE_VERSION = 1


def decode_cva_ppg_bodies(bodies):
    samples = []
    acc = 0
    for body in bodies:
        data = bytes(body)
        i = 0
        while i < len(data):
            b = data[i]
            if b == 0x80 and i + 3 < len(data):
                raw = data[i + 1] | (data[i + 2] << 8) | (data[i + 3] << 16)
                if raw & 0x800000:
                    raw -= 0x1000000
                acc = raw
                samples.append(acc)
                i += 4
            else:
                # signed int8 delta (two's complement); plain Python so it is
                # independent of numpy's out-of-range int8 cast behaviour (numpy
                # 2.x raises OverflowError where 1.x silently wrapped)
                acc += b - 256 if b >= 128 else b
                samples.append(acc)
                i += 1
    return np.asarray(samples, dtype=np.float32)


def build_segments(db, since_ds, day_of=None):
    """PPG segments in time order, plus how many measurement runs they came from.

    With `day_of(ds, captured_unix) -> "YYYY-MM-DD" | None`, also returns each
    segment's day (the day its measurement run started), else that list is empty."""
    con = sqlite3.connect(str(db))
    rows = con.execute(
        "SELECT ring_timestamp, body, captured_unix FROM events WHERE tag=129 AND ring_timestamp>? "
        "ORDER BY ring_timestamp",
        (since_ds,),
    ).fetchall()
    con.close()
    if not rows:
        sys.exit("no cva_raw_ppg_data (tag 0x81) events — is cva_ppg enabled? (oura feature-status)")
    ts = np.array([r[0] for r in rows])
    # split into contiguous measurement runs, decode each, chunk into 1500
    runs, cur = [], [0]
    for i in range(1, len(rows)):
        if ts[i] - ts[i - 1] > GAP_DS:
            runs.append(cur)
            cur = []
        cur.append(i)
    runs.append(cur)
    segs, days = [], []
    for run in runs:
        wave = decode_cva_ppg_bodies([rows[k][1] for k in run])
        day = day_of(rows[run[0]][0], rows[run[0]][2]) if day_of else None
        for s in range(0, len(wave) - SEG_LEN + 1, SEG_LEN):
            segs.append(wave[s : s + SEG_LEN])
            days.append(day)
    return segs, len(runs), (days if day_of else [])


def day_labeller(db, tz_hours):
    """`(ds, captured_unix) -> local "YYYY-MM-DD"`, or None for undated PPG."""
    import datetime as dt
    con = sqlite3.connect(str(db))
    # only the clock is needed here, so only the anchors' JSON (the ring's own
    # `events` table, as before: no phone-anchor view)
    rows = clock_rows(con, relation="events")
    con.close()
    epochs = build_epochs(rows)
    unix_s = make_unix_s(epochs)

    def day_of(ds, captured_unix):
        if not epochs or not is_dated(epochs, ds, captured_unix):
            return None
        t = unix_s(ds, captured_unix)
        if t is None:
            return None
        return dt.datetime.fromtimestamp(t + tz_hours * 3600, dt.timezone.utc).strftime("%Y-%m-%d")
    return day_of


def load_profile(db):
    # profile.json (editable, gitignored) sits next to the DB; CLI args override it.
    import json
    try:
        return json.loads((Path(db).parent / "profile.json").read_text())
    except Exception:
        return {}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("db", nargs="?", default=None)
    # default None → fall back to profile.json, then to a built-in default
    p.add_argument("--sex", default=None, choices=["M", "F", "O"])
    p.add_argument("--age", type=float, default=None)
    p.add_argument("--height", type=float, default=None, help="meters")
    p.add_argument("--weight", type=float, default=None, help="kg")
    p.add_argument("--ring", type=float, default=None, help="ring size")
    p.add_argument("--since-cursor", type=int, default=0, help="only events with ring_timestamp > this")
    p.add_argument("--json", action="store_true", help="emit machine-readable JSON")
    p.add_argument("--daily", action="store_true", help="also estimate each local day on its own")
    p.add_argument("--tz", type=float, default=0.0, help="UTC offset in hours, for --daily")
    args = p.parse_args()
    if not MODEL.exists():
        sys.exit(f"model not found: {MODEL}")

    db = resolve_db(args.db, REPO)
    prof = load_profile(db)
    pick = lambda cli, key, dflt: cli if cli is not None else prof.get(key, dflt)
    args.sex = pick(args.sex, "sex", "M")
    args.age = float(pick(args.age, "age", 30.0))
    args.height = float(pick(args.height, "height_m", 1.78))
    args.weight = float(pick(args.weight, "weight_kg", 75.0))
    args.ring = float(pick(args.ring, "ring_size", 10.0))

    day_of = day_labeller(db, args.tz) if args.daily else None
    segs, n_runs, seg_days = build_segments(db, args.since_cursor, day_of)
    if not segs:
        sys.exit(f"no full {SEG_LEN}-sample PPG segment available ({n_runs} measurement runs, all too short)")
    ppg = torch.tensor(np.stack(segs), dtype=torch.float32)  # [n, 1500]
    sex = {"F": -1.0, "M": 1.0, "O": 0.0}[args.sex]
    # cva_1_3_0 takes 4 inputs and a 4-column demographics [sex, height_m, age,
    # ring_size] (NO weight — that was the 5-column cva_2_1_0 contract). Its
    # validator requires sampling_rates == 50 and one timestamp per segment; the
    # ring's raw PPG is already ~50 Hz (≈30 s per 1500-sample segment), so no
    # resampling is needed — we just label the nominal rate. The output is a single
    # aggregate vascular age regardless of the timestamp values.
    n = ppg.shape[0]
    sampling_rates = torch.full((n,), 50.0, dtype=torch.float32)
    timestamps = torch.arange(n, dtype=torch.float32)
    demo = torch.tensor([[sex, args.height, args.age, args.ring]], dtype=torch.float32)

    # Each estimate is cached by the exact segments and demographics it is given, so a
    # sync only re-runs the days whose PPG changed (and the all-segments estimate,
    # whenever any PPG arrived). Loaded on the first miss.
    cache = ResultCache(db, "cva", CACHE_VERSION)
    fingerprint = model_fingerprint(MODEL)
    model = []

    def estimate(segments, times):
        key = digest(CACHE_VERSION, fingerprint, segments, times, demo)
        hit = cache.get(key)
        if hit is MISS:
            if not model:
                model.append(torch.jit.load(str(MODEL), map_location="cpu").eval())
            n_seg = segments.shape[0]
            with torch.no_grad():
                out = model[0](segments, sampling_rates[:n_seg], times, demo)
            hit = [float(out[0].item()), float(out[1].item()), float(out[2].item()),
                   float(out[3].item())]
            cache.put(key, hit)
        return hit

    cva, quality, raw_quality, pwv = estimate(ppg, timestamps)
    daily = []
    for day in sorted({d for d in seg_days if d}):
        idx = [i for i, d in enumerate(seg_days) if d == day]
        if len(idx) < MIN_DAY_SEGMENTS:
            continue
        k = len(idx)
        d_cva, _, _, d_pwv = estimate(ppg[idx], torch.arange(k, dtype=torch.float32))
        daily.append({"date": day, "vascular_age": round(d_cva, 1),
                      "pwv_ms": round(d_pwv, 2), "segments": k})
    cache.save()

    if args.json:
        import json
        out = {
            "segments": int(ppg.shape[0]), "measurements": n_runs,
            "vascular_age": round(cva, 1), "chronological_age": args.age,
            "pwv_ms": round(pwv, 2),
            "quality": round(quality), "raw_quality": round(raw_quality, 2),
        }
        if args.daily:
            out["daily"] = daily
        print(json.dumps(out))
        return

    print(f"CVA (cardiovascular age) — {ppg.shape[0]} PPG segments from {n_runs} measurements")
    print(f"  demographics: sex={args.sex} age={args.age:.0f} height={args.height} ring={args.ring}")
    print(f"  vascular age : {cva:.1f} years   (anchored to input age; here {cva-args.age:+.1f}y vs chronological)")
    print(f"  pulse-wave velocity: {pwv:.2f} m/s   (lower = less arterial stiffness)")
    print(f"  quality: {quality:.0f}  raw_quality: {raw_quality:.2f}")
    for d in daily:
        print(f"  {d['date']}: {d['vascular_age']:.1f} years  pwv {d['pwv_ms']:.2f} m/s  ({d['segments']} segments)")


if __name__ == "__main__":
    main()
