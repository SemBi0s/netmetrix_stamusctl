//! Embeds the optional IEEE MA-L registry (`data/oui.csv`) as
//! `$OUT_DIR/oui.csv.zst`: `HEX,Organization` lines, zstd-compressed.
//! Without the CSV the output is empty and MAC vendor lookup is disabled.

#[path = "src/oui/ieee.rs"]
mod ieee;

use std::path::Path;

fn main() {
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("oui.csv.zst");
    let src = Path::new("data/oui.csv");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/oui/ieee.rs");
    if src.exists() {
        println!("cargo:rerun-if-changed=data/oui.csv");
    } else {
        // Picks up the CSV once it is dropped in, without rerunning each build.
        println!("cargo:rerun-if-changed=data");
    }
    let bytes = match std::fs::read(src) {
        Ok(raw) => {
            let text = String::from_utf8_lossy(&raw);
            let mut compact = String::new();
            for (k, name) in ieee::parse_ieee_csv(&text) {
                compact.push_str(&format!("{k:06X},{}\n", name.replace('\n', " ")));
            }
            zstd::encode_all(compact.as_bytes(), 19).expect("zstd")
        }
        Err(_) => Vec::new(),
    };
    std::fs::write(out, bytes).unwrap();
}
