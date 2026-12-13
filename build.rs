//! Embeds the pinned `BradleyFarquharson/cohere-metal` commit SHA from
//! `swift/vibo-cohere-helper/Package.swift` as `COHERE_METAL_REV` so Vibo's
//! in-app Local Mode auto-setup always exports weights matching the bundled
//! Swift Metal helper without duplicating the revision string.

use std::fs;
use std::path::Path;

fn main() {
    let manifest_path = Path::new("swift/vibo-cohere-helper/Package.swift");
    println!("cargo:rerun-if-changed={}", manifest_path.display());

    let contents = fs::read_to_string(manifest_path).unwrap_or_else(|err| {
        panic!("Failed to read {}: {err}", manifest_path.display());
    });

    let rev = parse_cohere_metal_rev(&contents).unwrap_or_else(|| {
        panic!(
            "Failed to parse pinned cohere-metal revision from {}",
            manifest_path.display()
        );
    });

    println!("cargo:rustc-env=COHERE_METAL_REV={rev}");
}

fn parse_cohere_metal_rev(contents: &str) -> Option<String> {
    let mut in_pkg = false;
    for line in contents.lines() {
        if line.contains("cohere-metal.git") {
            in_pkg = true;
        }
        if in_pkg
            && let Some((_, rest)) = line.split_once("revision:")
            && let Some(first_quote) = rest.find('"')
        {
            let after = &rest[first_quote + 1..];
            if let Some(end_quote) = after.find('"') {
                let sha = &after[..end_quote];
                if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(sha.to_string());
                }
            }
        }
        if in_pkg && line.contains(')') {
            in_pkg = false;
        }
    }
    None
}
