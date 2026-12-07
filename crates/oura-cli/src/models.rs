//! Model management for the dashboard's Models panel: upload a model file into the
//! models directory, delete one, and point a model *slot* (sleep, cva, activity, …)
//! at a file other than its default Oura filename.
//!
//! The Python runners resolve which file to load with `tools/_common.py`
//! (`resolve_model`); the slot choice lives in `models.json` in the models directory,
//! `{"slots": {"cva": "my_cva.pt"}}`. This module writes that file with the same
//! name rule the Python side enforces, so the two cannot disagree about which names
//! are acceptable. Listing the slots (with their defaults, read from the runners'
//! sources) is done by `tools/model_slots.py`.
//!
//! Every mutation is opt-in (`oura dashboard --allow-model-upload`): a model file is
//! loaded by `torch.jit.load`, so whoever can upload one can feed arbitrary
//! TorchScript to the model runners, and the dashboard has no login of its own.

use std::io::Write;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::StatusCode;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio_stream::StreamExt;

/// The manifest that maps slots to files (read by `tools/_common.py`).
pub const MANIFEST: &str = "models.json";
/// Largest accepted upload. Oura's biggest model is ~15 MB; this leaves room for
/// your own while keeping a runaway upload from filling the volume.
pub const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;
/// Extensions a model file may have, and the leading bytes each must start with:
/// TorchScript (`.pt`, and `.ptl` lite-interpreter exports) is a zip archive; the
/// only `.bin` the runners read is the NSSA classifier forest (`nssa_classifier.py`).
const KINDS: &[(&str, &[u8])] = &[
    (".pt", b"PK\x03\x04"),
    (".ptl", b"PK\x03\x04"),
    (".bin", b"NSSAFOR1"),
];

/// An HTTP status plus a message for the client.
#[derive(Debug)]
pub struct ModelError(pub StatusCode, pub String);

impl ModelError {
    fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self(status, msg.into())
    }
    fn io(what: &str, e: std::io::Error) -> Self {
        let status = match e.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
                StatusCode::FORBIDDEN
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, format!("{what}: {e}"))
    }
}

/// Where uploads and `models.json` live: `$OURA_MODELS_DIR` (the container's
/// `/models`), else `<repo>/notes/models`. Mirrors `_common.models_upload_dir`.
pub fn models_dir(repo_root: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("OURA_MODELS_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    repo_root.map(|r| r.join("notes/models"))
}

/// A bare filename: starts alphanumeric, then `[A-Za-z0-9._-]`, at most 128 bytes.
/// No separators and no leading dot, so it can never leave the models directory or
/// collide with our `.upload-*` temp files. Same rule as `_common.safe_model_name`.
pub fn safe_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn magic_for(name: &str) -> Option<&'static [u8]> {
    KINDS
        .iter()
        .find(|(ext, _)| name.ends_with(ext))
        .map(|(_, magic)| *magic)
}

fn check_upload_name(name: &str) -> Result<&'static [u8], ModelError> {
    if !safe_name(name) {
        return Err(ModelError::new(
            StatusCode::BAD_REQUEST,
            "invalid file name: use letters, digits, '.', '_' or '-' (no folders)",
        ));
    }
    magic_for(name).ok_or_else(|| {
        ModelError::new(
            StatusCode::BAD_REQUEST,
            "unsupported file type: upload a TorchScript .pt / .ptl, or the NSSA classifier .bin",
        )
    })
}

