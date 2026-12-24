//! FIPS 180-4 SHA-256 流式计算与 `SHA256SUMS.txt` 校验器。
//!
//! 本模块采用纯 Rust 零第三方依赖实现标准 SHA-256 算法，
//! 提供增量流式哈希器（[`Sha256Hasher`]）与固定缓冲区文件校验，
//! 避免对大体积安装包产生整文件内存拷贝，严格对齐全生态发布流水线的 `SHA256SUMS.txt` 校验契约。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::error::{UpdateError, UpdateResult};

/// 默认校验清单文件名（随每次 GitHub Release 上传）。
pub const CHECKSUM_MANIFEST_NAME: &str = "SHA256SUMS.txt";

/// 流式读取大文件时使用的固定缓冲区大小（64 KiB），确保峰值内存为 O(1)。
const STREAM_BUFFER_SIZE: usize = 64 * 1024;

/// FIPS 180-4 SHA-256 初始哈希向量。
const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// FIPS 180-4 SHA-256 64 轮常量表。
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// 小写十六进制查找表，用于无格式化开销的摘要编码。
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// 纯 Rust 零依赖 FIPS 180-4 SHA-256 增量流式哈希器。
///
/// 内部仅维护 64 字节单块栈缓冲与 32 字节摘要状态，可分片写入任意长度数据而无需整块拷贝。
#[derive(Debug, Clone)]
pub struct Sha256Hasher {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    /// 创建初始化为空输入的 SHA-256 流式哈希器。
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: H0,
            block: [0u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    /// 增量输入任意长度的字节切片，完整 64 字节块直接就地压缩，零额外堆分配。
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        // 先补齐上次残留的不完整 64 字节块
        if self.block_len > 0 {
            let needed = 64 - self.block_len;
            if data.len() < needed {
                self.block[self.block_len..self.block_len + data.len()].copy_from_slice(data);
                self.block_len += data.len();
                return;
            }
            self.block[self.block_len..64].copy_from_slice(&data[..needed]);
            compress_block(&mut self.state, &self.block);
            self.block_len = 0;
            data = &data[needed..];
        }

        // 直接遍历完整 64 字节分块
        let (chunks, remainder) = data.as_chunks::<64>();
        for chunk in chunks {
            compress_block(&mut self.state, chunk);
        }

        if !remainder.is_empty() {
            self.block[..remainder.len()].copy_from_slice(remainder);
            self.block_len = remainder.len();
        }
    }

    /// 结束输入并返回 32 字节原始 SHA-256 摘要。
    #[must_use]
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;

        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            compress_block(&mut self.state, &self.block);
            self.block_len = 0;
        }

        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        compress_block(&mut self.state, &self.block);

        let mut digest = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    /// 结束输入并返回 64 位小写十六进制 SHA-256 摘要字符串。
    #[must_use]
    pub fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            out.push(HEX_LOWER[(byte >> 4) as usize] as char);
            out.push(HEX_LOWER[(byte & 0x0f) as usize] as char);
        }
        out
    }
}

/// 对单个 64 字节分块执行 FIPS 180-4 SHA-256 压缩变换。
#[inline]
fn compress_block(h: &mut [u32; 8], chunk: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            chunk[i * 4],
            chunk[i * 4 + 1],
            chunk[i * 4 + 2],
            chunk[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

/// 纯 Rust 零依赖 FIPS 180-4 SHA-256 计算，返回 64 位小写十六进制摘要（零额外整块拷贝）。
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// 从任意 [`Read`] 输入流按 64 KiB 固定缓冲区流式计算 SHA-256 摘要与读取字节总数。
pub fn sha256_reader<R: Read>(mut reader: R) -> io::Result<(String, u64)> {
    let mut hasher = Sha256Hasher::new();
    let mut buf = vec![0u8; STREAM_BUFFER_SIZE];
    let mut total = 0u64;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total = total.saturating_add(n as u64);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok((hasher.finalize_hex(), total))
}

/// 以流式固定缓冲读取本地文件，返回 `(小写 SHA-256 十六进制摘要, 文件字节数)`。
pub fn sha256_file_and_len(path: &Path) -> UpdateResult<(String, u64)> {
    let file = File::open(path)?;
    Ok(sha256_reader(file)?)
}

/// 以流式固定缓冲读取本地文件并返回 64 位小写十六进制 SHA-256 摘要。
pub fn sha256_file(path: &Path) -> UpdateResult<String> {
    Ok(sha256_file_and_len(path)?.0)
}

/// 解析标准 `SHA256SUMS.txt` 清单。
///
/// 兼容 `sha256sum` 的双空格、`*filename` 二进制标记、`./filename` 相对前缀、
/// 注释行（`#`）与大小写十六进制摘要。
#[must_use]
pub fn parse_sha256sums(content: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let filename = rest.trim().trim_start_matches('*').trim_start_matches("./");
        if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) && !filename.is_empty() {
            map.insert(filename.to_string(), hash.to_ascii_lowercase());
        }
    }
    map
}

