//! 把 assets/*.b64 中内嵌的兜底字体解码到 OUT_DIR，供 src/main.rs 用
//! include_bytes! 静态嵌入。仓库只保存 base64 文本，避免额外的二进制副本，
//! 也让 Windows/Linux CI 无需额外的解码步骤即可直接 cargo build。

use std::env;
use std::fs;
use std::path::PathBuf;

#[allow(clippy::chunks_exact_to_as_chunks)] // as_chunks 尚未稳定
fn decode_b64(input: &str) -> Result<Vec<u8>, String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let trimmed = input.trim_end();
    let pad = trimmed.bytes().rev().take_while(|&b| b == b'=').count();
    let body = trimmed.trim_end_matches('=');
    let mut values = Vec::with_capacity(body.len());
    for b in body.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        let v = TABLE
            .iter()
            .position(|&c| c == b)
            .ok_or_else(|| format!("非法 base64 字符: {}", b as char))?;
        values.push(v as u8);
    }
    if pad > 2 || (values.len() + pad) % 4 != 0 {
        return Err("base64 长度或填充不合法".into());
    }
    let mut out = Vec::with_capacity(values.len() / 4 * 3 - pad);
    for chunk in values.chunks_exact(4) {
        let n = ((chunk[0] as u32) << 18)
            | ((chunk[1] as u32) << 12)
            | ((chunk[2] as u32) << 6)
            | (chunk[3] as u32);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    for name in ["DejaVuSans.ttf", "DejaVuSans-Bold.ttf"] {
        let src = manifest.join("assets").join(format!("{name}.b64"));
        println!("cargo:rerun-if-changed={}", src.display());
        let encoded =
            fs::read_to_string(&src).unwrap_or_else(|e| panic!("读取 {} 失败: {e}", src.display()));
        let bytes =
            decode_b64(&encoded).unwrap_or_else(|e| panic!("解码 {} 失败: {e}", src.display()));
        if bytes.len() < 1024 {
            panic!("解码后的 {} 过小（{} 字节）", name, bytes.len());
        }
        fs::write(out_dir.join(name), bytes).unwrap_or_else(|e| panic!("写出 {name} 失败: {e}"));
    }
}