/// A slot id as the runners name them (`sleep`, `sleep-classifier`, …).
fn safe_slot(slot: &str) -> bool {
    let b = slot.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Stream a request body into `dir/name`: written to a temp file beside it, checked
/// (type signature, size cap), fsynced, then renamed into place, so the runners
/// never see a half-written model. An existing file is only replaced when `replace`.
/// Returns `(bytes, sha256 hex)`.
pub async fn save_upload(
    dir: &Path,
    name: &str,
    replace: bool,
    body: Body,
    max_bytes: u64,
) -> Result<(u64, String), ModelError> {
    let magic = check_upload_name(name)?;
    std::fs::create_dir_all(dir).map_err(|e| ModelError::io("creating models dir", e))?;
    let dest = dir.join(name);
    if !replace && dest.exists() {
        return Err(ModelError::new(
            StatusCode::CONFLICT,
            format!("{name} already exists"),
        ));
    }
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix)
        .map_err(|e| ModelError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("random: {e}")))?;
    let tmp = dir.join(format!(".upload-{}.part", hex::encode(suffix)));
    let result = write_body(&tmp, magic, body, max_bytes)
        .await
        .and_then(|r| {
            std::fs::rename(&tmp, &dest).map_err(|e| ModelError::io("saving model", e))?;
            Ok(r)
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

async fn write_body(
    tmp: &Path,
    magic: &[u8],
    body: Body,
    max_bytes: u64,
) -> Result<(u64, String), ModelError> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)
        .map_err(|e| ModelError::io("writing model", e))?;
    let mut stream = body.into_data_stream();
    let (mut total, mut head, mut hash) = (0u64, Vec::with_capacity(8), Sha256::new());
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| ModelError::new(StatusCode::BAD_REQUEST, format!("upload: {e}")))?;
        total += chunk.len() as u64;
        if total > max_bytes {
            return Err(ModelError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("model larger than {} MiB", max_bytes / (1024 * 1024)),
            ));
        }
        if head.len() < magic.len() {
            let take = (magic.len() - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
            if head.len() == magic.len() && head != magic {
                return Err(bad_signature());
            }
        }
        hash.update(&chunk);
        file.write_all(&chunk)
            .map_err(|e| ModelError::io("writing model", e))?;
    }
    if head != magic {
        return Err(bad_signature());
    }
    file.sync_all()
        .map_err(|e| ModelError::io("writing model", e))?;
    Ok((total, hex::encode(hash.finalize())))
}

fn bad_signature() -> ModelError {
    ModelError::new(
        StatusCode::BAD_REQUEST,
        "not a model file of that type: a .pt/.ptl must be a TorchScript archive \
         (torch.jit.save) and a .bin the NSSA classifier from extract_nssa_classifier.py",
    )
}

/// Delete `dir/name`, and drop any slot that pointed at it (it falls back to its
/// default file).
pub fn delete(dir: &Path, name: &str) -> Result<(), ModelError> {
    if !safe_name(name) {
        return Err(ModelError::new(
            StatusCode::BAD_REQUEST,
            "invalid file name",
        ));
    }
    std::fs::remove_file(dir.join(name)).map_err(|e| ModelError::io(name, e))?;
    update_manifest(dir, |slots| slots.retain(|_, v| v.as_str() != Some(name)))
}

/// Point `slot` at `file` (which must exist in `dir`), or back at its default when
/// `file` is `None`.
pub fn assign(dir: &Path, slot: &str, file: Option<&str>) -> Result<(), ModelError> {
    if !safe_slot(slot) {
        return Err(ModelError::new(StatusCode::BAD_REQUEST, "invalid slot"));
    }
    match file {
        Some(name) => {
            if !safe_name(name) {
                return Err(ModelError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid file name",
                ));
            }
            if !dir.join(name).is_file() {
                return Err(ModelError::new(
                    StatusCode::NOT_FOUND,
                    format!("{name} is not in the models directory"),
                ));
            }
            update_manifest(dir, |slots| {
                slots.insert(slot.to_string(), Value::from(name));
            })
        }
        None => update_manifest(dir, |slots| {
            slots.remove(slot);
        }),
    }
}

