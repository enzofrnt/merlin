//! Zero-dependency `port.json` manifest writer and JSON serializer shared by
//! live runs (`BENCHMARK_PORT_MANIFEST` / `BENCHMARK_METRICS_DIR`), `--port-info`,
//! and `--port-prepare`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u64 = 1;
pub const MAX_MANIFEST_BYTES: usize = 65_536;
const MAX_VALUE_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonVal {
    Str(String),
    Int(i64),
    Uint(u64),
    Bool(bool),
}

#[derive(Debug, Clone, Default)]
pub struct PrepPayload {
    pub state: &'static str,
    pub shaders_total: Option<u64>,
    pub shaders_ready: Option<u64>,
    pub shaders_unsupported: Option<u64>,
    pub pipelines_total: Option<u64>,
    pub pipelines_ready: Option<u64>,
    pub pipelines_failed: Option<u64>,
    pub pipelines_unsupported: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct PortSnapshot {
    pub version: String,
    pub commit: Option<String>,
    pub settings: BTreeMap<String, JsonVal>,
    pub info: BTreeMap<String, JsonVal>,
    pub preparation: Option<PrepPayload>,
}

pub fn port_version() -> String {
    let raw = option_env!("MERLIN_VERSION")
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .trim();
    raw.strip_prefix('v').unwrap_or(raw).to_owned()
}

pub fn port_commit() -> Option<String> {
    option_env!("MERLIN_COMMIT")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Drops values that resemble paths, user names, addresses, env refs, control
/// characters, or strings over 64 characters so no PII enters manifests or stdout.
pub fn safe_value(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    let b = v.as_bytes();
    let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    let env_ref = v.matches('%').count() >= 2;
    let unsafe_val = v.contains('\\')
        || v.contains('/')
        || v.contains('@')
        || v.contains("://")
        || v.starts_with('~')
        || drive
        || env_ref
        || v.chars().count() > MAX_VALUE_CHARS
        || v.chars().any(char::is_control);
    (!unsafe_val).then(|| v.to_owned())
}

fn push_val(out: &mut String, val: &JsonVal) -> bool {
    use std::fmt::Write;
    match val {
        JsonVal::Str(s) => {
            let Some(clean) = safe_value(s) else {
                return false;
            };
            out.push('"');
            out.push_str(&escape_json(&clean));
            out.push('"');
        }
        JsonVal::Int(n) => {
            let _ = write!(out, "{n}");
        }
        JsonVal::Uint(n) => {
            let _ = write!(out, "{n}");
        }
        JsonVal::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
    }
    true
}

fn push_map(out: &mut String, map: &BTreeMap<String, JsonVal>) {
    out.push('{');
    let mut first = true;
    for (k, v) in map {
        if !valid_key(k) {
            continue;
        }
        if let JsonVal::Str(s) = v
            && safe_value(s).is_none()
        {
            continue;
        }
        if !first {
            out.push(',');
        }
        first = false;
        out.push('"');
        out.push_str(&escape_json(k));
        out.push_str("\":");
        let _ = push_val(out, v);
    }
    out.push('}');
}

pub fn push_prep_json(out: &mut String, prep: &PrepPayload) {
    use std::fmt::Write;
    out.push_str("{\"state\":\"");
    out.push_str(&escape_json(prep.state));
    out.push('"');
    for (name, val) in [
        ("shaders_total", prep.shaders_total),
        ("shaders_ready", prep.shaders_ready),
        ("shaders_unsupported", prep.shaders_unsupported),
        ("pipelines_total", prep.pipelines_total),
        ("pipelines_ready", prep.pipelines_ready),
        ("pipelines_failed", prep.pipelines_failed),
        ("pipelines_unsupported", prep.pipelines_unsupported),
    ] {
        if let Some(n) = val {
            let _ = write!(out, ",\"{name}\":{n}");
        }
    }
    out.push('}');
}

/// Formats a `PortSnapshot` as a single-line UTF-8 JSON object.
pub fn to_json_line(snap: &PortSnapshot) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(512);
    let _ = write!(
        &mut out,
        "{{\"schema_version\":{SCHEMA_VERSION},\"port\":\"merlin\",\"version\":\"{}\"",
        escape_json(&snap.version)
    );
    if let Some(commit) = snap.commit.as_deref().and_then(safe_value) {
        let _ = write!(&mut out, ",\"commit\":\"{}\"", escape_json(&commit));
    }
    out.push_str(",\"settings\":");
    push_map(&mut out, &snap.settings);
    if !snap.info.is_empty() {
        out.push_str(",\"info\":");
        push_map(&mut out, &snap.info);
    }
    if let Some(prep) = &snap.preparation {
        out.push_str(",\"preparation\":");
        push_prep_json(&mut out, prep);
    }
    out.push('}');
    out
}

/// Formats a `--port-prepare` progress line containing only `schema_version` and `preparation`.
pub fn prep_progress_line(prep: &PrepPayload) -> String {
    let mut out = String::with_capacity(256);
    out.push_str("{\"schema_version\":1,\"preparation\":");
    push_prep_json(&mut out, prep);
    out.push('}');
    out
}

/// Resolves the target path for `port.json`:
/// `BENCHMARK_PORT_MANIFEST` if set and non-empty, else `<BENCHMARK_METRICS_DIR>/port.json`.
pub fn resolve_manifest_path(
    manifest_env: Option<&str>,
    metrics_dir_env: Option<&str>,
) -> Option<PathBuf> {
    if let Some(p) = manifest_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(p));
    }
    metrics_dir_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|d| PathBuf::from(d).join("port.json"))
}

