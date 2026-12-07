#!/usr/bin/env python3
"""List the dashboard's model slots and the model files on disk, as JSON.

A *slot* is one model a runner loads (sleep staging, CVA, activity, …). Its default
filename is read straight from the runner's source (no torch import), and
models.json in the upload directory may point it at another file (see
_common.resolve_model). The dashboard's Models panel renders this output
(GET /api/models); uploads, deletes and slot assignments are done by the Rust
server (crates/oura-cli/src/models.rs).

Usage: python tools/model_slots.py
"""
import json
import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import (MODELS_MANIFEST, model_overrides, models_upload_dir, module_constant,
                     resolve_model, safe_model_name)

TOOLS = Path(__file__).resolve().parent
REPO = TOOLS.parent

# (slot id, label, what it feeds, source file, constant holding the default filename)
SLOTS = [
    ("sleep", "Sleep staging", "Hypnogram (NSSA)", "nssa_stager.py", "MODEL_NAME"),
    ("sleep-classifier", "Sleep classifier weights", "Companion to sleep staging",
     "nssa_classifier.py", "CLASSIFIER_NAME"),
    ("cva", "Cardiovascular age", "Vascular age + pulse-wave velocity", "run_cva_model.py", "MODEL_NAME"),
    ("activity", "Activity detection", "Workout sessions", "run_activity_model.py", "MODEL_NAME"),
    ("steps", "Step-motion decoder", "Gait input to activity detection",
     "run_activity_model.py", "STEP_MODEL_NAME"),
    ("illness", "Illness detection", "Symptom radar", "run_illness_model.py", "MODEL_NAME"),
]

MODEL_SUFFIXES = (".pt", ".ptl", ".pth", ".bin")


def file_info(path):
    try:
        st = path.stat()
    except OSError:
        return None
    return {"size": st.st_size, "mtime": int(st.st_mtime)}


def main():
    upload_dir = models_upload_dir(REPO)
    overrides = model_overrides(REPO)
    slots = []
    for slot, label, purpose, source, const in SLOTS:
        default = module_constant(TOOLS / source, const)
        if not default:
            continue
        active = resolve_model(REPO, slot, default)
        info = file_info(active)
        slots.append({
            "id": slot,
            "label": label,
            "purpose": purpose,
            "default": default,
            "override": overrides.get(slot),
            "active": active.name,
            "path": str(active),
            "present": info is not None,
            **(info or {}),
        })

    files = []
    if upload_dir.is_dir():
        for p in sorted(upload_dir.iterdir()):
            if p.is_file() and p.suffix in MODEL_SUFFIXES and safe_model_name(p.name):
                files.append({
                    "name": p.name,
                    **file_info(p),
                    "used_by": [s["id"] for s in slots if Path(s["path"]) == p],
                })

    json.dump({
        "models_dir": str(upload_dir),
        "exists": upload_dir.is_dir(),
        "writable": upload_dir.is_dir() and os.access(upload_dir, os.W_OK),
        "manifest": MODELS_MANIFEST,
        "slots": slots,
        "files": files,
    }, sys.stdout)


if __name__ == "__main__":
    main()
