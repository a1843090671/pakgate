// SPDX-License-Identifier: MIT
// 旧格式扩展：tar / tar.gz / tar.bz2 / tar.xz / tar.zst / tar.lz4 与单文件压缩流。
// 由任务卡 TODO-002 实现。
//
// 本文件自包含：不引用 ops.rs 里的任何类型或函数，接线留到 Step 2。

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;

use crate::error::{NegError, NegResult};

/// 本模块支持的旧格式种类。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExtraKind {
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
    TarLz4,
    Gz,
    Bz2,
    Xz,
    Zst,
    Lz4,
}

impl ExtraKind {
    /// 用于错误信息与界面显示的短名。
    pub fn name(self) -> &'static str {
        match self {
            ExtraKind::Tar => "tar",
            ExtraKind::TarGz => "tar.gz",
            ExtraKind::TarBz2 => "tar.bz2",
            ExtraKind::TarXz => "tar.xz",
            ExtraKind::TarZst => "tar.zst",
            ExtraKind::TarLz4 => "tar.lz4",
            ExtraKind::Gz => "gz",
            ExtraKind::Bz2 => "bz2",
            ExtraKind::Xz => "xz",
            ExtraKind::Zst => "zst",
            ExtraKind::Lz4 => "lz4",
        }
    }
}

/// 解 tar 家族与单文件压缩流；out 目录已经由调用方建好且为空。
/// 返回 (文件数, 目录数)。
pub fn unpack_extra(
    src: &Path,
    kind: ExtraKind,
    out: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<(u64, u64)> {
    progress(0, 1);

    let result = unpack_inner(src, kind, out);

    match result {
        Ok(()) => {
            progress(1, 1);
            Ok(count_tree(out))
        }
        Err(e) => Err(NegError::Io(format!("解压 {} 失败：{e}", kind.name()))),
    }
}

/// 真正的解压动作，统一用 io::Result，方便在外层统一包装成 NegError::Io。
fn unpack_inner(src: &Path, kind: ExtraKind, out: &Path) -> io::Result<()> {
    match kind {
        ExtraKind::Tar => {
            let f = File::open(src)?;
            unpack_tar(tar::Archive::new(f), out)
        }
        ExtraKind::TarGz => {
            let f = File::open(src)?;
            unpack_tar(tar::Archive::new(flate2::read::GzDecoder::new(f)), out)
        }
        ExtraKind::TarBz2 => {
            let f = File::open(src)?;
            unpack_tar(tar::Archive::new(bzip2::read::BzDecoder::new(f)), out)
        }
        ExtraKind::TarZst => {
            let f = File::open(src)?;
            unpack_tar(tar::Archive::new(zstd::stream::read::Decoder::new(f)?), out)
        }
        ExtraKind::TarLz4 => {
            let f = File::open(src)?;
            unpack_tar(
                tar::Archive::new(lz4_flex::frame::FrameDecoder::new(f)),
                out,
            )
        }
        // lzma-rs 只有读写式接口，没有流式 Read 解码器：先落到临时文件再解 tar。
        ExtraKind::TarXz => unpack_xz_tar(src, out),
        // 同上：先落到临时文件，再拷成单个输出文件。
        ExtraKind::Xz => unpack_xz_single(src, out),
        ExtraKind::Gz => {
            let f = File::open(src)?;
            unpack_single(src, out, flate2::read::GzDecoder::new(f))
        }
        ExtraKind::Bz2 => {
            let f = File::open(src)?;
            unpack_single(src, out, bzip2::read::BzDecoder::new(f))
        }
        ExtraKind::Zst => {
            let f = File::open(src)?;
            unpack_single(src, out, zstd::stream::read::Decoder::new(f)?)
        }
        ExtraKind::Lz4 => {
            let f = File::open(src)?;
            unpack_single(src, out, lz4_flex::frame::FrameDecoder::new(f))
        }
    }
}

/// 逐条目解 tar：按声明大小和条目数记账，超限即中止（防压缩炸弹）。
fn unpack_tar<R: Read>(mut archive: tar::Archive<R>, out: &Path) -> io::Result<()> {
    for entry in archive.entries()? {
        let mut entry = entry?;
        crate::ops::budget_entry_io()?;
        crate::ops::budget_bytes_io(entry.size())?;
        // unpack_in 自己会拒绝越界路径；返回 false 表示跳过
        entry.unpack_in(out)?;
    }
    Ok(())
}

/// 单文件压缩流：解成一个文件放进 out。
fn unpack_single(src: &Path, out: &Path, mut reader: impl Read) -> io::Result<()> {
    let dst = out.join(out_name(src));
    let writer = File::create(&dst)?;
    let mut writer = Limited::new(writer);
    io::copy(&mut reader, &mut writer)?;
    writer.flush()
}

/// 带预算的写包装：每写一块就记账，超限返回错误。
struct Limited<W> {
    inner: W,
}

impl<W> Limited<W> {
    fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<W: Write> Write for Limited<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        crate::ops::budget_bytes_io(buf.len() as u64)?;
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// tar.xz：先解压到 out 下的临时文件，再解 tar，最后无论成败都删掉临时文件。
fn unpack_xz_tar(src: &Path, out: &Path) -> io::Result<()> {
    let tmp = xz_temp_path(out);
    let result = xz_to_temp(src, &tmp).and_then(|_| {
        let f = File::open(&tmp)?;
        unpack_tar(tar::Archive::new(f), out)
    });
    let _ = std::fs::remove_file(&tmp);
    result
}

/// 单文件 .xz：先解压到临时文件，再拷成输出文件，最后删掉临时文件。
fn unpack_xz_single(src: &Path, out: &Path) -> io::Result<()> {
    let tmp = xz_temp_path(out);
    let result = xz_to_temp(src, &tmp).and_then(|_| {
        let mut reader = File::open(&tmp)?;
        let dst = out.join(out_name(src));
        let mut writer = File::create(&dst)?;
        io::copy(&mut reader, &mut writer)?;
        writer.flush()
    });
    let _ = std::fs::remove_file(&tmp);
    result
}

/// 临时文件路径：out/.pakgate-xz-<进程id>.tmp
fn xz_temp_path(out: &Path) -> std::path::PathBuf {
    out.join(format!(".pakgate-xz-{}.tmp", std::process::id()))
}

/// 把 src 按 xz 解压写入 tmp。
fn xz_to_temp(src: &Path, tmp: &Path) -> io::Result<()> {
    let mut reader = BufReader::new(File::open(src)?);
    let writer = File::create(tmp)?;
    let mut writer = Limited::new(writer);
    // lzma_rs 的错误类型未必实现 Display，用 Debug 格式化避免编译问题。
    lzma_rs::xz_decompress(&mut reader, &mut writer)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
    writer.flush()
}

/// 输出文件名 = src 文件名去掉最后一个扩展名；为空就兜底 "output"。
fn out_name(src: &Path) -> String {
    let raw = src.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let stem = match raw.rfind('.') {
        Some(i) => &raw[..i],
        None => raw,
    };
    if stem.is_empty() {
        "output".to_string()
    } else {
        stem.to_string()
    }
}

/// 递归统计目录树里的 (文件数, 目录数)。
fn count_tree(root: &Path) -> (u64, u64) {
    let mut files: u64 = 0;
    let mut dirs: u64 = 0;

    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return (0, 0),
    };

    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            dirs += 1;
            let (sub_files, sub_dirs) = count_tree(&entry.path());
            files += sub_files;
            dirs += sub_dirs;
        } else {
            files += 1;
        }
    }

    (files, dirs)
}