/// Read-modify-write `models.json`'s `slots` map, keeping any other keys, and
/// replace the file atomically (temp + rename).
fn update_manifest(
    dir: &Path,
    edit: impl FnOnce(&mut Map<String, Value>),
) -> Result<(), ModelError> {
    let path = dir.join(MANIFEST);
    let mut doc = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(ModelError::io("reading models.json", e)),
    };
    let obj = doc.as_object_mut().expect("object");
    if !obj.get("slots").is_some_and(Value::is_object) {
        obj.insert("slots".into(), json!({}));
    }
    let slots = obj
        .get_mut("slots")
        .and_then(Value::as_object_mut)
        .expect("object");
    let before = slots.clone();
    edit(slots);
    if *slots == before {
        return Ok(());
    }
    let tmp = dir.join(".models.json.part");
    let bytes = serde_json::to_vec_pretty(&doc).unwrap_or_default();
    std::fs::write(&tmp, bytes)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            ModelError::io("writing models.json", e)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!("oura-models-{tag}-{}", hex::encode(r)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn zip_bytes() -> Vec<u8> {
        let mut v = b"PK\x03\x04".to_vec();
        v.extend_from_slice(&[7u8; 100]);
        v
    }

    #[test]
    fn names_cannot_escape_the_models_dir() {
        for ok in ["cva_1_3_0.pt", "my-model.v2.ptl", "a.bin", "x"] {
            assert!(safe_name(ok), "{ok}");
        }
        for bad in [
            "",
            "../x.pt",
            "a/b.pt",
            ".hidden.pt",
            "..",
            "a\\b.pt",
            "a b.pt",
            "é.pt",
            &"a".repeat(129),
        ] {
            assert!(!safe_name(bad), "{bad}");
        }
        assert!(check_upload_name("model.pth").is_err());
        assert!(check_upload_name("models.json").is_err());
    }

    #[tokio::test]
    async fn upload_is_atomic_checked_and_refuses_to_clobber() {
        let dir = tmpdir("up");
        let (n, sha) = save_upload(&dir, "m.pt", false, Body::from(zip_bytes()), 1 << 20)
            .await
            .unwrap();
        assert_eq!(n, 104);
        assert_eq!(sha, hex::encode(Sha256::digest(zip_bytes())));
        assert_eq!(std::fs::read(dir.join("m.pt")).unwrap(), zip_bytes());

        let e = save_upload(&dir, "m.pt", false, Body::from(zip_bytes()), 1 << 20)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::CONFLICT);
        save_upload(&dir, "m.pt", true, Body::from(zip_bytes()), 1 << 20)
            .await
            .unwrap();

        // wrong signature, oversize: rejected and no temp file left behind
        let e = save_upload(&dir, "x.pt", false, Body::from("not a zip"), 1 << 20)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        let e = save_upload(&dir, "y.bin", false, Body::from(zip_bytes()), 1 << 20)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        let e = save_upload(&dir, "z.pt", false, Body::from(zip_bytes()), 10)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::PAYLOAD_TOO_LARGE);
        let e = save_upload(&dir, "short.pt", false, Body::from("PK"), 1 << 20)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, vec!["m.pt".to_string()]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn assign_and_delete_maintain_the_manifest() {
        let dir = tmpdir("assign");
        std::fs::write(dir.join("mine.pt"), zip_bytes()).unwrap();
        std::fs::write(
            dir.join(MANIFEST),
            r#"{"note": "kept", "slots": {"illness": "other.pt"}}"#,
        )
        .unwrap();

        assert_eq!(
            assign(&dir, "cva", Some("absent.pt")).unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            assign(&dir, "../cva", Some("mine.pt")).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        assign(&dir, "cva", Some("mine.pt")).unwrap();
        assign(&dir, "activity", Some("mine.pt")).unwrap();
        let read = || -> Value {
            serde_json::from_slice(&std::fs::read(dir.join(MANIFEST)).unwrap()).unwrap()
        };
        assert_eq!(read()["slots"]["cva"], "mine.pt");
        assert_eq!(read()["note"], "kept");

        assign(&dir, "illness", None).unwrap();
        assert!(read()["slots"].get("illness").is_none());

        // deleting the file un-assigns every slot that used it
        delete(&dir, "mine.pt").unwrap();
        assert!(!dir.join("mine.pt").exists());
        assert_eq!(read()["slots"], json!({}));
        assert_eq!(
            delete(&dir, "mine.pt").unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(delete(&dir, "../x").unwrap_err().0, StatusCode::BAD_REQUEST);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
