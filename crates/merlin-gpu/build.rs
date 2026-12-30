//! Compiles D3D12 Memory Allocator and the layer's two C functions over it (`d3d12ma/`), for
//! `src/texheap.rs`, encodes `src/pipeline/known-variants.txt` into `OUT_DIR/known-variants.bin`,
//! and compiles `src/char_graph/char_graph.hlsl` into `OUT_DIR/trunk.dxil` and `OUT_DIR/wide.dxil`.
//! Only a Windows target has D3D12.

use std::path::{Path, PathBuf};

const STAGES: [&str; 8] = [
    "vertex",
    "pixel",
    "domain",
    "hull",
    "geometry",
    "compute",
    "amplification",
    "mesh",
];

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if !s.len().is_multiple_of(2) {
        return Err(format!("odd hex length: {}", s.len()));
    }
    let bytes = s.as_bytes();
    let nibble = |b: u8| -> Result<u8, String> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(format!("invalid hex digit: {}", b as char)),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Ok(out)
}

fn compile_known_variants(root: &Path, out_dir: &Path) {
    let src = root.join("src").join("pipeline").join("known-variants.txt");
    println!("cargo:rerun-if-changed=src/pipeline/known-variants.txt");
    let text = std::fs::read_to_string(&src)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", src.display()));
    let mut bin = Vec::with_capacity(text.len() / 2);
    bin.extend_from_slice(b"VICPSOS1");
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let lineno = idx + 1;
        let (shaders_str, state_str) = line
            .split_once('|')
            .unwrap_or_else(|| panic!("known-variants.txt:{lineno}: missing '|' separator"));
        let mut body = Vec::new();
        let shader_items: Vec<&str> = shaders_str
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let scount: u8 = shader_items
            .len()
            .try_into()
            .unwrap_or_else(|_| panic!("known-variants.txt:{lineno}: too many shaders"));
        body.push(scount);
        for item in shader_items {
            let (stage_name, hash_hex) = item
                .split_once(':')
                .unwrap_or_else(|| panic!("known-variants.txt:{lineno}: bad shader entry '{item}'"));
            let stage_idx = STAGES
                .iter()
                .position(|&s| s == stage_name.trim())
                .unwrap_or_else(|| panic!("known-variants.txt:{lineno}: unknown stage '{stage_name}'"))
                as u8;
            let hash = u64::from_str_radix(hash_hex.trim(), 16)
                .unwrap_or_else(|e| panic!("known-variants.txt:{lineno}: bad hash '{hash_hex}': {e}"));
            body.push(stage_idx);
            body.extend_from_slice(&hash.to_le_bytes());
        }
        let state_str = state_str.trim();
        if state_str == "none" {
            body.push(0);
        } else {
            body.push(1);
            if state_str != "empty" {
                for entry in state_str.split(';') {
                    let entry = entry.trim();
                    if entry.is_empty() {
                        continue;
                    }
                    let (kind_str, hex_str) = entry
                        .split_once(':')
                        .unwrap_or_else(|| panic!("known-variants.txt:{lineno}: bad subobject '{entry}'"));
                    let kind: u32 = kind_str
                        .trim()
                        .parse()
                        .unwrap_or_else(|e| panic!("known-variants.txt:{lineno}: bad kind '{kind_str}': {e}"));
                    let data = hex_decode(hex_str.trim())
                        .unwrap_or_else(|e| panic!("known-variants.txt:{lineno}: bad hex: {e}"));
                    body.extend_from_slice(&kind.to_le_bytes());
                    body.extend_from_slice(&(data.len() as u32).to_le_bytes());
                    body.extend_from_slice(&data);
                }
            }
        }
        bin.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bin.extend_from_slice(&body);
    }
    let dst = out_dir.join("known-variants.bin");
    std::fs::write(&dst, &bin)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", dst.display()));
}

fn find_dxc() -> PathBuf {
    if let Some(named) = std::env::var_os("DXC").filter(|d| !d.is_empty()) {
        return named.into();
    }
    #[cfg(windows)]
    {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("dxc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        found.sort();
        if let Some(newest) = found.pop() {
            return newest;
        }
    }
    "dxc".into()
}

fn compile_char_graph_shaders(root: &Path, out_dir: &Path, is_windows: bool) {
    println!("cargo:rerun-if-changed=src/char_graph/char_graph.hlsl");
    println!("cargo:rerun-if-env-changed=DXC");
    if !is_windows {
        for name in ["trunk.dxil", "wide.dxil"] {
            std::fs::write(out_dir.join(name), []).expect("write placeholder dxil");
        }
        return;
    }
    let src = root.join("src").join("char_graph").join("char_graph.hlsl");
    let dxc = find_dxc();
    for (entry, out_name) in [("trunk_main", "trunk.dxil"), ("wide_main", "wide.dxil")] {
        let dst = out_dir.join(out_name);
        let part = out_dir.join(format!("{out_name}.part"));
        let status = std::process::Command::new(&dxc)
            .args([
                "-nologo",
                "-T",
                "cs_6_2",
                "-E",
                entry,
                "-HV",
                "2021",
                "-enable-16bit-types",
                "-O3",
                "-Qstrip_reflect",
                "-Qstrip_debug",
            ])
            .arg(&src)
            .arg("-Fo")
            .arg(&part)
            .output()
            .unwrap_or_else(|e| panic!("dxc ({}) did not start: {e}; set DXC", dxc.display()));
        if !status.status.success() {
            panic!(
                "dxc failed compiling {} ({entry}):\n{}",
                src.display(),
                String::from_utf8_lossy(&status.stderr)
            );
        }
        std::fs::rename(&part, &dst)
            .unwrap_or_else(|e| panic!("failed to rename {} -> {}: {e}", part.display(), dst.display()));
    }
}

fn main() {
    println!("cargo:rerun-if-changed=d3d12ma");
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    compile_known_variants(&root, &out_dir);
    let is_windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    compile_char_graph_shaders(&root, &out_dir, is_windows);
    // The build the F9 panel names (`overlay/perf.rs`), so a bug report can say
    // which build it saw: the tag the checkout is at, with -dirty for local
    // changes (`git describe`); MERLIN_RELEASE_VERSION for a build whose sources
    // have no git (a release zip); and nothing, read as "source", otherwise.
    // A rebuild picks up a new tag: cargo watches .git/HEAD, not the tags.
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs/heads");
    println!("cargo:rerun-if-changed=../../.git/refs/tags");
    println!("cargo:rerun-if-changed=../../.git/packed-refs");
    println!("cargo:rerun-if-env-changed=MERLIN_RELEASE_VERSION");
    let version = std::env::var("MERLIN_RELEASE_VERSION")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            let out = std::process::Command::new("git")
                .args(["describe", "--tags", "--always", "--dirty"])
                .current_dir(&root)
                .output()
                .ok()?;
            (out.status.success())
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                .filter(|v| !v.is_empty())
        });
    if let Some(version) = version {
        println!("cargo:rustc-env=MERLIN_VERSION={version}");
    }
    if !is_windows {
        return;
    }
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .flag_if_supported("/O2")
        .flag_if_supported("/arch:AVX2")
        .include("d3d12ma")
        .file("d3d12ma/D3D12MemAlloc.cpp")
        .file("d3d12ma/shim.cpp")
        .warnings(false)
        .compile("merlin_d3d12ma");
    cc::Build::new()
        .file("d3d12ma/seh_guard.c")
        .warnings(false)
        .compile("merlin_seh_guard");
}
