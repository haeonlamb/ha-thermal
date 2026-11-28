//! Atomic JSON persistence under /data (write to a uniquely named temp file in the same folder,
//! fsync, rename). Runtime state that fails to parse is moved aside (`<file>.bad-<ts>`), never
//! overwritten silently.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A persistence failure.
#[derive(Debug, thiserror::Error)]
pub enum PersistError {
    /// Reading, writing or renaming a file failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        #[source]
        source: std::io::Error,
    },
    /// The value could not be serialised.
    #[error("{}: {source}", path.display())]
    Json {
        /// The file.
        path: PathBuf,
        /// The cause.
        #[source]
        source: serde_json::Error,
    },
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> PersistError + '_ {
    move |source| PersistError::Io { path: path.to_path_buf(), source }
}

/// A temp file next to `path`, unique per process and write (concurrent writers never share one).
fn temp_path(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.tmp-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)))
}

/// Write JSON atomically (temp file, fsync, rename).
pub fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<(), PersistError> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(io(d))?;
    }
    let body = serde_json::to_string_pretty(v).map_err(|source| PersistError::Json { path: path.to_path_buf(), source })?;
    let tmp = temp_path(path);
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(body.as_bytes())?;
        f.sync_all()
    });
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io(path)(e));
    }
    Ok(())
}

/// Read an import file (config folder, optional); None if missing or unreadable (logged).
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let s = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&s) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!("ignoring unreadable {}: {e}", path.display());
            None
        }
    }
}

/// What reading a runtime state file found.
#[derive(Debug, PartialEq)]
pub enum Load<T> {
    /// No file (first start).
    Missing,
    /// The file's value.
    Loaded(T),
    /// The file existed but could not be read or parsed; it was moved aside.
    Unreadable,
}

impl<T> Load<T> {
    /// The value, if one was loaded.
    pub fn ok(self) -> Option<T> {
        match self {
            Load::Loaded(v) => Some(v),
            Load::Missing | Load::Unreadable => None,
        }
    }
}

/// Read a runtime state file under /data. A file that cannot be read or parsed is renamed to
/// `<file>.bad-<now>` (kept for inspection) and reported as an error, so the caller's next write
/// cannot overwrite the unreadable original; the caller decides how to continue (defaults, or
/// fail closed).
pub fn load_state<T: DeserializeOwned>(path: &Path, now: i64) -> Load<T> {
    let parsed = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Load::Missing,
        Err(e) => Err(e.to_string()),
        Ok(s) => serde_json::from_str(&s).map_err(|e| e.to_string()),
    };
    match parsed {
        Ok(v) => Load::Loaded(v),
        Err(e) => {
            tracing::error!("{} is unreadable ({e})", path.display());
            quarantine(path, now);
            Load::Unreadable
        }
    }
}

/// Move an unreadable state file aside as `<file>.bad-<ts>`.
fn quarantine(path: &Path, ts: i64) {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let bad = path.with_file_name(format!("{name}.bad-{ts}"));
    match std::fs::rename(path, &bad) {
        Ok(()) => tracing::error!("kept the unreadable file as {}", bad.display()),
        Err(e) => tracing::error!("could not move {} aside: {e}", path.display()),
    }
}

/// Append one JSON line, rotating the file to `<name>.1` when it exceeds `max_bytes`.
pub fn append_jsonl<T: Serialize>(path: &Path, v: &T, max_bytes: u64) -> Result<(), PersistError> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(io(d))?;
    }
    if std::fs::metadata(path).map(|m| m.len() > max_bytes).unwrap_or(false) {
        let _ = std::fs::rename(path, path.with_extension("jsonl.1"));
    }
    let line = serde_json::to_string(v).map_err(|source| PersistError::Json { path: path.to_path_buf(), source })?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(io(path))?;
    writeln!(f, "{line}").map_err(io(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hat-persist-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn atomic_roundtrip() {
        let d = dir("roundtrip");
        let p = d.join("x.json");
        write_json(&p, &serde_json::json!({"a": 1})).unwrap();
        let v: serde_json::Value = read_json(&p).unwrap();
        assert_eq!(v["a"], 1);
        assert!(std::fs::read_dir(&d).unwrap().count() == 1, "no temp file left behind");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn concurrent_writers_never_share_a_temp_file() {
        let d = dir("concurrent");
        let p = d.join("timeline.json");
        std::thread::scope(|s| {
            for t in 0..4 {
                let p = &p;
                s.spawn(move || {
                    for k in 0..50 {
                        write_json(p, &serde_json::json!({"writer": t, "k": k, "pad": "x".repeat(4096)})).unwrap();
                    }
                });
            }
        });
        let v: serde_json::Value = read_json(&p).expect("a complete document");
        assert_eq!(v["k"], 49);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "no temp file left behind");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn unreadable_state_is_moved_aside_not_overwritten() {
        let d = dir("quarantine");
        let p = d.join("state.json");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(&p, "{ not json").unwrap();
        assert_eq!(load_state::<serde_json::Value>(&p, 1_800_000_000), Load::Unreadable);
        assert!(!p.exists());
        let bad = d.join("state.json.bad-1800000000");
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{ not json", "original kept for inspection");
        assert_eq!(load_state::<serde_json::Value>(&p, 1_800_000_001), Load::Missing, "moved aside");
        let _ = std::fs::remove_dir_all(d);
    }
}