/// 校验字节内容的 SHA-256 是否与预期十六进制摘要完全一致。
pub fn verify_sha256(asset: &str, bytes: &[u8], expected_hex: &str) -> UpdateResult<String> {
    let actual = sha256_hex(bytes);
    verify_digest(asset, actual, expected_hex)
}

/// 内部通用摘要比对辅助函数。
fn verify_digest(asset: &str, actual: String, expected_hex: &str) -> UpdateResult<String> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        return Err(UpdateError::ChecksumMismatch {
            asset: asset.to_string(),
            expected,
            actual,
        });
    }
    Ok(actual)
}

/// SHA-256 完整性校验器，封装摘要计算、清单解析与资产校验契约。
#[derive(Debug, Default, Clone, Copy)]
pub struct ChecksumVerifier;

impl ChecksumVerifier {
    /// 计算字节切片的小写 SHA-256 十六进制摘要。
    #[must_use]
    pub fn compute_hex(bytes: &[u8]) -> String {
        sha256_hex(bytes)
    }

    /// 解析 `SHA256SUMS.txt` 文本为 `资产名 -> 小写 SHA-256` 映射表。
    #[must_use]
    pub fn parse_manifest(content: &str) -> BTreeMap<String, String> {
        parse_sha256sums(content)
    }

    /// 校验内存字节与指定十六进制摘要是否一致。
    pub fn verify_bytes(asset: &str, bytes: &[u8], expected_hex: &str) -> UpdateResult<String> {
        verify_sha256(asset, bytes, expected_hex)
    }

    /// 在 `SHA256SUMS.txt` 清单中查找目标资产的预期摘要并执行校验。
    pub fn verify_against_manifest(
        asset: &str,
        bytes: &[u8],
        manifest_content: &str,
    ) -> UpdateResult<String> {
        let entries = Self::parse_manifest(manifest_content);
        let expected = entries
            .get(asset)
            .ok_or_else(|| UpdateError::MissingChecksum(asset.to_string()))?;
        Self::verify_bytes(asset, bytes, expected)
    }

    /// 以 O(1) 固定内存流式读取本地文件并校验其 SHA-256 摘要。
    pub fn verify_file(asset: &str, path: &Path, expected_hex: &str) -> UpdateResult<String> {
        let actual = sha256_file(path)?;
        verify_digest(asset, actual, expected_hex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn streaming_hasher_matches_one_shot_across_block_boundaries() {
        // 覆盖 0、55、56、63、64、65、127、128 及多缓冲区长度的块边界填充逻辑
        let lengths = [
            0usize, 1, 3, 55, 56, 57, 63, 64, 65, 119, 120, 127, 128, 129, 70_000,
        ];
        for len in lengths {
            let data: Vec<u8> = (0..len).map(|i| ((i * 31 + 17) & 0xff) as u8).collect();
            let one_shot = sha256_hex(&data);

            // 按非对齐奇偶分片增量喂入
            let mut hasher = Sha256Hasher::new();
            let mut offset = 0;
            let chunk_sizes = [1usize, 7, 13, 64, 63, 129, 4096];
            let mut idx = 0;
            while offset < data.len() {
                let step = chunk_sizes[idx % chunk_sizes.len()].min(data.len() - offset);
                hasher.update(&data[offset..offset + step]);
                offset += step;
                idx += 1;
            }
            assert_eq!(hasher.finalize_hex(), one_shot, "mismatch at len={len}");

            // 验证 sha256_reader 流式计算与总字节数统计
            let (reader_hash, reader_len) = sha256_reader(Cursor::new(&data)).unwrap();
            assert_eq!(reader_hash, one_shot, "reader mismatch at len={len}");
            assert_eq!(reader_len, len as u64);
        }
    }

    #[test]
    fn nist_fips_180_4_standard_vectors_match() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56 字节边界：触发双块填充路径
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_reader_retries_on_interrupted_io() {
        struct InterruptedReader<'a> {
            data: &'a [u8],
            pos: usize,
            interrupted_once: bool,
        }

        impl Read for InterruptedReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted_once {
                    self.interrupted_once = true;
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "simulated eintr",
                    ));
                }
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = buf.len().min(self.data.len() - self.pos).min(5);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        let payload = b"streaming-checksum-interrupted-retry-payload";
        let reader = InterruptedReader {
            data: payload,
            pos: 0,
            interrupted_once: false,
        };
        let (digest, len) = sha256_reader(reader).unwrap();
        assert_eq!(digest, sha256_hex(payload));
        assert_eq!(len, payload.len() as u64);
    }
}
