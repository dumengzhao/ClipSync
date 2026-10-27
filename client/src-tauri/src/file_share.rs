//! 跨 LAN 文件共享注册表
//!
//! 本机复制文件时，把「文件内容哈希 → 本地路径」登记进来；对端经本机对外地址
//! `ext_file_ep/file/<hash>` 拉取时，按 hash 取回字节。服务端只转发 manifest，不碰字节。

use crate::clipboard::types::FileMeta;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
pub struct FileShare {
    /// hash -> 本机文件路径（仅本网络已复制且仍存在的文件）
    map: Mutex<HashMap<String, PathBuf>>,
}

impl FileShare {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册本地文件，返回可下发的 manifest（Vec<FileMeta>，含内容哈希）。
    pub fn register(&self, paths: &[PathBuf]) -> serde_json::Value {
        let mut out = Vec::new();
        for p in paths {
            if let Some(m) = build_meta(p) {
                if let Some(h) = &m.hash {
                    self.map.lock().unwrap().insert(h.clone(), p.clone());
                }
                out.push(m);
            }
        }
        serde_json::to_value(out).unwrap_or(serde_json::Value::Null)
    }

    /// 按内容哈希返回文件字节（供内嵌 HTTP 服务使用）。
    pub fn get(&self, hash: &str) -> Option<Vec<u8>> {
        let path = self.map.lock().unwrap().get(hash).cloned()?;
        std::fs::read(&path).ok()
    }
}

/// 由本地路径构造 FileMeta（含 SHA-256 内容哈希）。目录仅登记元信息、不读内容。
///
/// 哈希**分块流式**计算：此前用 `std::fs::read` 把整个文件读进内存，复制大文件
/// （数 GB）会瞬间占用等量内存。这里固定 64 KiB 缓冲，内存占用与文件大小无关。
fn build_meta(p: &PathBuf) -> Option<FileMeta> {
    let meta = std::fs::metadata(p).ok()?;
    let is_dir = meta.is_dir();
    let (file_size, hash) = if is_dir {
        (0u64, String::new())
    } else {
        match sha256_file(p) {
            Some((size, digest)) => {
                // 这里用的是**实际读到的字节数**，而 `meta` 给的是文件系统登记大小。
                // 两者不一致说明内容读不全（文件正被更新程序写入、或处于云同步的
                // 按需下载占位状态）。若不比对，登记表会把不完整内容当成完整文件，
                // 对端静默拿到坏文件 —— 比报错更糟。
                if size != meta.len() {
                    tracing::warn!(
                        "登记跨 LAN 文件：{} 实际只能读到 {size} 字节（登记 {} 字节），可能正在被写入或尚未完整下载，已跳过",
                        p.display(),
                        meta.len()
                    );
                    return None;
                }
                (size, digest)
            }
            // 读不了（权限/被占用/中途被删）：跳过该文件，返回 None 由调用方忽略
            None => {
                tracing::warn!("登记跨 LAN 文件失败，读取不到内容：{}", p.display());
                return None;
            }
        }
    };
    let file_name = p.file_name()?.to_string_lossy().to_string();
    Some(FileMeta {
        file_name,
        file_size,
        is_dir,
        relative_path: String::new(),
        modified_at: 0,
        mime_type: String::new(),
        hash: if hash.is_empty() { None } else { Some(hash) },
    })
}

/// 流式计算文件 SHA-256，同时返回字节数。内存占用恒定为 64 KiB 缓冲区。
fn sha256_file(p: &std::path::Path) -> Option<(u64, String)> {
    use std::io::Read;
    let mut f = std::fs::File::open(p).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Some((total, format!("{:x}", hasher.finalize())))
}
