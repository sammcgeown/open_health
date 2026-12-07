"""Shared helpers for the tools/ model runners (run_models, run_activity_model,
run_sleep_model). Imported as a sibling module — each runner's directory is on
sys.path[0] when invoked as `python tools/run_*.py`.
"""
import json
import os
import re
import sys
from pathlib import Path


def resolve_models_dir(repo, required=None):
    """Locate the private desktop TorchScript models without coupling repos.

    ``open_health`` owns the runners, while existing decrypted model files may
    still live in the sibling ``open_oura`` checkout after the repository split.
    An explicit environment variable wins so packaged/custom layouts remain
    supported. The returned directory need not exist, allowing each runner to
    report its precise missing model filename.
    """
    configured = os.environ.get("OURA_MODELS_DIR")
    if configured:
        return Path(configured).expanduser()

    candidates = (
        repo / "notes" / "models",
        repo.parent / "open_oura" / "notes" / "models",
    )
    if required:
        return next(
            (path for path in candidates if (path / required).is_file()),
            candidates[0],
        )
    return next((path for path in candidates if path.is_dir()), candidates[0])


# ── model slots: uploaded / user-chosen model files ──────────────────────────
# Each runner owns one or more *slots* (sleep, cva, activity, …) and its default
# Oura filename. The dashboard's Models panel can upload files and point a slot at a
# different file; that choice lives in `models.json` in the upload directory:
#     {"slots": {"cva": "my_cva_finetune.pt"}}
# The Rust side (crates/oura-cli/src/models.rs) writes it with the same name rule.
MODELS_MANIFEST = "models.json"
_SAFE_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}")


def models_upload_dir(repo):
    """Where uploaded models (and models.json) live: $OURA_MODELS_DIR when set (the
    container's /models), else repo/notes/models. Mirrors models.rs::models_dir."""
    configured = os.environ.get("OURA_MODELS_DIR")
    return Path(configured).expanduser() if configured else repo / "notes" / "models"


def safe_model_name(name):
    """A bare filename, no directories or dotfiles — the only shape an override may take."""
    return isinstance(name, str) and _SAFE_NAME.fullmatch(name) is not None


def model_overrides(repo):
    """{slot: filename} from models.json; {} when absent or unreadable."""
    try:
        data = json.loads((models_upload_dir(repo) / MODELS_MANIFEST).read_text())
    except (OSError, ValueError):
        return {}
    slots = data.get("slots") if isinstance(data, dict) else None
    if not isinstance(slots, dict):
        return {}
    return {k: v for k, v in slots.items() if isinstance(k, str) and safe_model_name(v)}


def resolve_model(repo, slot, default_name):
    """Path of the model file to load for ``slot``: the file models.json points the
    slot at (in the upload dir) when set, else the runner's default Oura file found
    the usual way (resolve_models_dir). A runner whose model is swapped this way must
    still get a file with the same I/O contract — the runner code is unchanged."""
    override = model_overrides(repo).get(slot)
    if override:
        return models_upload_dir(repo) / override
    return resolve_models_dir(repo, default_name) / default_name


def module_constant(path, name):
    """A module-level ``NAME = "literal"`` read from source without importing it (the
    runners import torch at the top) — how the slot list learns each default filename."""
    import ast
    for node in ast.parse(Path(path).read_text()).body:
        if isinstance(node, ast.Assign) and isinstance(node.value, ast.Constant):
            if any(isinstance(t, ast.Name) and t.id == name for t in node.targets):
                return node.value.value
    return None


def model_fingerprint(path):
    """Cheap identity of a model file (name, size, mtime) for result-cache keys, so
    swapping or re-uploading a model recomputes instead of serving stale results."""
    try:
        st = Path(path).stat()
    except OSError:
        return None
    return [Path(path).name, st.st_size, st.st_mtime_ns]


def resolve_db(arg, repo):
    """Resolve the SQLite events DB path.

    Explicit ``arg`` wins; otherwise pick the first existing default among
    ./oura.db, repo/oura.db, repo/captures/ring5.db, falling back to
    repo/oura.db. Exit with a clear error if the resolved DB is missing.
    """
    if arg:
        db = Path(arg)
    else:
        db = next(
            (c for c in (Path.cwd() / "oura.db", repo / "oura.db",
                         repo / "captures" / "ring5.db") if c.exists()),
            repo / "oura.db",
        )
    if not db.exists():
        sys.exit(f"error: database not found: {db} (run `oura sync` first)")
    return db
