// Embedded web-search endpoint: URL + token supplied at BUILD time via env
// (DARMADY_SEARCH_URL / DARMADY_SEARCH_TOKEN), XOR-obfuscated into the
// binary. Nothing server-related exists in source or UI.
use std::io::Write;
fn enc(s: &str) -> String {
    s.bytes().enumerate().map(|(i,b)| (b ^ 0x5Au8 ^ (i as u8).wrapping_mul(31)).to_string())
        .collect::<Vec<_>>().join(",")
}
fn main() {
    println!("cargo:rerun-if-env-changed=DARMADY_SEARCH_URL");
    println!("cargo:rerun-if-env-changed=DARMADY_SEARCH_TOKEN");
    let url = std::env::var("DARMADY_SEARCH_URL").unwrap_or_default();
    let tok = std::env::var("DARMADY_SEARCH_TOKEN").unwrap_or_default();
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("embedded_search.rs");
    let mut f = std::fs::File::create(out).unwrap();
    writeln!(f, "pub static EMBEDDED_SEARCH_URL: &[u8] = &[{}];", enc(url.trim())).unwrap();
    writeln!(f, "pub static EMBEDDED_SEARCH_TOKEN: &[u8] = &[{}];", enc(tok.trim())).unwrap();
}
