//! E1027（P2D）：pack を O_DIRECT で読む（ページキャッシュを通さない）。
//!
//! 観測（E926〜E928 の W6）：asia2 で pack を 1 走行 約 4GB 読むと、asia2（3.8GB）のページキャッシュから PG の
//! データが追い出され、書き込み（承認）が asia 295→504〜580ms に遅れた。一方で asia の巡回の 3・4 日目は
//! +35〜40%（asia1 のディスクは 2 日目から最後まで EBS の上限 125MB/秒に張り付いている、E1026）。
//! → asia2 の blob サービスが pack を読むときだけ O_DIRECT にして、PG のキャッシュに触れずに 2 台目のディスクを使う。
//! `ISUREAL_IMAGE_PACK_DIRECT=1`（既定は無効＝従来の pread）。開けなければ従来の pread に戻る。
//! 撤回は env を外して blob を再起動。pack は不変なので、読みの内容は従来と同じ。
use std::alloc::{Layout, alloc, dealloc};
use std::fs::File;
use std::path::Path;

use bytes::Bytes;

/// O_DIRECT の位置・長さ・領域の境界（EBS の論理ブロックは 512 か 4096。4096 ならどちらでも満たす）
const ALIGN: usize = 4096;

/// 境界をそろえた領域（Bytes の持ち主）。len は pread で書かれた範囲だけ
struct Aligned {
    ptr: *mut u8,
    layout: Layout,
    len: usize,
}

// 読み終えた後は書き込まない
unsafe impl Send for Aligned {}
unsafe impl Sync for Aligned {}

impl AsRef<[u8]> for Aligned {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: 0..len は pread が書いた範囲で、領域は drop まで生きている
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Aligned {
    fn drop(&mut self) {
        // SAFETY: alloc と同じ layout で 1 回だけ返す
        unsafe { dealloc(self.ptr, self.layout) }
    }
}

pub(super) fn enabled() -> bool {
    std::env::var("ISUREAL_IMAGE_PACK_DIRECT").is_ok_and(|value| value == "1")
}

/// pack を O_DIRECT で開く（Linux だけ。ほかの OS・対応しないファイルシステムでは Err）
#[cfg(target_os = "linux")]
pub(super) fn open(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn open(_path: &Path) -> std::io::Result<File> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// 読む範囲を境界へ広げる。戻り値は（読み始めの位置, 範囲の先頭までの余り, 確保する長さ）
fn aligned_span(offset: u64, len: usize) -> (u64, usize, usize) {
    let start = offset - offset % ALIGN as u64;
    let head = (offset - start) as usize;
    let capacity = (head + len).div_ceil(ALIGN) * ALIGN;
    (start, head, capacity)
}

/// `file`（O_DIRECT で開いたもの）の offset から len バイトを返す。足りなければ EOF のエラー
pub(super) fn read(file: &File, len: usize, offset: u64) -> std::io::Result<Bytes> {
    use std::io::{Error, ErrorKind};
    use std::os::fd::AsRawFd;
    if len == 0 {
        return Ok(Bytes::new());
    }
    let (start, head, capacity) = aligned_span(offset, len);
    let need = head + len;
    let layout =
        Layout::from_size_align(capacity, ALIGN).map_err(|_| Error::from(ErrorKind::InvalidInput))?;
    // SAFETY: capacity は 0 でない（len > 0）
    let ptr = unsafe { alloc(layout) };
    if ptr.is_null() {
        return Err(Error::from(ErrorKind::OutOfMemory));
    }
    let mut owner = Aligned {
        ptr,
        layout,
        len: 0,
    };
    let mut filled = 0usize;
    while filled < need {
        let Ok(at) = libc::off_t::try_from(start + filled as u64) else {
            return Err(Error::from(ErrorKind::InvalidInput));
        };
        // SAFETY: 書き込み先は確保した領域の filled..capacity の内側だけ
        let read = unsafe {
            libc::pread(
                file.as_raw_fd(),
                owner.ptr.add(filled).cast::<libc::c_void>(),
                capacity - filled,
                at,
            )
        };
        match read {
            0 => return Err(Error::from(ErrorKind::UnexpectedEof)),
            n if n < 0 => {
                let err = Error::last_os_error();
                if err.kind() != ErrorKind::Interrupted {
                    return Err(err);
                }
            }
            n => {
                filled += n as usize;
                // 境界に満たない読みはファイルの終わりだけ。そこで足りなければ続きは無い
                if filled < need && !filled.is_multiple_of(ALIGN) {
                    return Err(Error::from(ErrorKind::UnexpectedEof));
                }
            }
        }
    }
    owner.len = filled;
    Ok(Bytes::from_owner(owner).slice(head..need))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_span_covers_the_range_with_block_boundaries() {
        assert_eq!(aligned_span(0, 1), (0, 0, 4096));
        assert_eq!(aligned_span(4095, 2), (0, 4095, 8192));
        assert_eq!(aligned_span(4096, 4096), (4096, 0, 4096));
        assert_eq!(aligned_span(10_000, 70_000), (8192, 1808, 73_728));
    }

    // tmpfs など O_DIRECT を受けない場所では開けないので、その場合は読みの確認を省く（本番は ext4）
    #[cfg(target_os = "linux")]
    #[test]
    fn direct_read_returns_the_same_bytes_as_the_file() {
        let path = std::env::temp_dir().join(format!("isureal-direct-{}", std::process::id()));
        let body: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &body).unwrap();
        if let Ok(file) = open(&path) {
            assert_eq!(read(&file, 70_000, 12_345).unwrap()[..], body[12_345..82_345]);
            assert_eq!(read(&file, 1, 0).unwrap()[..], body[..1]);
            // ファイルの終わり（境界に満たない最後のブロック）まで
            assert_eq!(read(&file, 5, 199_995).unwrap()[..], body[199_995..]);
            assert_eq!(read(&file, 0, 5).unwrap().len(), 0);
            let err = read(&file, 10, 199_995).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        }
        std::fs::remove_file(&path).unwrap();
    }
}