fn write_atomic_no_symlink(path: &Path, body: &str) -> std::io::Result<()> {
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "port.json exceeds 64 KiB cap",
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to write port.json through a symlink",
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, body.as_bytes())?;
    let res = std::fs::rename(&tmp, path);
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Writes `port.json` if `BENCHMARK_PORT_MANIFEST` or `BENCHMARK_METRICS_DIR` is set.
pub fn write_if_requested(snap: &PortSnapshot) {
    let manifest_env = std::env::var("BENCHMARK_PORT_MANIFEST").ok();
    let metrics_env = std::env::var("BENCHMARK_METRICS_DIR").ok();
    let Some(path) = resolve_manifest_path(manifest_env.as_deref(), metrics_env.as_deref()) else {
        return;
    };
    let line = to_json_line(snap);
    match write_atomic_no_symlink(&path, &line) {
        Ok(()) => tracing::info!(path = %path.display(), bytes = line.len(), "port manifest: wrote port.json"),
        Err(e) => tracing::warn!(path = %path.display(), error = %e, "port manifest: failed to write port.json"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_paths_secrets_and_control_chars() {
        assert_eq!(safe_value("series-x"), Some("series-x".into()));
        assert_eq!(safe_value("2560x1440"), Some("2560x1440".into()));
        assert_eq!(safe_value(r"C:\Users\alice\game"), None);
        assert_eq!(safe_value("/home/alice"), None);
        assert_eq!(safe_value("user@example.com"), None);
        assert_eq!(safe_value("https://example.com"), None);
        assert_eq!(safe_value("%LOCALAPPDATA%"), None);
        assert_eq!(safe_value("D:foo"), None);
        assert_eq!(safe_value("~/secret"), None);
        assert_eq!(safe_value("bad\nval"), None);
        assert_eq!(safe_value(&"a".repeat(65)), None);
        assert!(valid_key("frame_generation"));
        assert!(valid_key("warmup.state"));
        assert!(!valid_key("bad key"));
        assert!(!valid_key(""));
    }

    #[test]
    fn manifest_path_precedence_and_json_line() {
        assert_eq!(
            resolve_manifest_path(Some(r"D:\out\custom.json"), Some(r"D:\metrics")),
            Some(PathBuf::from(r"D:\out\custom.json"))
        );
        assert_eq!(
            resolve_manifest_path(Some("   "), Some(r"D:\metrics")),
            Some(PathBuf::from(r"D:\metrics\port.json"))
        );
        assert_eq!(resolve_manifest_path(None, None), None);

        let mut settings = BTreeMap::new();
        settings.insert("console".into(), JsonVal::Str("series-x".into()));
        settings.insert("frame_generation".into(), JsonVal::Bool(false));
        settings.insert("leaked_path".into(), JsonVal::Str(r"C:\secret\file".into()));
        let mut info = BTreeMap::new();
        info.insert("build_id".into(), JsonVal::Str("b99f876b".into()));
        let snap = PortSnapshot {
            version: "0.0.3".into(),
            commit: Some("2e46d768".into()),
            settings,
            info,
            preparation: Some(PrepPayload {
                state: "empty",
                ..PrepPayload::default()
            }),
        };
        let line = to_json_line(&snap);
        assert!(!line.contains('\n'));
        assert!(!line.contains("leaked_path"));
        assert!(line.contains("\"schema_version\":1"));
        assert!(line.contains("\"port\":\"merlin\""));
        assert!(line.contains("\"version\":\"0.0.3\""));
        assert!(line.contains("\"commit\":\"2e46d768\""));
        assert!(line.contains("\"console\":\"series-x\""));
        assert!(line.contains("\"preparation\":{\"state\":\"empty\"}"));
    }
}
