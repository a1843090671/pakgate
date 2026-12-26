use std::fs::{self, File, OpenOptions};
use std::collections::HashSet;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use lz4_flex::frame::FrameDecoder;
use rayon::prelude::*;
#[cfg(feature = "legacy")]
use unrar::Archive;
#[cfg(feature = "legacy")]
use zip::ZipArchive;

use crate::crypto::{KeystreamReader, KeystreamWriter};
use crate::error::{NegError, NegResult};
use crate::format::{self, Key};

/// 文件夹归档的魔数：门里装的是这套自定义的目录镜像
const ARCHIVE_MAGIC: [u8; 8] = *b"NGARCH01";

/// 自解压门末尾的标记：启动器 + 密文 + 24 字节尾注
const SFX_MAGIC: [u8; 8] = *b"NGSEng01";
const SFX_FOOTER_LEN: u64 = 64;

/// 单文件自解压的体积上限：超过这个数，Windows 加载器会拒绝运行这个 exe。
/// 超限时自动拆成「小启动器 + .negdata 数据文件」。
pub const MAX_SFX_SELF: u64 = 1500 * 1024 * 1024;

/// 拆分模式的数据文件后缀
pub const DATA_SUFFIX: &str = "negdata";

/// 单次解包允许写入的条目数上限：防「极小文件海量刷屏」型压缩炸弹。
pub const LIMIT_ENTRIES: u64 = 200_000;
/// 写盘时给系统留的余量，别把盘写到一个字节不剩。
const DISK_RESERVE: u64 = 64 * 1024 * 1024;

static WRITTEN_BYTES: AtomicU64 = AtomicU64::new(0);
static WRITTEN_ENTRIES: AtomicU64 = AtomicU64::new(0);
static BYTE_LIMIT: AtomicU64 = AtomicU64::new(u64::MAX);

/// 查询目录所在磁盘的可用字节数；非 Windows 拿不到就返回 None（不设字节上限）。
#[cfg(windows)]
fn disk_free(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            lpdirectoryname: *const u16,
            lpfreebytesavailabletocaller: *mut u64,
            lptotalnumberofbytes: *mut u64,
            lptotalnumberoffreebytes: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok != 0 { Some(free) } else { None }
}

#[cfg(not(windows))]
fn disk_free(dir: &Path) -> Option<u64> {
    let _ = dir;
    None
}

/// 从输出位置往上找最近的已存在目录，取所在磁盘的可用空间（减一点余量）当字节预算。
fn free_space_for(out: &Path) -> u64 {
    let abs;
    let mut p = if out.is_absolute() {
        out
    } else {
        abs = std::env::current_dir()
            .map(|d| d.join(out))
            .unwrap_or_else(|_| out.to_path_buf());
        &abs
    };
    loop {
        if p.is_dir() {
            if let Some(free) = disk_free(p) {
                return free.saturating_sub(DISK_RESERVE);
            }
            break;
        }
        match p.parent() {
            Some(parent) => p = parent,
            None => break,
        }
    }
    u64::MAX
}

/// 每次解包开始前清零预算，并按目标磁盘的剩余空间定字节上限。
fn budget_reset(out: &Path) {
    WRITTEN_BYTES.store(0, Ordering::Relaxed);
    WRITTEN_ENTRIES.store(0, Ordering::Relaxed);
    BYTE_LIMIT.store(free_space_for(out), Ordering::Relaxed);
}

fn limit_message() -> String {
    format!(
        "包异常：解压条目数超过上限（{} 万个），疑似压缩炸弹，已中止",
        LIMIT_ENTRIES / 10_000
    )
}

fn space_message() -> String {
    let gib = BYTE_LIMIT.load(Ordering::Relaxed) >> 30;
    format!("磁盘空间不足：解压内容超过可用空间（{gib} GiB），已中止并清理")
}

/// 记一笔写出的字节数；返回 false 表示已超过可用空间。
fn budget_bytes(n: u64) -> bool {
    let prev = WRITTEN_BYTES.fetch_add(n, Ordering::Relaxed);
    prev.saturating_add(n) <= BYTE_LIMIT.load(Ordering::Relaxed)
}

/// 记一个条目；返回 false 表示条目数已超限。
fn budget_entry() -> bool {
    let prev = WRITTEN_ENTRIES.fetch_add(1, Ordering::Relaxed);
    prev.saturating_add(1) <= LIMIT_ENTRIES
}

/// 供 legacy_extra 用的 io::Result 版本。
pub(crate) fn budget_bytes_io(n: u64) -> io::Result<()> {
    if budget_bytes(n) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::Other, space_message()))
    }
}

/// 供 legacy_extra 用的 io::Result 版本。
pub(crate) fn budget_entry_io() -> io::Result<()> {
    if budget_entry() {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::Other, limit_message()))
    }
}

/// 兜底校验：树里实际落盘的大小/条目数超限就报错（给无法逐块计数的格式用）。
fn check_tree_budget(root: &Path) -> NegResult<()> {
    fn walk(dir: &Path, bytes: &mut u64, entries: &mut u64) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                *entries += 1;
                let p = e.path();
                if p.is_dir() {
                    walk(&p, bytes, entries);
                } else if let Ok(m) = e.metadata() {
                    *bytes = bytes.saturating_add(m.len());
                }
            }
        }
    }
    let mut bytes = 0u64;
    let mut entries = 0u64;
    walk(root, &mut bytes, &mut entries);
    if entries > LIMIT_ENTRIES {
        return Err(NegError::Io(limit_message()));
    }
    if bytes > BYTE_LIMIT.load(Ordering::Relaxed) {
        return Err(NegError::Io(space_message()));
    }
    Ok(())
}

pub struct Entry {
    /// 归档里的名字（相对路径），统一用 / 分隔
    pub rel: String,
    pub dir: bool,
    pub size: u64,
    /// 磁盘上的真实路径；多选打包时各项来自不同目录，不能再靠 root 拼
    pub src: Option<PathBuf>,
}

pub struct PackInfo {
    pub engine: PathBuf,
    /// 大包拆分时，数据单独放在这个文件里
    pub data_file: Option<PathBuf>,
    /// 上锁模式才有钥匙
    pub key_file: Option<PathBuf>,
    /// 是否上锁（需要钥匙）
    pub locked: bool,
    pub size: u64,
    pub plain_size: u64,
    pub files: u64,
    pub dirs: u64,
    pub is_dir: bool,
    pub is_sfx: bool,
    pub is_lz4: bool,
    pub password: bool,
}

pub struct UnpackInfo {
    pub out: PathBuf,
    pub files: u64,
    pub dirs: u64,
    pub is_dir: bool,
}

fn io_err(context: &str, e: io::Error) -> NegError {
    NegError::Io(format!("{context}：{e}"))
}

/// 大缓冲拷贝：比 std::io::copy 的 8KB 循环少两个数量级的系统调用。
fn copy_big<R: Read, W: Write>(input: &mut R, output: &mut W) -> io::Result<u64> {
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        budget_bytes_io(n as u64)?;
        output.write_all(&buf[..n])?;
        total += n as u64;
    }
}

/// 尾注标记：这扇门锁着，必须用钥匙才能打开
const FOOTER_LOCKED: u32 = 1 << 0;
/// 尾注标记：数据段是 LZ4 压缩流
const FOOTER_LZ4: u32 = 1 << 1;
/// 尾注标记：不上锁，但设了密码
const FOOTER_PASSWORD: u32 = 1 << 2;
/// 尾注标记：数据段是极速模式的分块 LZ4
const FOOTER_CHUNKED: u32 = 1 << 3;
/// 尾注标记：分块内容是 zstd
const FOOTER_ZSTD: u32 = 1 << 4;

/// 门的尾注信息
pub struct SfxInfo {
    /// 数据段的起点
    pub offset: u64,
    /// 数据段的长度
    pub len: u64,
    /// 是否加密（需要钥匙）
    pub locked: bool,
    /// 数据段是否经过 LZ4 压缩
    pub lz4: bool,
    /// 数据段是否是极速模式的分块 LZ4
    pub chunked: bool,
    /// 分块内容是 zstd（体积更小）
    pub zstd: bool,
    /// 是否设了密码（无钥匙包也会有）
    pub password: bool,
    pub iter: u32,
    pub salt: [u8; 16],
    pub check: [u8; 16],
}

/// 检测一个文件是不是自解压门；是则返回尾注信息。
pub fn sfx_info(path: &Path) -> Option<SfxInfo> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() < SFX_FOOTER_LEN {
        return None;
    }
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::End(-(SFX_FOOTER_LEN as i64))).ok()?;
    let mut buf = [0u8; SFX_FOOTER_LEN as usize];
    file.read_exact(&mut buf).ok()?;
    if buf[56..64] != SFX_MAGIC {
        return None;
    }
    let offset = u64::from_be_bytes(buf[0..8].try_into().ok()?);
    let len = u64::from_be_bytes(buf[8..16].try_into().ok()?);
    let flags = u32::from_be_bytes(buf[16..20].try_into().ok()?);
    let iter = u32::from_be_bytes(buf[20..24].try_into().ok()?);
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&buf[24..40]);
    let mut check = [0u8; 16];
    check.copy_from_slice(&buf[40..56]);
    // 三段的长度必须严丝合缝，防止把普通 exe 误认成门
    // （拆分模式下数据文件从 0 开始，所以不再要求 offset > 0）
    if offset.saturating_add(len).saturating_add(SFX_FOOTER_LEN) != meta.len() {
        return None;
    }
    Some(SfxInfo {
        offset,
        len,
        locked: flags & FOOTER_LOCKED != 0,
        lz4: flags & FOOTER_LZ4 != 0,
        chunked: flags & FOOTER_CHUNKED != 0,
        zstd: flags & FOOTER_ZSTD != 0,
        password: flags & FOOTER_PASSWORD != 0,
        iter,
        salt,
        check,
    })
}

/// 找出一个可见文件背后的真实数据位置：
/// - 单文件门：就是它自己
/// - 拆分模式的小启动器：同目录的 .negdata
pub fn resolve_package(path: &Path) -> Option<PathBuf> {
    if sfx_info(path).is_some() {
        return Some(path.to_path_buf());
    }
    let data = path.with_extension(DATA_SUFFIX);
    if data.exists() && sfx_info(&data).is_some() {
        return Some(data);
    }
    None
}

/// 读出并校验一把钥匙。
pub fn read_key(path: &Path) -> NegResult<Key> {
    let bytes = fs::read(path).map_err(|_| NegError::NoKey)?;
    Key::parse(&bytes)
}

/// 打包：给出 key_file 就是「上锁的门」，不给就是「双击即开的压缩包」。
/// 压缩算法固定为分块并行 LZ4，不提供其它选项。
pub fn pack(
    src: &Path,
    engine: &Path,
    key_file: Option<&Path>,
    password: Option<&str>,
    sfx: bool,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<PackInfo> {
    pack_sources(
        &[src.to_path_buf()],
        engine,
        key_file,
        password,
        sfx,
        progress,
    )
}

/// 多选打包：一次拖进来的几个文件 / 文件夹打成一个包。
/// 每一项在归档里占一个顶层名字，所以解出来是一个装着它们的文件夹。
pub fn pack_sources(
    sources: &[PathBuf],
    engine: &Path,
    key_file: Option<&Path>,
    password: Option<&str>,
    sfx: bool,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<PackInfo> {
    let locked = key_file.is_some();
    if !locked && !sfx {
        return Err(NegError::Io(
            "不带钥匙的包必须是可双击的门（否则没有东西能识别它）".into(),
        ));
    }
    let first = sources
        .first()
        .ok_or_else(|| NegError::Io("还没有选择要打包的文件或文件夹".into()))?;
    for src in sources {
        if engine == src.as_path() || key_file == Some(src.as_path()) {
            return Err(NegError::Io("输出路径与源路径相同，请换个位置".into()));
        }
    }

    // 单个源沿用老规矩；多个源一律走归档
    let (root, entries, as_archive, plain_len) = if sources.len() == 1 {
        let src = first.as_path();
        let meta = fs::metadata(src)
            .map_err(|_| NegError::Io(format!("找不到要打包的：{}", src.display())))?;
        if meta.is_dir() {
            (src.to_path_buf(), collect_dir(src)?, true, 0)
        } else if !meta.is_file() {
            return Err(NegError::Io("这个类型不支持打包".into()));
        } else if locked {
            // 上锁的单文件不套归档：数据段就是文件本身
            (src.to_path_buf(), Vec::new(), false, meta.len())
        } else {
            let name = name_of(src)?;
            let parent = src.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
            (
                parent,
                vec![Entry {
                    rel: name,
                    dir: false,
                    size: meta.len(),
                    src: Some(src.to_path_buf()),
                }],
                true,
                0,
            )
        }
    } else {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for src in sources {
            let meta = fs::metadata(src)
                .map_err(|_| NegError::Io(format!("找不到要打包的：{}", src.display())))?;
            let name = name_of(src)?;
            if !seen.insert(name.clone()) {
                return Err(NegError::Io(format!(
                    "有两个同名的「{name}」，先改个名再一起打包"
                )));
            }
            if meta.is_dir() {
                entries.push(Entry {
                    rel: name.clone(),
                    dir: true,
                    size: 0,
                    src: Some(src.clone()),
                });
                walk_into(src, &name, &mut entries)?;
            } else if meta.is_file() {
                entries.push(Entry {
                    rel: name,
                    dir: false,
                    size: meta.len(),
                    src: Some(src.clone()),
                });
            } else {
                return Err(NegError::Io(format!(
                    "这个类型不支持打包：{}",
                    src.display()
                )));
            }
        }
        entries.sort_by(|a, b| a.rel.cmp(&b.rel));
        let parent = first.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
        (parent, entries, true, 0)
    };

    let mut flags = 0u32;
    if password.is_some() {
        flags |= format::FLAG_PASSWORD;
    }
    if as_archive {
        flags |= format::FLAG_DIR;
    }
    // 打包固定走分块并行 LZ4：压和解都用满 CPU
    flags |= format::FLAG_LZ4 | format::FLAG_CHUNKED;

    // 有密码就从密码派生种子，没密码就真随机
    let (seed, salt, iter) = match password {
        Some(pw) => {
            let mut salt = [0u8; 16];
            getrandom::getrandom(&mut salt)
                .map_err(|e| NegError::Io(format!("随机数不可用：{e}")))?;
            let iter = format::DEFAULT_ITER;
            (format::derive_seed(pw, &salt, iter), salt, iter)
        }
        None => {
            let mut seed = [0u8; 32];
            getrandom::getrandom(&mut seed)
                .map_err(|e| NegError::Io(format!("随机数不可用：{e}")))?;
            (seed, [0u8; 16], 0u32)
        }
    };
    let check = format::check_of(&seed);

    let total = if as_archive {
        archive_size(&entries)
    } else {
        plain_len
    };
    let files = if as_archive {
        entries.iter().filter(|e| !e.dir).count() as u64
    } else {
        1
    };
    let dirs = if as_archive {
        entries.iter().filter(|e| e.dir).count() as u64
    } else {
        0
    };

    // 大包必须拆：exe 超过约 2GB 时 Windows 会拒绝加载
    let split = sfx && total > MAX_SFX_SELF;
    let data_path = if split {
        engine.with_extension(DATA_SUFFIX)
    } else {
        engine.to_path_buf()
    };

    let written = (|| -> NegResult<(Option<[u8; 32]>, u64)> {
        // 自解压门先铺一层「只读启动器」当门脸
        let (mut fout, offset) = if sfx {
            let launcher = opener_exe()?;
            if launcher == engine {
                return Err(NegError::Io("不能把门写回程序自己".into()));
            }
            fs::copy(&launcher, engine)
                .map_err(|e| io_err(&format!("复制启动器失败 {}", engine.display()), e))?;
            if split {
                // 数据装不进 exe：单独放 .negdata，exe 只留启动器
                let file = File::create(&data_path).map_err(|e| {
                    io_err(&format!("创建数据文件失败 {}", data_path.display()), e)
                })?;
                (BufWriter::with_capacity(1 << 20, file), 0u64)
            } else {
                let offset = fs::metadata(engine)
                    .map_err(|e| io_err("读取启动器大小失败", e))?
                    .len();
                let file = OpenOptions::new()
                    .append(true)
                    .open(engine)
                    .map_err(|e| io_err(&format!("打开解压器失败 {}", engine.display()), e))?;
                (BufWriter::with_capacity(1 << 20, file), offset)
            }
        } else {
            let file = File::create(engine)
                .map_err(|e| io_err(&format!("创建解压器失败 {}", engine.display()), e))?;
            (BufWriter::with_capacity(1 << 20, file), 0u64)
        };

        // 有锁，或者不上锁但设了密码：都要加密数据段
        let (mut fout, data_size, digest) = if locked || password.is_some() {
            let block = format::DEFAULT_BLOCK as usize;
            let mut writer = KeystreamWriter::new(fout, seed, block, total, |_, _| {});
            write_body(&mut writer, &root, as_archive, &entries, total, progress)?;
            let (fout, digest, size) = writer.finish().map_err(|e| io_err("收尾失败", e))?;
            (fout, size, Some(digest))
        } else {
            let size = write_plain_body(&mut fout, &root, &entries, total, progress)?;
            (fout, size, None)
        };

        if sfx {
            let mut footer_flags = FOOTER_LZ4 | FOOTER_CHUNKED;
            if locked {
                footer_flags |= FOOTER_LOCKED;
            }
            if !locked && password.is_some() {
                footer_flags |= FOOTER_PASSWORD;
            }
            fout.write_all(&offset.to_be_bytes())
                .map_err(|e| io_err("写入尾注失败", e))?;
            fout.write_all(&data_size.to_be_bytes())
                .map_err(|e| io_err("写入尾注失败", e))?;
            fout.write_all(&footer_flags.to_be_bytes())
                .map_err(|e| io_err("写入尾注失败", e))?;
            fout.write_all(&iter.to_be_bytes())
                .map_err(|e| io_err("写入尾注失败", e))?;
            fout.write_all(&salt)
                .map_err(|e| io_err("写入尾注失败", e))?;
            fout.write_all(&check)
                .map_err(|e| io_err("写入尾注失败", e))?;
            fout.write_all(&SFX_MAGIC)
                .map_err(|e| io_err("写入尾注失败", e))?;
        }
        fout.flush().map_err(|e| io_err("写入失败", e))?;
        Ok((digest, data_size))
    })();

    let (digest, data_size) = match written {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_file(engine);
            if split {
                let _ = fs::remove_file(&data_path);
            }
            return Err(e);
        }
    };

    // 上锁模式才写钥匙；密码模式下钥匙里不留明文种子
    if let Some(key_path) = key_file {
        let stored_seed = if password.is_some() { [0u8; 32] } else { seed };
        let key = Key {
            flags,
            block_size: format::DEFAULT_BLOCK,
            size: data_size,
            iter,
            salt,
            check,
            seed: stored_seed,
            digest: digest.ok_or_else(|| NegError::Io("内部错误：缺少校验值".into()))?,
            plain_size: total,
        };
        let bytes = key
            .to_bytes()
            .map_err(|e| NegError::Io(format!("生成钥匙失败：{e}")))?;
        fs::write(key_path, bytes).map_err(|e| NegError::Io(format!("写入钥匙失败：{e}")))?;
    }

    Ok(PackInfo {
        engine: engine.to_path_buf(),
        data_file: if split { Some(data_path.clone()) } else { None },
        key_file: key_file.map(|p| p.to_path_buf()),
        locked,
        size: data_size,
        plain_size: total,
        files,
        dirs,
        is_dir: as_archive,
        is_sfx: sfx,
        is_lz4: true,
        password: password.is_some(),
    })
}

/// 极速模式的分块大小：每块独立压，不跨块引用。
const FAST_CHUNK: usize = 4 * 1024 * 1024;
/// 一次并行压多少块。
const FAST_BATCH: usize = 8;
/// 分块格式里每块的头部：压缩后长度 + 原始长度，各 4 字节。
const CHUNK_HEADER: usize = 8;

struct ChunkBuf {
    plain: Vec<u8>,
    plain_len: usize,
    comp: Vec<u8>,
    comp_len: usize,
}

fn new_chunk_bufs() -> Vec<ChunkBuf> {
    let cap = lz4_flex::block::get_maximum_output_size(FAST_CHUNK);
    (0..FAST_BATCH)
        .map(|_| ChunkBuf {
            plain: vec![0u8; FAST_CHUNK],
            comp: vec![0u8; cap],
            plain_len: 0,
            comp_len: 0,
        })
        .collect()
}

/// 交给后台线程的一批块。
enum EncodeJob {
    Batch { bufs: Vec<ChunkBuf>, count: usize },
    Done,
}

/// 一批块多线程并行压，压不动（反而变大）的块记成原文直存。
fn compress_batch(bufs: &mut [ChunkBuf], count: usize) -> io::Result<()> {
    bufs[..count]
        .par_iter_mut()
        .try_for_each(|c| -> io::Result<()> {
            let n = c.plain_len;
            let src = &c.plain[..n];
            let clen = lz4_flex::block::compress_into(src, &mut c.comp)
                .map_err(|e| io::Error::other(format!("压缩失败：{e}")))?;
            // 压不动就别硬压：直接用原文更省
            c.comp_len = if clen >= n { 0 } else { clen };
            Ok(())
        })
}

/// 按顺序写出「[压缩后长度][原始长度][数据]」。
fn write_encoded<W: Write>(inner: &mut W, bufs: &[ChunkBuf], count: usize) -> io::Result<()> {
    for c in &bufs[..count] {
        inner.write_all(&(c.comp_len as u32).to_be_bytes())?;
        inner.write_all(&(c.plain_len as u32).to_be_bytes())?;
        if c.comp_len == 0 {
            inner.write_all(&c.plain[..c.plain_len])?;
        } else {
            inner.write_all(&c.comp[..c.comp_len])?;
        }
    }
    Ok(())
}

/// 极速模式的编码器：明文按块攒，攒满一批就交给后台线程并行压、按顺序写出，
/// 主线程拿另一套缓冲继续读源文件，读盘 / 压缩 / 写盘三段重叠跑。
/// 每块都从零开始压，所以块之间互不依赖，压和解都能拆开并行。
struct ChunkEncoder {
    tx: Option<std::sync::mpsc::Sender<EncodeJob>>,
    free: std::sync::mpsc::Receiver<Vec<ChunkBuf>>,
    bufs: Vec<ChunkBuf>,
    filled: usize,
    /// 是否已经多备了一套缓冲用来和后台线程重叠
    grew: bool,
}

impl ChunkEncoder {
    /// 把当前这套缓冲交给后台线程；返回时 bufs 为空。
    fn hand_off(&mut self, count: usize) -> io::Result<()> {
        let bufs = std::mem::take(&mut self.bufs);
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "编码器已收尾"))?;
        tx.send(EncodeJob::Batch { bufs, count })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "压缩写盘线程已退出"))
    }

    /// 拿下一套可以往里写的缓冲：第一套现分配，之后等后台线程把用完的还回来。
    fn next_set(&mut self) -> io::Result<Vec<ChunkBuf>> {
        if !self.grew {
            self.grew = true;
            return Ok(new_chunk_bufs());
        }
        self.free
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "压缩写盘线程已退出"))
    }

    /// 收尾：把最后不满一批的块也压出去，然后通知后台线程退出。
    fn finish(&mut self) -> io::Result<()> {
        let mut last = self.filled;
        if last < FAST_BATCH && self.bufs[last].plain_len > 0 {
            last += 1;
        }
        if last > 0 {
            self.hand_off(last)?;
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(EncodeJob::Done);
        }
        Ok(())
    }
}

impl Write for ChunkEncoder {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut rest = data;
        while !rest.is_empty() {
            let idx = self.filled;
            let start = self.bufs[idx].plain_len;
            let take = (FAST_CHUNK - start).min(rest.len());
            self.bufs[idx].plain[start..start + take].copy_from_slice(&rest[..take]);
            self.bufs[idx].plain_len += take;
            rest = &rest[take..];
            if self.bufs[idx].plain_len == FAST_CHUNK {
                self.filled += 1;
                if self.filled == FAST_BATCH {
                    self.hand_off(FAST_BATCH)?;
                    self.bufs = self.next_set()?;
                    self.filled = 0;
                }
            }
        }
        Ok(data.len())
    }

    /// 这里不提前压：块不压满就压会在流里留下碎块，等收尾一起处理。
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 跑完整条分块并行编码管线：produce 在主线程把明文灌进编码器，
/// 压缩和落盘在后台线程完成，两边靠两套缓冲重叠。
fn encode_chunked<W, F>(inner: &mut W, produce: F) -> NegResult<()>
where
    W: Write + Send,
    F: FnOnce(&mut ChunkEncoder) -> NegResult<()>,
{
    std::thread::scope(|scope| {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<EncodeJob>();
        let (free_tx, free_rx) = std::sync::mpsc::channel::<Vec<ChunkBuf>>();
        let worker = scope.spawn(move || -> io::Result<()> {
            let mut result = Ok(());
            while let Ok(job) = job_rx.recv() {
                match job {
                    EncodeJob::Batch { mut bufs, count } => {
                        if let Err(e) = compress_batch(&mut bufs, count) {
                            result = Err(e);
                            break;
                        }
                        if let Err(e) = write_encoded(inner, &bufs, count) {
                            result = Err(e);
                            break;
                        }
                        for c in &mut bufs[..count] {
                            c.plain_len = 0;
                            c.comp_len = 0;
                        }
                        // 主线程收尾后会把空闲缓冲的接收端丢掉，这里送不回去不算错：
                        // 队列里可能还有它最后交过来的尾块要写，得接着干完
                        let _ = free_tx.send(bufs);
                    }
                    EncodeJob::Done => break,
                }
            }
            if result.is_ok() {
                result = inner.flush();
            }
            result
        });

        let mut encoder = ChunkEncoder {
            tx: Some(job_tx),
            free: free_rx,
            bufs: new_chunk_bufs(),
            filled: 0,
            grew: false,
        };
        let produced = produce(&mut encoder);
        let finished = if produced.is_ok() {
            encoder.finish().map_err(|e| io_err("压缩收尾失败", e))
        } else {
            Ok(())
        };
        drop(encoder);
        let wrote = match worker.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(io_err("压缩收尾失败", e)),
            Err(_) => Err(NegError::Io("压缩写盘线程异常退出".into())),
        };
        produced?;
        finished?;
        wrote
    })
}

/// 极速模式的解压器：一次读一批块，多线程并行还原，再按顺序喂给调用方。
struct ChunkDecoder<'a, R: Read> {
    inner: &'a mut R,
    slots: Vec<DecChunk>,
    /// 这一批里读到了几块
    ready: usize,
    /// 正在喂第几块
    cursor: usize,
    pos: usize,
    /// 真按 zstd 解，假按 LZ4 解
    zstd: bool,
}

struct DecChunk {
    comp: Vec<u8>,
    plain: Vec<u8>,
    /// 0 表示这块是原文，没压
    clen: usize,
    plen: usize,
}

impl<'a, R: Read> ChunkDecoder<'a, R> {
    fn new(inner: &'a mut R, zstd: bool) -> Self {
        let cap = lz4_flex::block::get_maximum_output_size(FAST_CHUNK);
        let slots = (0..FAST_BATCH)
            .map(|_| DecChunk {
                comp: vec![0u8; cap],
                plain: vec![0u8; FAST_CHUNK],
                clen: 0,
                plen: 0,
            })
            .collect();
        Self {
            inner,
            slots,
            ready: 0,
            cursor: 0,
            pos: 0,
            zstd,
        }
    }

    /// 读一块的头 + 数据；流正常结束返回 false。
    fn read_one(&mut self, idx: usize) -> io::Result<bool> {
        let mut hdr = [0u8; CHUNK_HEADER];
        let mut got = 0;
        while got < CHUNK_HEADER {
            let n = self.inner.read(&mut hdr[got..])?;
            if n == 0 {
                if got == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "分块头被截断",
                ));
            }
            got += n;
        }
        let clen = u32::from_be_bytes(hdr[0..4].try_into().unwrap()) as usize;
        let plen = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
        let limit = lz4_flex::block::get_maximum_output_size(FAST_CHUNK);
        // clen 为 0 表示这一块压不动，存的是原文
        if plen > FAST_CHUNK || (clen != 0 && clen > limit) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "分块长度异常"));
        }
        let n = if clen == 0 { plen } else { clen };
        let slot = &mut self.slots[idx];
        let mut got = 0;
        while got < n {
            let read = self.inner.read(&mut slot.comp[got..n])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "分块数据被截断",
                ));
            }
            got += read;
        }
        slot.clen = clen;
        slot.plen = plen;
        Ok(true)
    }

    /// 攒一批块并行解开；返回这一批的块数。
    fn fill_batch(&mut self) -> io::Result<usize> {
        let mut k = 0;
        while k < FAST_BATCH && self.read_one(k)? {
            k += 1;
        }
        let zstd = self.zstd;
        self.slots[..k]
            .par_iter_mut()
            .try_for_each(|c| -> io::Result<()> {
                if c.clen == 0 {
                    return Ok(());
                }
                if zstd {
                    #[cfg(feature = "legacy")]
                    {
                        let out = zstd::bulk::decompress(&c.comp[..c.clen], c.plen).map_err(|e| {
                            io::Error::new(io::ErrorKind::InvalidData, format!("解压失败：{e}"))
                        })?;
                        if out.len() != c.plen {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, "分块长度对不上"));
                        }
                        c.plain[..c.plen].copy_from_slice(&out);
                        return Ok(());
                    }
                    #[cfg(not(feature = "legacy"))]
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "这个版本不支持 zstd 分块包（旧版 zstd 包请用完整版）",
                        ));
                    }
                }
                let out = lz4_flex::block::decompress_into(&c.comp[..c.clen], &mut c.plain[..c.plen])
                    .map_err(|e| {
                        io::Error::new(io::ErrorKind::InvalidData, format!("解压失败：{e}"))
                    })?;
                if out != c.plen {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "分块长度对不上"));
                }
                Ok(())
            })?;
        self.ready = k;
        self.cursor = 0;
        self.pos = 0;
        Ok(k)
    }
}

impl<R: Read> Read for ChunkDecoder<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.cursor >= self.ready {
            if self.fill_batch()? == 0 {
                return Ok(0);
            }
        }
        let slot = &self.slots[self.cursor];
        // 没压过的块直接用原文那份，省一次拷贝
        let src = if slot.clen == 0 {
            &slot.comp[..slot.plen]
        } else {
            &slot.plain[..slot.plen]
        };
        let n = (slot.plen - self.pos).min(out.len());
        out[..n].copy_from_slice(&src[self.pos..self.pos + n]);
        self.pos += n;
        if self.pos == slot.plen {
            self.cursor += 1;
            self.pos = 0;
        }
        Ok(n)
    }
}

/// 后台写盘器：还原时把落盘放到另一个线程，让解密、校验、解压和写盘重叠。
/// 只对够大的文件用，小文件直接写反而更省事。
struct AsyncWriter<W: Write + Send + 'static> {
    tx: Option<std::sync::mpsc::Sender<Option<(Vec<u8>, usize)>>>,
    free: std::sync::mpsc::Receiver<Vec<u8>>,
    done: std::sync::mpsc::Receiver<(W, io::Result<()>)>,
    buf: Vec<u8>,
    fill: usize,
}

impl<W: Write + Send + 'static> AsyncWriter<W> {
    fn new(inner: W) -> Self {
        use std::sync::mpsc;
        let (tx, work_rx) = mpsc::channel::<Option<(Vec<u8>, usize)>>();
        let (free_tx, free) = mpsc::channel::<Vec<u8>>();
        let (done_tx, done) = mpsc::channel::<(W, io::Result<()>)>();
        std::thread::spawn(move || {
            let mut inner = inner;
            let mut result = Ok(());
            while let Ok(job) = work_rx.recv() {
                let Some((buf, n)) = job else { break };
                for part in buf[..n].chunks(1 << 20) {
                    if let Err(e) = inner.write_all(part) {
                        result = Err(e);
                        break;
                    }
                }
                if result.is_err() || free_tx.send(buf).is_err() {
                    break;
                }
            }
            if result.is_ok() {
                result = inner.flush();
            }
            let _ = done_tx.send((inner, result));
        });
        Self {
            tx: Some(tx),
            free,
            done,
            buf: vec![0u8; 4 << 20],
            fill: 0,
        }
    }

    fn feed(&mut self, data: &[u8]) -> io::Result<()> {
        let mut rest = data;
        while !rest.is_empty() {
            let take = (self.buf.len() - self.fill).min(rest.len());
            self.buf[self.fill..self.fill + take].copy_from_slice(&rest[..take]);
            self.fill += take;
            rest = &rest[take..];
            if self.fill == self.buf.len() {
                self.spill()?;
            }
        }
        Ok(())
    }

    fn spill(&mut self) -> io::Result<()> {
        if self.fill == 0 {
            return Ok(());
        }
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "写入器已收尾"))?;
        let buf = std::mem::take(&mut self.buf);
        tx.send(Some((buf, self.fill)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "写盘线程已退出"))?;
        self.buf = self.free.recv().unwrap_or_else(|_| vec![0u8; 4 << 20]);
        self.fill = 0;
        Ok(())
    }

    fn finish(mut self) -> io::Result<W> {
        self.spill()?;
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(None);
        }
        let (inner, result) = self
            .done
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "写盘线程已退出"))?;
        result?;
        Ok(inner)
    }
}

impl<W: Write + Send + 'static> Write for AsyncWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.feed(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 不加密的写入路径：归档流（可选 LZ4）直接落盘，返回数据段长度。
fn write_plain_body<W: Write + Send>(
    w: &mut W,
    root: &Path,
    entries: &[Entry],
    total: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<u64> {
    let mut counted = Counted { inner: w, n: 0 };
    encode_chunked(&mut counted, |enc| {
        write_payload(enc, root, true, entries, total, progress)
    })?;
    Ok(counted.n)
}

/// 数数用的写入包装：统计真正落盘的字节数。
struct Counted<W: Write> {
    inner: W,
    n: u64,
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.n += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// 把负载写进加密流；开了 LZ4 就先压再加密。
fn write_body<W: Write + Send + 'static, P: FnMut(u64, u64) + Send>(
    writer: &mut crate::crypto::KeystreamWriter<W, P>,
    src: &Path,
    is_dir: bool,
    entries: &[Entry],
    total: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<()> {
    encode_chunked(writer, |enc| {
        write_payload(enc, src, is_dir, entries, total, progress)
    })
}

static OPENER_OVERRIDE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
/// 指定自解压门模板路径（安卓 JNI 用）；None = 恢复默认（可执行文件同目录）
pub fn set_opener_override(path: Option<PathBuf>) {
    *OPENER_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = path;
}

/// 只读启动器：和完整版放在同一个目录，打包时被复制进门里。
/// 找不到就报错——绝不允许把「能打包的完整版」分发出去。
fn opener_exe() -> NegResult<PathBuf> {
    if let Some(p) = OPENER_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        if p.exists() {
            return Ok(p);
        }
        return Err(NegError::Io(format!("缺少只读启动器：{}", p.display())));
    }
    let self_exe = std::env::current_exe().map_err(|e| io_err("找不到自身程序", e))?;
    let dir = self_exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let candidate = dir.join("pakgate-opener.exe");
    if candidate.exists() {
        return Ok(candidate);
    }
    Err(NegError::Io(format!(
        "缺少只读启动器：{}\n请把 pakgate-opener.exe 放在完整版旁边",
        candidate.display()
    )))
}

/// 带进度的 1MB 大缓冲拷贝：进度按明文（压缩前）字节数上报。
/// 缓冲由调用方提供并循环使用，避免每个文件都重新分配清零一块 1MB。
fn copy_progress<R: Read, W: Write>(
    input: &mut R,
    output: &mut W,
    buf: &mut [u8],
    done: &mut u64,
    total: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> io::Result<()> {
    loop {
        let n = input.read(buf)?;
        if n == 0 {
            return Ok(());
        }
        output.write_all(&buf[..n])?;
        *done += n as u64;
        progress(*done, total);
    }
}

/// 把「单文件内容」或「文件夹归档」写进加密流。
fn write_payload<W: Write>(
    w: &mut W,
    src: &Path,
    is_dir: bool,
    entries: &[Entry],
    total: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<()> {
    let mut done = 0u64;
    if is_dir {
        write_archive(w, src, entries, &mut done, total, progress)
    } else {
        let mut fin = File::open(src).map_err(|e| io_err("打开源文件失败", e))?;
        let mut buf = vec![0u8; 1 << 20];
        copy_progress(&mut fin, w, &mut buf, &mut done, total, progress)
            .map_err(|e| io_err("写入失败", e))?;
        Ok(())
    }
}

/// 还原：用钥匙开门，最后比对校验值；校验不过就把产物删干净。
pub fn unpack(
    engine: &Path,
    key_path: &Path,
    out: &Path,
    password: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<UnpackInfo> {
    budget_reset(out);
    // 门没锁就不用钥匙，直接解
    if let Some(info) = sfx_info(engine) {
        if !info.locked {
            return unpack_plain(engine, out, password, progress);
        }
    }

    let key = read_key(key_path)?;
    let seed = key.resolve_seed(password)?;

    // 门可以是普通数据文件，也可以是自解压 exe：后者要跳过启动器、只看数据段
    let (data_offset, data_len) = match sfx_info(engine) {
        Some(info) => (info.offset, info.len),
        None => {
            let meta = fs::metadata(engine).map_err(|_| NegError::NoEngine)?;
            (0u64, meta.len())
        }
    };
    if data_len != key.size {
        return Err(NegError::BadEngine);
    }

    // 输出位置必须是空的，避免把已有文件覆盖掉、也避免失败清理误删
    if out.exists() {
        let occupied = fs::read_dir(out)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true);
        if occupied || !out.is_dir() {
            return Err(NegError::Io(format!(
                "输出位置已存在：{}",
                out.display()
            )));
        }
    }

    let mut fin = File::open(engine).map_err(|e| io_err("打开解压器失败", e))?;
    if data_offset > 0 {
        fin.seek(SeekFrom::Start(data_offset))
            .map_err(|e| io_err("定位密文失败", e))?;
    }
    let fin = fin.take(key.size);
    let block = key.block_size as usize;
    let mut reader = KeystreamReader::new(fin, seed, block, key.size, progress);

    let is_dir = key.is_dir();
    let is_lz4 = key.is_lz4();
    let chunked = key.is_chunked();
    let zstd = key.is_zstd();
    let digest;
    let outcome = if zstd || (is_lz4 && chunked) {
        let mut decoder = ChunkDecoder::new(&mut reader, zstd);
        let result = if is_dir {
            read_archive(&mut decoder, out)
        } else {
            write_file(&mut decoder, out).map(|_| (1u64, 0u64))
        };
        drop(decoder);
        digest = reader.digest();
        result
    } else if is_lz4 {
        let mut decoder = FrameDecoder::new(&mut reader);
        let result = if is_dir {
            read_archive(&mut decoder, out)
        } else {
            write_file(&mut decoder, out).map(|_| (1u64, 0u64))
        };
        drop(decoder);
        digest = reader.digest();
        result
    } else {
        let result = if is_dir {
            read_archive(&mut reader, out)
        } else {
            write_file(&mut reader, out).map(|_| (1u64, 0u64))
        };
        digest = reader.digest();
        result
    };

    let cleanup = || {
        if is_dir {
            let _ = fs::remove_dir_all(out);
        } else {
            let _ = fs::remove_file(out);
        }
    };

    match outcome {
        Ok((files, dirs)) => {
            if digest != key.digest {
                cleanup();
                return Err(NegError::Corrupt);
            }
            if !is_dir {
                let written = fs::metadata(out).map(|m| m.len()).unwrap_or(0);
                if written != key.plain_size {
                    cleanup();
                    return Err(NegError::Corrupt);
                }
            }
            Ok(UnpackInfo {
                out: out.to_path_buf(),
                files,
                dirs,
                is_dir,
            })
        }
        Err(e) => {
            cleanup();
            Err(e)
        }
    }
}

/// 还原不带钥匙的包：双击即开的压缩包走这条路。设了密码就要验密码。
pub fn unpack_plain(
    engine: &Path,
    out: &Path,
    password: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<UnpackInfo> {
    budget_reset(out);
    let info = match sfx_info(engine) {
        Some(i) if !i.locked => i,
        _ => return Err(NegError::NoEngine),
    };

    // 设了密码的包：先验密码，再派生密钥流种子
    let seed = if info.password {
        let pw = password.ok_or(NegError::NeedPassword)?;
        let seed = format::derive_seed(pw, &info.salt, info.iter);
        if format::check_of(&seed) != info.check {
            return Err(NegError::BadPassword);
        }
        Some(seed)
    } else {
        None
    };

    if out.exists() {
        let occupied = fs::read_dir(out)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true);
        if occupied || !out.is_dir() {
            return Err(NegError::Io(format!(
                "输出位置已存在：{}",
                out.display()
            )));
        }
    }

    let mut fin = File::open(engine).map_err(|e| io_err("打开解压器失败", e))?;
    fin.seek(SeekFrom::Start(info.offset))
        .map_err(|e| io_err("定位数据失败", e))?;
    let fin = fin.take(info.len);

    let outcome = match seed {
        // 加密路径：先解密再解压
        Some(seed) => {
            let block = format::DEFAULT_BLOCK as usize;
            let mut reader = KeystreamReader::new(fin, seed, block, info.len, progress);
            if info.zstd || (info.lz4 && info.chunked) {
                let mut decoder = ChunkDecoder::new(&mut reader, info.zstd);
                read_archive(&mut decoder, out)
            } else if info.lz4 {
                let mut decoder = FrameDecoder::new(&mut reader);
                read_archive(&mut decoder, out)
            } else {
                read_archive(&mut reader, out)
            }
        }
        // 明文路径：直接读
        None => {
            let mut meter = Meter {
                inner: fin,
                read: 0,
                total: info.len,
                cb: progress,
            };
            if info.zstd || (info.lz4 && info.chunked) {
                let mut decoder = ChunkDecoder::new(&mut meter, info.zstd);
                read_archive(&mut decoder, out)
            } else if info.lz4 {
                let mut decoder = FrameDecoder::new(&mut meter);
                read_archive(&mut decoder, out)
            } else {
                read_archive(&mut meter, out)
            }
        }
    };

    match outcome {
        Ok((files, dirs)) => Ok(UnpackInfo {
            out: out.to_path_buf(),
            files,
            dirs,
            is_dir: true,
        }),
        Err(e) => {
            let _ = fs::remove_dir_all(out);
            Err(e)
        }
    }
}

/// 旧时代的压缩格式：能解，但快不了——慢的是格式里的算法，不是程序。
#[cfg(feature = "legacy")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LegacyKind {
    Zip,
    SevenZ,
    Rar,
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

#[cfg(feature = "legacy")]
impl LegacyKind {
    /// 新格式对应 legacy_extra 里的种类；zip/7z/rar 返回 None
    pub fn extra(self) -> Option<crate::legacy_extra::ExtraKind> {
        use crate::legacy_extra::ExtraKind as E;
        Some(match self {
            LegacyKind::Tar => E::Tar,
            LegacyKind::TarGz => E::TarGz,
            LegacyKind::TarBz2 => E::TarBz2,
            LegacyKind::TarXz => E::TarXz,
            LegacyKind::TarZst => E::TarZst,
            LegacyKind::TarLz4 => E::TarLz4,
            LegacyKind::Gz => E::Gz,
            LegacyKind::Bz2 => E::Bz2,
            LegacyKind::Xz => E::Xz,
            LegacyKind::Zst => E::Zst,
            LegacyKind::Lz4 => E::Lz4,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            LegacyKind::Zip => "zip",
            LegacyKind::SevenZ => "7z",
            LegacyKind::Rar => "rar",
            LegacyKind::Tar => "tar",
            LegacyKind::TarGz => "tar.gz",
            LegacyKind::TarBz2 => "tar.bz2",
            LegacyKind::TarXz => "tar.xz",
            LegacyKind::TarZst => "tar.zst",
            LegacyKind::TarLz4 => "tar.lz4",
            LegacyKind::Gz => "gz",
            LegacyKind::Bz2 => "bz2",
            LegacyKind::Xz => "xz",
            LegacyKind::Zst => "zst",
            LegacyKind::Lz4 => "lz4",
        }
    }

    /// 这个格式的算法上限，用于界面提示
    pub fn speed_hint(self) -> &'static str {
        match self {
            LegacyKind::Zip => "约 300-400 MB/s（Deflate 算法上限）",
            LegacyKind::SevenZ => "约 50-100 MB/s（LZMA 算法上限）",
            LegacyKind::Rar => "约 50-150 MB/s，固实包更慢（RAR 算法上限，且只能单线程）",
            LegacyKind::Tar => "约 300-800 MB/s（不压缩，受磁盘限制）",
            LegacyKind::TarGz | LegacyKind::Gz => "约 100-200 MB/s（Deflate 算法上限）",
            LegacyKind::TarBz2 | LegacyKind::Bz2 => "约 20-50 MB/s（BZip2 算法上限）",
            LegacyKind::TarXz | LegacyKind::Xz => "约 20-80 MB/s（LZMA 算法上限）",
            LegacyKind::TarZst | LegacyKind::Zst => "约 300-800 MB/s（Zstd 解压，受磁盘限制）",
            LegacyKind::TarLz4 | LegacyKind::Lz4 => "约 500-1500 MB/s（LZ4 解压，受磁盘限制）",
        }
    }

    pub fn why_slow(self) -> &'static str {
        match self {
            LegacyKind::Zip => "慢的是 Deflate 这个 1993 年的算法，不是本程序",
            LegacyKind::SevenZ => "慢的是 LZMA 这个高压缩率算法，不是本程序",
            LegacyKind::Rar => "慢的是 RAR 算法本身，而且解压天生只能顺序进行，并行加速对它无效",
            LegacyKind::Tar => "tar 只是把文件串成一条流，本身不压缩",
            LegacyKind::TarGz | LegacyKind::Gz => "慢的是 Deflate 这个 1993 年的算法，不是本程序",
            LegacyKind::TarBz2 | LegacyKind::Bz2 => "慢的是 BZip2 算法本身，只能顺序解，不是本程序",
            LegacyKind::TarXz | LegacyKind::Xz => "慢的是 LZMA 这个高压缩率算法，不是本程序",
            LegacyKind::TarZst | LegacyKind::Zst => "Zstd 解压本身很快，慢不到哪去，不是本程序",
            LegacyKind::TarLz4 | LegacyKind::Lz4 => "LZ4 解压本身很快，慢不到哪去，不是本程序",
        }
    }

    /// 界面切英文时用，下面两个是同一句话的英文版
    pub fn speed_hint_en(self) -> &'static str {
        match self {
            LegacyKind::Zip => "about 300-400 MB/s (Deflate limit)",
            LegacyKind::SevenZ => "about 50-100 MB/s (LZMA limit)",
            LegacyKind::Rar => "about 50-150 MB/s, slower for solid archives (RAR limit, single-threaded)",
            LegacyKind::Tar => "about 300-800 MB/s (no compression, disk-bound)",
            LegacyKind::TarGz | LegacyKind::Gz => "about 100-200 MB/s (Deflate limit)",
            LegacyKind::TarBz2 | LegacyKind::Bz2 => "about 20-50 MB/s (BZip2 limit)",
            LegacyKind::TarXz | LegacyKind::Xz => "about 20-80 MB/s (LZMA limit)",
            LegacyKind::TarZst | LegacyKind::Zst => "about 300-800 MB/s (Zstd, disk-bound)",
            LegacyKind::TarLz4 | LegacyKind::Lz4 => "about 500-1500 MB/s (LZ4, disk-bound)",
        }
    }

    pub fn why_slow_en(self) -> &'static str {
        match self {
            LegacyKind::Zip => "the bottleneck is Deflate, a 1993 algorithm — not pakgate",
            LegacyKind::SevenZ => "the bottleneck is LZMA, a high-ratio algorithm — not pakgate",
            LegacyKind::Rar => {
                "the bottleneck is RAR itself, which can only be unpacked sequentially — not pakgate"
            }
            LegacyKind::Tar => "tar itself does not compress — it just concatenates files into one stream",
            LegacyKind::TarGz | LegacyKind::Gz => "the bottleneck is Deflate, a 1993 algorithm — not pakgate",
            LegacyKind::TarBz2 | LegacyKind::Bz2 => {
                "the bottleneck is BZip2 itself, which only decodes sequentially — not pakgate"
            }
            LegacyKind::TarXz | LegacyKind::Xz => "the bottleneck is LZMA, a high-ratio algorithm — not pakgate",
            LegacyKind::TarZst | LegacyKind::Zst => "Zstd decoding is already fast — not pakgate",
            LegacyKind::TarLz4 | LegacyKind::Lz4 => "LZ4 decoding is already fast — not pakgate",
        }
    }
}

/// 按文件名后缀判断是不是旧格式压缩包（长的复合后缀优先）
#[cfg(feature = "legacy")]
pub fn legacy_kind(path: &Path) -> Option<LegacyKind> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    let has = |s: &str| name.ends_with(s);
    if has(".tar.gz") || has(".tgz") {
        return Some(LegacyKind::TarGz);
    }
    if has(".tar.bz2") || has(".tbz2") || has(".tbz") {
        return Some(LegacyKind::TarBz2);
    }
    if has(".tar.xz") || has(".txz") {
        return Some(LegacyKind::TarXz);
    }
    if has(".tar.zst") || has(".tzst") {
        return Some(LegacyKind::TarZst);
    }
    if has(".tar.lz4") {
        return Some(LegacyKind::TarLz4);
    }
    if has(".tar") {
        return Some(LegacyKind::Tar);
    }
    if has(".zip") {
        return Some(LegacyKind::Zip);
    }
    if has(".7z") {
        return Some(LegacyKind::SevenZ);
    }
    if has(".rar") {
        return Some(LegacyKind::Rar);
    }
    if has(".gz") {
        return Some(LegacyKind::Gz);
    }
    if has(".bz2") {
        return Some(LegacyKind::Bz2);
    }
    if has(".xz") {
        return Some(LegacyKind::Xz);
    }
    if has(".zst") {
        return Some(LegacyKind::Zst);
    }
    if has(".lz4") {
        return Some(LegacyKind::Lz4);
    }
    None
}

/// 看文件头判断真实身份：不看扩展名，所以 photo.png 其实是 zip 也认得出来。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// 自解压门（exe 尾部有 NGSEng01）
    Door,
    /// 上锁的数据文件（NEGENT04）
    Data,
    #[cfg(feature = "legacy")]
    Zip,
    #[cfg(feature = "legacy")]
    SevenZ,
    /// 认得出来但解不了
    #[cfg(feature = "legacy")]
    Rar,
    /// tar 家族 / 单文件压缩流等其它旧格式
    #[cfg(feature = "legacy")]
    LegacyExtra(LegacyKind),
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Door => "pakgate 门",
            Kind::Data => "pakgate 数据",
            #[cfg(feature = "legacy")]
            Kind::Zip => "zip",
            #[cfg(feature = "legacy")]
            Kind::SevenZ => "7z",
            #[cfg(feature = "legacy")]
            Kind::Rar => "rar",
            #[cfg(feature = "legacy")]
            Kind::LegacyExtra(k) => k.name(),
        }
    }

    /// 能不能单凭这一个文件解出来
    #[cfg(feature = "legacy")]
    pub fn openable(self) -> bool {
        matches!(
            self,
            Kind::Door | Kind::Zip | Kind::SevenZ | Kind::Rar | Kind::LegacyExtra(_)
        )
    }

    /// 能不能单凭这一个文件解出来
    #[cfg(not(feature = "legacy"))]
    pub fn openable(self) -> bool {
        matches!(self, Kind::Door)
    }
}

#[cfg(feature = "legacy")]
pub fn sniff(path: &Path) -> Option<Kind> {
    if sfx_info(path).is_some() {
        return Some(Kind::Door);
    }
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 512];
    let n = f.read(&mut buf).unwrap_or(0);
    let head = &buf[..n];
    let kind = if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        Kind::Zip
    } else if head.starts_with(b"7z\xBC\xAF\x27\x1C") {
        Kind::SevenZ
    } else if head.starts_with(b"Rar!\x1A\x07") {
        Kind::Rar
    } else if head.starts_with(b"NEGENT04") {
        Kind::Data
    } else if head.len() >= 262 && &head[257..262] == b"ustar" {
        Kind::LegacyExtra(LegacyKind::Tar)
    } else if head.starts_with(&[0x1f, 0x8b]) {
        let is_tar = File::open(path)
            .map(|f2| peek_ustar(flate2::read::GzDecoder::new(f2)))
            .unwrap_or(false);
        let k = if is_tar { LegacyKind::TarGz } else { LegacyKind::Gz };
        Kind::LegacyExtra(k)
    } else if head.starts_with(b"BZh") {
        let is_tar = File::open(path)
            .map(|f2| peek_ustar(bzip2::read::BzDecoder::new(f2)))
            .unwrap_or(false);
        let k = if is_tar { LegacyKind::TarBz2 } else { LegacyKind::Bz2 };
        Kind::LegacyExtra(k)
    } else if head.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0]) {
        let k = if legacy_kind(path) == Some(LegacyKind::TarXz) {
            LegacyKind::TarXz
        } else {
            LegacyKind::Xz
        };
        Kind::LegacyExtra(k)
    } else if head.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        let is_tar = File::open(path)
            .ok()
            .and_then(|f2| zstd::stream::read::Decoder::new(f2).ok())
            .map(peek_ustar)
            .unwrap_or(false);
        let k = if is_tar { LegacyKind::TarZst } else { LegacyKind::Zst };
        Kind::LegacyExtra(k)
    } else if head.starts_with(&[0x04, 0x22, 0x4D, 0x18]) {
        let is_tar = File::open(path)
            .map(|f2| peek_ustar(lz4_flex::frame::FrameDecoder::new(f2)))
            .unwrap_or(false);
        let k = if is_tar { LegacyKind::TarLz4 } else { LegacyKind::Lz4 };
        Kind::LegacyExtra(k)
    } else {
        return None;
    };
    Some(kind)
}

/// LZ4 专属版（无 legacy）：只认门与上锁数据，其余一律认不出
#[cfg(not(feature = "legacy"))]
pub fn sniff(path: &Path) -> Option<Kind> {
    if sfx_info(path).is_some() {
        return Some(Kind::Door);
    }
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 512];
    let n = f.read(&mut buf).unwrap_or(0);
    let head = &buf[..n];
    if head.starts_with(b"NEGENT04") {
        return Some(Kind::Data);
    }
    None
}

/// 偷看解压后的前 512 字节，判断里面是不是 tar（偏移 257 处有 ustar 魔数）
#[cfg(feature = "legacy")]
fn peek_ustar(mut r: impl Read) -> bool {
    let mut buf = [0u8; 512];
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => break,
        }
    }
    n >= 262 && &buf[257..262] == b"ustar"
}

/// 只看文件头：是不是旧格式压缩包（zip / 7z / rar / tar 家族 / 单文件压缩流）
#[cfg(feature = "legacy")]
pub fn sniff_legacy(path: &Path) -> Option<LegacyKind> {
    match sniff(path)? {
        Kind::Zip => Some(LegacyKind::Zip),
        Kind::SevenZ => Some(LegacyKind::SevenZ),
        Kind::Rar => Some(LegacyKind::Rar),
        Kind::LegacyExtra(k) => Some(k),
        _ => None,
    }
}

/// 这个错误是不是"得给密码才能往下解"
pub fn looks_like_password(e: &NegError) -> bool {
    match e {
        NegError::NeedPassword | NegError::BadPassword => true,
        NegError::Io(m) => {
            let m = m.to_lowercase();
            m.contains("password")
                || m.contains("密码")
                || m.contains("badpassword")
                || m.contains("checksum")
        }
        _ => false,
    }
}


/// 解旧格式压缩包。密码可留空；填了就当作需要密码。
#[cfg(feature = "legacy")]
pub fn unpack_legacy(
    src: &Path,
    out: &Path,
    password: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<UnpackInfo> {
    budget_reset(out);
    // 先看扩展名，再看文件头：改过名的包也能解
    let kind = legacy_kind(src)
        .or_else(|| sniff_legacy(src))
        .ok_or_else(|| NegError::Io("不认识的压缩格式".into()))?;
    unpack_legacy_as(src, kind, out, password, progress)
}

#[cfg(feature = "legacy")]
fn unpack_legacy_as(
    src: &Path,
    kind: LegacyKind,
    out: &Path,
    password: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<UnpackInfo> {
    if out.exists() {
        let occupied = fs::read_dir(out)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true);
        if occupied || !out.is_dir() {
            return Err(NegError::Io(format!(
                "输出位置已存在：{}",
                out.display()
            )));
        }
    }
    fs::create_dir_all(out).map_err(|e| io_err("创建输出目录失败", e))?;

    let result = match kind {
        LegacyKind::Zip => unpack_zip(src, out, password, progress),
        LegacyKind::SevenZ => unpack_7z(src, out, password, progress),
        LegacyKind::Rar => unpack_rar(src, out, password, progress),
        _ => {
            let extra = kind
                .extra()
                .ok_or_else(|| NegError::Io(format!("不支持的格式：{}", kind.name())))?;
            crate::legacy_extra::unpack_extra(src, extra, out, progress)
        }
    };

    match result {
        Ok((files, dirs)) => {
            // 兜底：树里实际落盘超限（格式自己没逐块计数时）也按失败处理并清理
            if let Err(e) = check_tree_budget(out) {
                let _ = fs::remove_dir_all(out);
                return Err(e);
            }
            Ok(UnpackInfo {
                out: out.to_path_buf(),
                files,
                dirs,
                is_dir: true,
            })
        }
        Err(e) => {
            let _ = fs::remove_dir_all(out);
            Err(e)
        }
    }
}

/// 套娃解开的结果
pub struct NestedInfo {
    /// 实际解开了几层（0 = 里面没有套娃）
    pub layers: u32,
    pub files: u64,
    pub dirs: u64,
}

/// 把已还原出来的东西继续往里解：只要一层一层都是"单文件"，就一直解到底。
/// seed 是外层已经用过的密码，book 是密码本：每一层先拿它们挨个试，都试不开才调 ask 问用户。
pub fn unpack_nested(
    out: &Path,
    seed: Option<&str>,
    book: &[String],
    mut ask: impl FnMut(u32, &'static str, bool) -> Option<String>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<NestedInfo> {
    let mut layers = 0u32;
    let mut files = 0u64;
    let mut dirs = 0u64;
    // 记住用过的密码：一套娃通常就一个密码，只有个别层不一样；
    // 再往后排上密码本里的，按用户写的顺序试
    let mut known: Vec<String> = seed.into_iter().map(|s| s.to_string()).collect();
    for p in book {
        if !p.is_empty() && !known.contains(p) {
            known.push(p.clone());
        }
    }

    while let Some(inner) = nested_single(out) {
        let kind = match sniff(&inner) {
            Some(k) if k.openable() => k,
            _ => break,
        };
        // 上锁的门没有钥匙解不了，留在原地让用户自己配
        if kind == Kind::Door && !matches!(sfx_info(&inner), Some(i) if !i.locked) {
            break;
        }
        layers += 1;
        if layers > 16 {
            return Err(NegError::Io("套了超过 16 层，先停在这里".into()));
        }
        let parent = out.parent().unwrap_or_else(|| Path::new("."));
        let work = parent.join(format!(".pakgate-layer-{}-{layers}", std::process::id()));

        let mut password: Option<String> = None;
        // 这一层已经试过哪些密码，避免拿同一个反复撞
        let mut tried: Vec<String> = Vec::new();
        let produced = loop {
            let _ = fs::remove_dir_all(&work);
            fs::create_dir_all(&work).map_err(|e| io_err("创建临时目录失败", e))?;
            match extract_layer(&inner, kind, &work, password.as_deref(), progress) {
                Ok(p) => {
                    // 这层的密码能用，放到最前面，下一层先试它
                    if let Some(pw) = password.as_ref() {
                        if known.first() != Some(pw) {
                            known.retain(|k| k != pw);
                            known.insert(0, pw.clone());
                        }
                    }
                    break p;
                }
                Err(e) => {
                    if !looks_like_password(&e) {
                        let _ = fs::remove_dir_all(&work);
                        let msg = if password.is_some() {
                            format!("第 {} 层（{}）密码不对", layers + 1, kind.name())
                        } else {
                            e.message()
                        };
                        return Err(NegError::Io(msg));
                    }
                    // 先拿记住的密码挨个试，都试过了才问
                    if let Some(p) = known.iter().find(|p| !tried.contains(p)).cloned() {
                        tried.push(p.clone());
                        password = Some(p);
                        continue;
                    }
                    // 上一个密码不对，告诉界面这是重试，别再问同一句话
                    let retry = password.is_some();
                    match ask(layers + 1, kind.name(), retry) {                        Some(pw) => {
                            tried.push(pw.clone());
                            if !known.contains(&pw) {
                                known.insert(0, pw.clone());
                            }
                            password = Some(pw);
                        }
                        None => {
                            let _ = fs::remove_dir_all(&work);
                            return Err(NegError::Io("已取消".into()));
                        }
                    }
                }
            }
        };

        // 用新内容顶掉原来那一层
        if out.is_dir() {
            fs::remove_dir_all(out).map_err(|e| io_err("替换上一层失败", e))?;
        } else if out.exists() {
            fs::remove_file(out).map_err(|e| io_err("替换上一层失败", e))?;
        }
        fs::rename(&produced, out).map_err(|e| io_err("替换上一层失败", e))?;
        let _ = fs::remove_dir_all(&work);

        if out.is_dir() {
            let (f, d) = count_tree(out);
            files = f;
            dirs = d;
        } else {
            files = 1;
            dirs = 0;
        }
    }

    Ok(NestedInfo { layers, files, dirs })
}

/// 找到"套在里面"的那一个包：允许中间隔着一层层的单文件夹，但每层只能有一个东西。
fn nested_single(out: &Path) -> Option<PathBuf> {
    let mut cur = out.to_path_buf();
    for _ in 0..32 {
        if cur.is_file() {
            return Some(cur);
        }
        let mut entries: Vec<PathBuf> =
            fs::read_dir(&cur).ok()?.flatten().map(|e| e.path()).collect();
        if entries.len() != 1 {
            return None;
        }
        cur = entries.pop()?;
    }
    None
}

/// 把一层解到一个空目录里，返回真正产出物的路径。
fn extract_layer(
    src: &Path,
    kind: Kind,
    work: &Path,
    password: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<PathBuf> {
    let out = work.join(stem_of(src));
    match kind {
        #[cfg(feature = "legacy")]
        Kind::Zip => {
            unpack_legacy_as(src, LegacyKind::Zip, &out, password, progress)?;
        }
        #[cfg(feature = "legacy")]
        Kind::SevenZ => {
            unpack_legacy_as(src, LegacyKind::SevenZ, &out, password, progress)?;
        }
        #[cfg(feature = "legacy")]
        Kind::Rar => {
            unpack_legacy_as(src, LegacyKind::Rar, &out, password, progress)?;
        }
        #[cfg(feature = "legacy")]
        Kind::LegacyExtra(k) => {
            unpack_legacy_as(src, k, &out, password, progress)?;
        }
        Kind::Door => {
            unpack_plain(src, &out, password, progress)?;
        }
        _ => {
            return Err(NegError::Io(format!(
                "这一层是 {}，没法单凭它解开",
                kind.name()
            )));
        }
    }
    Ok(out)
}

/// 防目录穿越：拒绝绝对路径和 `..`
fn safe_join(root: &Path, name: &str) -> Option<PathBuf> {
    use std::path::Component;
    let rel = Path::new(name);
    if rel.is_absolute() {
        return None;
    }
    let mut out = root.to_path_buf();
    for part in rel.components() {
        match part {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

/// 安卓实验：写盘并发上限（vc26 收敛到 4；PC 保持原有并行度）
pub const WRITE_WORKERS: usize = 4;

/// 安卓 LZ4 小文件刷盘默认线程数（按父目录分派后跨目录并行；PC 同为 8）
pub const FLUSH_WORKERS: usize = 8;

fn write_workers() -> usize {
    if cfg!(target_os = "android") {
        WRITE_WORKERS
    } else {
        8
    }
}

pub static ST_CREATE_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ST_WRITE_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ST_SEND_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ST_FIRST_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
pub static ST_LAST_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ST_BIG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ST_WORKERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ST_BIG_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ST_DECODER_END_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ST_CLOSE_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static WORK_REPORT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn work_report_json() -> String {
    let g = WORK_REPORT.lock().unwrap_or_else(|p| p.into_inner());
    format!("[{}]", g.join(","))
}

fn knob_file() -> String {
    std::fs::read_to_string("/sdcard/Download/pakgate_knob.txt").unwrap_or_default()
}

fn knob_flag(key: &str) -> bool {
    knob_file().lines().any(|l| {
        let l = l.trim();
        l == format!("{key}=1") || l == format!("{key}=true")
    })
}

fn knob_write_workers() -> Option<usize> {
    for l in knob_file().lines() {
        let l = l.trim();
        if let Some(v) = l.strip_prefix("write_workers=") {
            if let Ok(n) = v.trim().parse::<usize>() {
                if (1..=16).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn knob_chan() -> Option<usize> {
    for l in knob_file().lines() {
        let l = l.trim();
        if let Some(v) = l.strip_prefix("chan=") {
            if let Ok(n) = v.trim().parse::<usize>() {
                if (1..=64).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn knob_split() -> Option<usize> {
    for l in knob_file().lines() {
        let l = l.trim();
        if let Some(v) = l.strip_prefix("split=") {
            if let Ok(n) = v.trim().parse::<usize>() {
                if (2..=16).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    None
}

pub fn za_knob_code() -> u64 {
    let mut c = 0u64;
    if knob_flag("za_style") {
        c |= 1;
    }
    if knob_flag("za_utime") {
        c |= 2;
    }
    if knob_flag("za_nodata") {
        c |= 4;
    }
    c
}

/// 自测开关：旋钮文件里 selftest=1 时，在 App 进程内跑一次建文件基准
pub fn selftest_requested() -> bool {
    knob_flag("selftest")
}

/// App 进程内自测：8 线程 × 8 目录 × 100 个 340KB 文件，建完即删。
/// 返回 (成功文件数, 总 MB, 耗时 ms)。
pub fn selftest_create(root: &Path) -> (u64, u64, u64) {
    let base = root.join(".pakgate_bench");
    let _ = fs::remove_dir_all(&base);
    for i in 0..8 {
        let _ = fs::create_dir_all(base.join(format!("d{i}")));
    }
    let base = std::sync::Arc::new(base);
    let t0 = Instant::now();
    let mut hs = Vec::new();
    for t in 0..8usize {
        let b = std::sync::Arc::clone(&base);
        hs.push(std::thread::spawn(move || -> u64 {
            let buf = vec![b'a'; 340 * 1024];
            let mut ok = 0u64;
            for i in 0..100usize {
                let p = b.join(format!("d{t}")).join(format!("f{i}.dat"));
                if let Ok(mut f) = File::create(&p) {
                    if f.write_all(&buf).is_ok() {
                        ok += 1;
                    }
                }
            }
            ok
        }));
    }
    let mut files = 0u64;
    for h in hs {
        if let Ok(n) = h.join() {
            files += n;
        }
    }
    let ms = t0.elapsed().as_millis() as u64;
    let _ = fs::remove_dir_all(&*base);
    let mb = files * 340 / 1024;
    (files, mb, ms)
}

/// ZIP 解压线程数：Android 上 cpuset 可能把 available_parallelism 限小，
/// /sys/devices/system/cpu/present 才是机器核数；读不到（Windows 等）时行为不变。
pub fn zip_thread_count() -> usize {
    let avail = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    // Android 上 cpuset 可能把 available_parallelism 限小；/sys 的 present 才是机器核数
    let from_sys = std::fs::read_to_string("/sys/devices/system/cpu/present")
        .ok()
        .and_then(|s| parse_cpu_list(&s))
        .unwrap_or(0);
    avail.max(from_sys).max(1)
}

fn parse_cpu_list(s: &str) -> Option<usize> {
    // 形如 "0-7" / "0" / "0-3,4-7" → 核数
    let mut n = 0usize;
    for part in s.trim().split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let mut it = part.splitn(2, '-');
        let a: usize = it.next()?.parse().ok()?;
        let b = match it.next() {
            Some(x) => x.parse().ok()?,
            None => a,
        };
        if b >= a {
            n += b - a + 1;
        }
    }
    if n == 0 {
        None
    } else {
        Some(n)
    }
}

#[cfg(feature = "legacy")]
fn unpack_zip(
    src: &Path,
    out: &Path,
    password: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<(u64, u64)> {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    let file = File::open(src).map_err(|e| io_err("打开 zip 失败", e))?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| NegError::Io(format!("不是有效的 zip：{e}")))?;

    let mut total = 0u64;
    for i in 0..archive.len() {
        if let Ok(e) = archive.by_index_raw(i) {
            total += e.size();
        }
    }
    progress(0, total.max(1));

    // 目录预创建：HashSet 去重只减少 create_dir_all 调用次数，dirs 仍按条目计数
    let mut dirs_to_create: HashSet<PathBuf> = HashSet::new();
    let mut tasks: Vec<(usize, PathBuf)> = Vec::new();
    let mut dirs = 0u64;
    for i in 0..archive.len() {
        let e = match archive.by_index_raw(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = e.name().to_string();
        let Some(target) = safe_join(out, &name) else {
            continue;
        };
        if e.is_dir() {
            dirs_to_create.insert(target);
            dirs += 1;
        } else {
            if let Some(parent) = target.parent() {
                dirs_to_create.insert(parent.to_path_buf());
            }
            tasks.push((i, target));
        }
    }
    for d in &dirs_to_create {
        fs::create_dir_all(d).map_err(|e| io_err("创建目录失败", e))?;
    }

    if tasks.is_empty() {
        return Ok((0, dirs));
    }

    // 并行解压：每个线程各自打开 zip，AtomicUsize 抢任务，出错设 stop 后全体退出
    let src_path = src.to_path_buf();
    let pw_owned = password.map(|s| s.to_string());
    let task_next = AtomicUsize::new(0);
    let done_bytes = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let err_slot: Arc<Mutex<Option<NegError>>> = Arc::new(Mutex::new(None));
    let files_ok = Arc::new(AtomicU64::new(0));

    let n_threads = zip_thread_count().min(knob_write_workers().unwrap_or_else(write_workers)).max(1);
    let n_tasks = tasks.len() as u64;
    let total_max = total.max(1);

    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(n_threads);
        for _ in 0..n_threads {
            let src_path = src_path.clone();
            let pw = pw_owned.clone();
            let tasks = &tasks;
            let task_next = &task_next;
            let done_bytes = Arc::clone(&done_bytes);
            let stop = Arc::clone(&stop);
            let err_slot = Arc::clone(&err_slot);
            let files_ok = Arc::clone(&files_ok);
            handles.push(scope.spawn(move || {
                let file = match File::open(&src_path) {
                    Ok(f) => f,
                    Err(e) => {
                        let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                        if g.is_none() {
                            *g = Some(io_err("打开 zip 失败", e));
                        }
                        stop.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                let mut archive = match ZipArchive::new(file) {
                    Ok(a) => a,
                    Err(e) => {
                        let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                        if g.is_none() {
                            *g = Some(NegError::Io(format!("不是有效的 zip：{e}")));
                        }
                        stop.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                let mut buf = vec![0u8; 1 << 20];
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = task_next.fetch_add(1, Ordering::Relaxed);
                    if i >= tasks.len() {
                        break;
                    }
                    let (idx, target) = &tasks[i];
                    // 条目数预算：压缩炸弹常有成百上千万个极小条目
                    if !budget_entry() {
                        let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                        if g.is_none() {
                            *g = Some(NegError::Io(limit_message()));
                        }
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    let mut entry = match &pw {
                        Some(pw) => match archive.by_index_decrypt(*idx, pw.as_bytes()) {
                            Ok(e) => e,
                            Err(e) => {
                                let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                                if g.is_none() {
                                    *g = Some(NegError::Io(format!(
                                        "打开 zip 条目失败（密码不对？）：{e}"
                                    )));
                                }
                                stop.store(true, Ordering::Relaxed);
                                break;
                            }
                        },
                        None => match archive.by_index(*idx) {
                            Ok(e) => e,
                            Err(e) => {
                                let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                                if g.is_none() {
                                    *g = Some(NegError::Io(format!(
                                        "打开 zip 条目失败（可能需要密码）：{e}"
                                    )));
                                }
                                stop.store(true, Ordering::Relaxed);
                                break;
                            }
                        },
                    };
                    let mut fout = match File::create(target) {
                        Ok(f) => f,
                        Err(e) => {
                            let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                            if g.is_none() {
                                *g = Some(io_err("创建文件失败", e));
                            }
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                    };
                    loop {
                        let n = match entry.read(&mut buf) {
                            Ok(n) => n,
                            Err(e) => {
                                let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                                if g.is_none() {
                                    *g = Some(io_err("解压 zip 条目失败", e));
                                }
                                stop.store(true, Ordering::Relaxed);
                                break;
                            }
                        };
                        if n == 0 {
                            break;
                        }
                        if !budget_bytes(n as u64) {
                            let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                            if g.is_none() {
                                *g = Some(NegError::Io(space_message()));
                            }
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        if let Err(e) = fout.write_all(&buf[..n]) {
                            let mut g = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                            if g.is_none() {
                                *g = Some(io_err("写入失败", e));
                            }
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        done_bytes.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    files_ok.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        // 主线程每 100ms 上报进度，直到全部任务完成或出错停止
        loop {
            progress(done_bytes.load(Ordering::Relaxed), total_max);
            if stop.load(Ordering::Relaxed) || files_ok.load(Ordering::Relaxed) >= n_tasks {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        progress(done_bytes.load(Ordering::Relaxed), total_max);
        for h in handles {
            let _ = h.join();
        }
    });

    if let Some(e) = err_slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
        return Err(e);
    }
    let files = files_ok.load(Ordering::Relaxed);
    Ok((files, dirs))
}

#[cfg(feature = "legacy")]
fn unpack_7z(
    src: &Path,
    out: &Path,
    password: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<(u64, u64)> {
    progress(0, 1);
    // 7z 自带解压预算：声明输出超过上限会在解码前被拒绝，条目数同理
    let mut limits = sevenz_turbo::ArchiveLimits::default();
    limits.max_unpack_bytes = BYTE_LIMIT.load(Ordering::Relaxed);
    limits.max_entries = LIMIT_ENTRIES;
    limits.reject_unsafe_paths = true;
    match password {
        Some(pw) => {
            sevenz_turbo::decompress_file_with_password_and_limits(
                src,
                out,
                sevenz_turbo::Password::new(pw),
                limits,
            )
            .map_err(|e| NegError::Io(format!("解压 7z 失败（密码不对？）：{e}")))?;
        }
        None => {
            sevenz_turbo::decompress_file_with_limits(src, out, limits)
                .map_err(|e| NegError::Io(format!("解压 7z 失败（可能需要密码）：{e}")))?;
        }
    }
    let (files, dirs) = count_tree(out);
    progress(1, 1);
    Ok((files, dirs))
}

/// 把 unrar 的错误翻成人话：密码类错误要能被 looks_like_password 认出来
#[cfg(feature = "legacy")]
fn rar_err(e: unrar::error::UnrarError, password_given: bool) -> NegError {
    let m = e.to_string().to_lowercase();
    if password_given || m.contains("password") || m.contains("encrypt") {
        NegError::Io(format!("解压 rar 失败（密码不对或缺失）：{e}"))
    } else {
        NegError::Io(format!("解压 rar 失败（数据损坏）：{e}"))
    }
}

/// RAR 只能顺序解，按文件粒度上报进度。
#[cfg(feature = "legacy")]
fn unpack_rar(
    src: &Path,
    out: &Path,
    password: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<(u64, u64)> {
    // 分卷包从 part2 拖进来时，自动回到第一卷
    let first = Archive::new(src).as_first_part();
    let src = first.filename().to_path_buf();

    // 先列一遍拿总大小，进度条才有分母；加密头没密码时列不出来，退化成 0/1
    let mut total = 0u64;
    let listing = match password {
        Some(pw) => Archive::with_password(&src, pw),
        None => Archive::new(&src),
    };
    if let Ok(mut it) = listing.open_for_listing() {
        for e in it.by_ref().flatten() {
            total += e.unpacked_size;
        }
    }
    progress(0, total.max(1));

    let opening = match password {
        Some(pw) => Archive::with_password(&src, pw),
        None => Archive::new(&src),
    };
    let mut archive = opening
        .open_for_processing()
        .map_err(|e| rar_err(e, password.is_some()))?;

    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut done = 0u64;
    let denom = total.max(1);

    while let Some(header) = archive
        .read_header()
        .map_err(|e| rar_err(e, password.is_some()))?
    {
        let name = header.entry().filename.to_string_lossy().into_owned();
        let encrypted = header.entry().is_encrypted();
        let size = header.entry().unpacked_size;
        let is_file = header.entry().is_file();
        // 防目录穿越：绝对路径、.. 一律跳过
        let target = safe_join(out, &name);
        if let Some(t) = target.as_deref() {
            let dir = if is_file {
                t.parent().unwrap_or(t)
            } else {
                t
            };
            fs::create_dir_all(dir).map_err(|e| io_err("创建目录失败", e))?;
        }

        if !is_file {
            dirs += 1;
            archive = header
                .skip()
                .map_err(|e| NegError::Io(format!("跳过 rar 条目失败：{e}")))?;
            continue;
        }

        let Some(target) = target else {
            archive = header
                .skip()
                .map_err(|e| NegError::Io(format!("跳过 rar 条目失败：{e}")))?;
            continue;
        };

        // 预算：条目数防炸弹；字节数防写爆磁盘（上限=目标盘剩余空间）
        if !budget_entry() {
            return Err(NegError::Io(limit_message()));
        }
        if !budget_bytes(size) {
            return Err(NegError::Io(space_message()));
        }

        archive = header
            .extract_to(&target)
            .map_err(|e| rar_err(e, encrypted || password.is_some()))?;
        files += 1;
        done += size;
        progress(done.min(denom), denom);
    }
    progress(denom, denom);

    Ok((files, dirs))
}

fn count_tree(root: &Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut dirs = 0u64;
    if let Ok(rd) = fs::read_dir(root) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs += 1;
                let (f, d) = count_tree(&p);
                files += f;
                dirs += d;
            } else {
                files += 1;
            }
        }
    }
    (files, dirs)
}

/// 读取计数包装：给不加密的包补上进度上报。
struct Meter<'a, R: Read> {    inner: R,
    read: u64,
    total: u64,
    cb: &'a mut dyn FnMut(u64, u64),
}

impl<R: Read> Read for Meter<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        (self.cb)(self.read, self.total);
        Ok(n)
    }
}

fn write_file<R: Read>(input: &mut R, out: &Path) -> NegResult<()> {
    let fout = File::create(out).map_err(|e| io_err(&format!("创建失败 {}", out.display()), e))?;
    // 大文件走后台写盘：解密、校验和落盘重叠着跑
    let mut fout = AsyncWriter::new(fout);
    copy_big(input, &mut fout).map_err(|e| io_err("写入失败", e))?;
    fout.finish().map_err(|e| io_err("写入失败", e))?;
    Ok(())
}

/// 递归收集目录下所有条目，路径统一成 / 分隔，符号链接跳过。
fn collect_dir(root: &Path) -> NegResult<Vec<Entry>> {
    let mut out = Vec::new();
    walk_into(root, "", &mut out)?;
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

/// prefix 是这些条目在归档里的上级目录名（空 = 直接放在根下）。
fn walk_into(dir: &Path, prefix: &str, out: &mut Vec<Entry>) -> NegResult<()> {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| io_err(&format!("读取目录失败 {}", dir.display()), e))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    children.sort();

    for path in children {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| io_err(&format!("读取失败 {}", path.display()), e))?;
        let kind = meta.file_type();
        if kind.is_symlink() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if kind.is_dir() {
            out.push(Entry {
                rel: rel.clone(),
                dir: true,
                size: 0,
                src: Some(path.clone()),
            });
            walk_into(&path, &rel, out)?;
        } else if kind.is_file() {
            out.push(Entry {
                rel,
                dir: false,
                size: meta.len(),
                src: Some(path),
            });
        }
    }
    Ok(())
}

/// 归档明文总长度：魔数 + 条目数 + 每条元数据 + 文件内容。
fn archive_size(entries: &[Entry]) -> u64 {
    let mut total = 8 + 8;
    for e in entries {
        total += 1 + 2 + e.rel.len() as u64 + 8;
        if !e.dir {
            total += e.size;
        }
    }
    total
}

fn write_archive<W: Write>(
    w: &mut W,
    root: &Path,
    entries: &[Entry],
    done: &mut u64,
    total: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> NegResult<()> {
    w.write_all(&ARCHIVE_MAGIC).map_err(|e| io_err("写入归档失败", e))?;
    w.write_all(&(entries.len() as u64).to_be_bytes())
        .map_err(|e| io_err("写入归档失败", e))?;

    for e in entries {
        let name = e.rel.as_bytes();
        if name.len() > u16::MAX as usize {
            return Err(NegError::Io(format!("路径太长：{}", e.rel)));
        }
        w.write_all(&[u8::from(!e.dir)])
            .map_err(|e| io_err("写入归档失败", e))?;
        w.write_all(&(name.len() as u16).to_be_bytes())
            .map_err(|e| io_err("写入归档失败", e))?;
        w.write_all(name).map_err(|e| io_err("写入归档失败", e))?;
        w.write_all(&e.size.to_be_bytes())
            .map_err(|e| io_err("写入归档失败", e))?;
    }

    // 小文件攒成一批多线程读进来再按顺序写；大文件直接流式读，缓冲循环复用。
    const READ_BIG: u64 = 4 << 20;
    const READ_BATCH_BYTES: u64 = 16 << 20;
    const READ_BATCH_FILES: usize = 64;

    let files: Vec<&Entry> = entries.iter().filter(|e| !e.dir).collect();
    let mut buf = vec![0u8; 1 << 20];
    let mut i = 0;
    while i < files.len() {
        if files[i].size >= READ_BIG {
            let path = match &files[i].src {
                Some(p) => p.clone(),
                None => root.join(&files[i].rel),
            };
            let mut fin = File::open(&path)
                .map_err(|err| io_err(&format!("打开失败 {}", path.display()), err))?;
            copy_progress(&mut fin, w, &mut buf, done, total, progress)
                .map_err(|err| io_err("写入归档失败", err))?;
            i += 1;
            continue;
        }
        // 攒一批小文件：文件数或总字节到顶就一起开读
        let start = i;
        let mut bytes = 0u64;
        while i < files.len()
            && files[i].size < READ_BIG
            && i - start < READ_BATCH_FILES
            && (i == start || bytes + files[i].size <= READ_BATCH_BYTES)
        {
            bytes += files[i].size;
            i += 1;
        }
        let loaded: Vec<NegResult<Vec<u8>>> = files[start..i]
            .par_iter()
            .map(|e| -> NegResult<Vec<u8>> {
                let path = match &e.src {
                    Some(p) => p.clone(),
                    None => root.join(&e.rel),
                };
                let mut fin = File::open(&path)
                    .map_err(|err| io_err(&format!("打开失败 {}", path.display()), err))?;
                let mut data = Vec::with_capacity(e.size as usize);
                fin.read_to_end(&mut data)
                    .map_err(|err| io_err(&format!("读取失败 {}", path.display()), err))?;
                Ok(data)
            })
            .collect();
        for res in loaded {
            let data = res?;
            w.write_all(&data)
                .map_err(|err| io_err("写入归档失败", err))?;
            *done += data.len() as u64;
            progress(*done, total);
        }
    }
    Ok(())
}

fn read_archive<R: Read>(r: &mut R, out_dir: &Path) -> NegResult<(u64, u64)> {
    let st_t0 = Instant::now();
    use std::sync::atomic::Ordering as AOrd;
    use std::sync::{Arc, Mutex};
    ST_CREATE_US.store(0, AOrd::Relaxed);
    ST_WRITE_US.store(0, AOrd::Relaxed);
    ST_SEND_US.store(0, AOrd::Relaxed);
    ST_FIRST_US.store(u64::MAX, AOrd::Relaxed);
    ST_LAST_US.store(0, AOrd::Relaxed);
    ST_BIG.store(0, AOrd::Relaxed);
    ST_WORKERS.store(0, AOrd::Relaxed);
    ST_BIG_US.store(0, AOrd::Relaxed);
    ST_DECODER_END_US.store(0, AOrd::Relaxed);
    ST_CLOSE_US.store(0, AOrd::Relaxed);
    if let Ok(mut g) = WORK_REPORT.lock() { g.clear(); }
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).map_err(|e| io_err("读取归档头失败", e))?;
    if magic != ARCHIVE_MAGIC {
        return Err(NegError::Corrupt);
    }
    let mut buf8 = [0u8; 8];
    r.read_exact(&mut buf8).map_err(|e| io_err("读取归档头失败", e))?;
    let count = u64::from_be_bytes(buf8);
    if count > 10_000_000 {
        return Err(NegError::Corrupt);
    }

    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let mut kind = [0u8; 1];
        r.read_exact(&mut kind).map_err(|e| io_err("读取归档失败", e))?;
        let mut len_buf = [0u8; 2];
        r.read_exact(&mut len_buf).map_err(|e| io_err("读取归档失败", e))?;
        let mut name = vec![0u8; u16::from_be_bytes(len_buf) as usize];
        r.read_exact(&mut name).map_err(|e| io_err("读取归档失败", e))?;
        let name = String::from_utf8(name).map_err(|_| NegError::Corrupt)?;
        let mut size_buf = [0u8; 8];
        r.read_exact(&mut size_buf).map_err(|e| io_err("读取归档失败", e))?;
        let size = u64::from_be_bytes(size_buf);
        let rel = safe_rel(&name).ok_or(NegError::Corrupt)?;
        entries.push((kind[0] == 0, rel, size));
    }

    fs::create_dir_all(out_dir)
        .map_err(|e| io_err(&format!("创建目录失败 {}", out_dir.display()), e))?;

    if knob_flag("nomedia") {
        let _ = fs::write(out_dir.join(".nomedia"), b"");
    }

    // 小文件批处理阈值：< 4 MiB 视为小文件；批内累计 ≥ 16 MiB 或 ≥ 64 个文件即并行刷盘。
    const BIG_FILE: u64 = 4 << 20;
    const BATCH_BYTES: u64 = 16 << 20;
    const BATCH_FILES: usize = 64;

    // 目录预创建：所有目录条目 + 所有文件的父目录，HashSet 去重后统一建立。
    let mut dirs_to_create: HashSet<PathBuf> = HashSet::new();
    for (is_dir, rel, _size) in &entries {
        let target = out_dir.join(rel);
        if *is_dir {
            dirs_to_create.insert(target);
        } else if let Some(parent) = target.parent() {
            dirs_to_create.insert(parent.to_path_buf());
        }
    }
    for d in &dirs_to_create {
        fs::create_dir_all(d)
            .map_err(|e| io_err(&format!("创建目录失败 {}", d.display()), e))?;
    }

    // vc36 实验：ZA 同款写序列 —— 单线程、按归档条目顺序、逐文件 CREATE → 写 → (可选 utime) → CLOSEW。
    // 旋钮：za_style=1 开启；za_utime=1 写完 set_modified；za_nodata=1 只 create+close 不读不写。
    let za = za_knob_code();
    if (za & 1) != 0 {
        let utime = (za & 2) != 0;
        let nodata = (za & 4) != 0;
        let mut zfiles = 0u64;
        let mut zdirs = 0u64;
        let mtime = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        let mut buf = vec![0u8; 1 << 20];
        for (is_dir, rel, size) in &entries {
            let target = out_dir.join(rel);
            if *is_dir {
                zdirs += 1;
                continue;
            }
            ST_FIRST_US.fetch_min(st_t0.elapsed().as_micros() as u64, AOrd::Relaxed);
            let t1 = Instant::now();
            let mut f = File::create(&target)
                .map_err(|e| io_err(&format!("创建文件失败 {}", target.display()), e))?;
            ST_CREATE_US.fetch_add(t1.elapsed().as_micros() as u64, AOrd::Relaxed);
            let t2 = Instant::now();
            if !nodata {
                let mut remaining = *size;
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    r.read_exact(&mut buf[..want]).map_err(|_| NegError::Corrupt)?;
                    f.write_all(&buf[..want]).map_err(|e| io_err("写出文件失败", e))?;
                    remaining -= want as u64;
                }
            }
            ST_WRITE_US.fetch_add(t2.elapsed().as_micros() as u64, AOrd::Relaxed);
            if utime {
                let _ = f.set_modified(mtime);
            }
            let t3 = Instant::now();
            drop(f);
            ST_CLOSE_US.fetch_add(t3.elapsed().as_micros() as u64, AOrd::Relaxed);
            zfiles += 1;
        }
        ST_WORKERS.store(1, AOrd::Relaxed);
        ST_DECODER_END_US.store(st_t0.elapsed().as_micros() as u64, AOrd::Relaxed);
        ST_LAST_US.fetch_max(st_t0.elapsed().as_micros() as u64, AOrd::Relaxed);
        return Ok((zfiles, zdirs));
    }

    // 刷盘线程（vc33）：同一目录被多线程同时 create 会撞 FUSE 目录锁（8 线程挤一个目录最多 ~123 个/秒，
    // 线程分散在互不相同的目录可达 ~236 个/秒）。因此普通目录整目录归一个线程（按字节+文件数权重 LPT 均衡），
    // 只有超大目录（>=512 个文件，如 pictures 688）才拆成 2 份给 2 个线程，其余线程服务别的目录。
    let mut dir_files: std::collections::HashMap<PathBuf, Vec<(PathBuf, usize)>> =
        std::collections::HashMap::new();
    for (is_dir, rel, size) in &entries {
        if !*is_dir && *size < BIG_FILE {
            let target = out_dir.join(rel);
            if let Some(parent) = target.parent() {
                dir_files
                    .entry(parent.to_path_buf())
                    .or_default()
                    .push((target, *size as usize));
            }
        }
    }
    let n_flush = knob_write_workers().unwrap_or(FLUSH_WORKERS).max(1);
    let mut dir_group: Vec<(PathBuf, Vec<(PathBuf, usize)>)> = dir_files.into_iter().collect();
    dir_group.sort_by(|a, b| {
        let wa: usize = a.1.iter().map(|(_, s)| *s + 100 * 1024).sum();
        let wb: usize = b.1.iter().map(|(_, s)| *s + 100 * 1024).sum();
        wb.cmp(&wa).then_with(|| a.0.cmp(&b.0))
    });
    let mut loads = vec![0usize; n_flush];
    let mut file_worker: std::collections::HashMap<PathBuf, usize> = std::collections::HashMap::new();
    for (_, files) in dir_group {
        let mut chunks: Vec<Vec<(PathBuf, usize)>> = Vec::new();
        let parts = if files.len() >= 512 && n_flush >= 2 {
            knob_split().unwrap_or(2).min(n_flush).min(files.len())
        } else {
            1
        };
        if parts <= 1 {
            chunks.push(files);
        } else {
            let per = (files.len() + parts - 1) / parts;
            let mut it = files.into_iter();
            loop {
                let c: Vec<(PathBuf, usize)> = it.by_ref().take(per).collect();
                if c.is_empty() {
                    break;
                }
                chunks.push(c);
            }
        }
        for chunk in chunks {
            let weight: usize = chunk.iter().map(|(_, sz)| *sz + 100 * 1024).sum();
            let mut w = 0usize;
            for i in 1..n_flush {
                if loads[i] < loads[w] {
                    w = i;
                }
            }
            loads[w] += weight;
            for (p, _) in chunk {
                file_worker.insert(p, w);
            }
        }
    }
    ST_WORKERS.store(n_flush as u64, AOrd::Relaxed);

    let (flush_tx, flush_rx_inner) = std::sync::mpsc::sync_channel::<Vec<(PathBuf, Vec<u8>)>>(knob_chan().unwrap_or(8));
    let flush_rx = Arc::new(Mutex::new(flush_rx_inner));
    let mut senders: Vec<std::sync::mpsc::SyncSender<Vec<(PathBuf, Vec<u8>)>>> = Vec::with_capacity(n_flush);
    for _ in 0..n_flush {
        senders.push(flush_tx.clone());
    }
    drop(flush_tx);
    let mut flushers = Vec::with_capacity(n_flush);
    for w in 0..n_flush {
        let rx = Arc::clone(&flush_rx);
        let st_start = st_t0;
        flushers.push(std::thread::spawn(move || -> NegResult<()> {
            let mut w_files = 0u64;
            let mut w_bytes = 0u64;
            let mut w_create = 0u64;
            let mut w_close = 0u64;
            loop {
                let batch = {
                    let g = rx.lock().unwrap_or_else(|p| p.into_inner());
                    g.recv()
                };
                let batch = match batch {
                    Ok(b) => b,
                    Err(_) => break,
                };
                ST_FIRST_US.fetch_min(st_start.elapsed().as_micros() as u64, AOrd::Relaxed);
                for (path, data) in &batch {
                    let t1 = Instant::now();
                    let mut f = File::create(path)
                        .map_err(|e| io_err(&format!("创建文件失败 {}", path.display()), e))?;
                    let c_us = t1.elapsed().as_micros() as u64;
                    ST_CREATE_US.fetch_add(c_us, AOrd::Relaxed);
                    w_create += c_us;
                    let t2 = Instant::now();
                    f.write_all(data).map_err(|e| io_err("写出文件失败", e))?;
                    ST_WRITE_US.fetch_add(t2.elapsed().as_micros() as u64, AOrd::Relaxed);
                    let t3 = Instant::now();
                    drop(f);
                    let cl_us = t3.elapsed().as_micros() as u64;
                    ST_CLOSE_US.fetch_add(cl_us, AOrd::Relaxed);
                    w_close += cl_us;
                    w_files += 1;
                    w_bytes += data.len() as u64;
                }
            }
            ST_LAST_US.fetch_max(st_start.elapsed().as_micros() as u64, AOrd::Relaxed);
            if let Ok(mut g) = WORK_REPORT.lock() {
                g.push(format!(
                    "{{\"w\":{},\"files\":{},\"mb\":{},\"createMs\":{},\"closeMs\":{},\"endMs\":{}}}",
                    w,
                    w_files,
                    w_bytes / 1048576,
                    w_create / 1000,
                    w_close / 1000,
                    st_start.elapsed().as_millis()
                ));
            }
            Ok(())
        }));
    }
    let send_batch = |batch: &mut Vec<(PathBuf, Vec<u8>)>,
                      batch_bytes: &mut u64|
     -> NegResult<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let b = std::mem::take(batch);
        *batch_bytes = 0;
        let mut routes: Vec<Vec<(PathBuf, Vec<u8>)>> = (0..n_flush).map(|_| Vec::new()).collect();
        for item in b {
            let w = file_worker.get(&item.0).copied().unwrap_or(0);
            routes[w].push(item);
        }
        for (w, items) in routes.into_iter().enumerate() {
            if items.is_empty() {
                continue;
            }
            let ts = Instant::now();
            let r = senders[w].send(items);
            ST_SEND_US.fetch_add(ts.elapsed().as_micros() as u64, AOrd::Relaxed);
            r.map_err(|_| NegError::Io("写出文件失败：刷盘线程已退出".into()))?;
        }
        Ok(())
    };

    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut batch: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut batch_bytes = 0u64;

    let result: NegResult<()> = (|| {
        for (is_dir, rel, size) in entries {
            let target = out_dir.join(&rel);
            if is_dir {
                // 目录已在预创建阶段建立；计数仍按条目原样统计（重复也计数）。
                dirs += 1;
            } else if size >= BIG_FILE {
                ST_BIG.fetch_add(1, AOrd::Relaxed);
                let tb0 = Instant::now();
                // 大文件之前必须先把挂起的小文件批次交出去。
                send_batch(&mut batch, &mut batch_bytes)?;
                // 大文件：单独一个写盘线程顺序写（实测比多线程按偏移写还快），
                // 缓冲循环复用，不再每块重新分配清零 4MB。
                let fout = File::create(&target)
                    .map_err(|e| io_err(&format!("创建文件失败 {}", target.display()), e))?;
                let res: NegResult<()> = std::thread::scope(|scope| {
                    let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize)>(4);
                    let (free_tx, free_rx) = std::sync::mpsc::channel::<Vec<u8>>();
                    let writer = scope.spawn(move || -> io::Result<()> {
                        let mut fout = fout;
                        while let Ok((buf, n)) = job_rx.recv() {
                            fout.write_all(&buf[..n])?;
                            let _ = free_tx.send(buf);
                        }
                        fout.flush()
                    });
                    let mut read_res: NegResult<()> = Ok(());
                    let mut free: Vec<Vec<u8>> = Vec::new();
                    let mut remaining = size;
                    while remaining > 0 {
                        let want = remaining.min((4 << 20) as u64) as usize;
                        let mut data = match free.pop() {
                            Some(b) => b,
                            None => vec![0u8; 4 << 20],
                        };
                        if let Err(e) = r.read_exact(&mut data[..want]) {
                            read_res = Err(if e.kind() == io::ErrorKind::UnexpectedEof {
                                NegError::Corrupt
                            } else {
                                io_err("读取归档失败", e)
                            });
                            break;
                        }
                        if job_tx.send((data, want)).is_err() {
                            read_res = Err(io_err(
                                "写出文件失败",
                                io::Error::new(io::ErrorKind::BrokenPipe, "写盘线程已退出"),
                            ));
                            break;
                        }
                        free.extend(free_rx.try_iter());
                        remaining -= want as u64;
                    }
                    drop(job_tx);
                    let write_res = match writer.join() {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(e)) => Err(io_err("写出文件失败", e)),
                        Err(_) => Err(NegError::Io("写出文件失败：写盘线程异常退出".into())),
                    };
                    read_res.and(write_res)
                });
                res?;
                ST_BIG_US.fetch_add(tb0.elapsed().as_micros() as u64, AOrd::Relaxed);
                files += 1;
            } else {
                // 小文件：按归档顺序完整读入内存攒批，读不满即视为归档损坏。
                let mut data = vec![0u8; size as usize];
                r.read_exact(&mut data).map_err(|_| NegError::Corrupt)?;
                batch_bytes += size;
                batch.push((target, data));
                files += 1;
                if batch_bytes >= BATCH_BYTES || batch.len() >= BATCH_FILES {
                    send_batch(&mut batch, &mut batch_bytes)?;
                }
            }
        }
        send_batch(&mut batch, &mut batch_bytes)?;
        ST_DECODER_END_US.store(st_t0.elapsed().as_micros() as u64, AOrd::Relaxed);
        Ok(())
    })();
    drop(senders);
    let mut flushed: NegResult<()> = Ok(());
    for h in flushers {
        let r = match h.join() {
            Ok(r) => r,
            Err(_) => Err(NegError::Io("写出文件失败：刷盘线程异常退出".into())),
        };
        if let Err(e) = r {
            if flushed.is_ok() {
                flushed = Err(e);
            }
        }
    }
    result?;
    flushed?;
    Ok((files, dirs))
}

/// 还原相对路径的安全校验：拒绝绝对路径、.. 回溯、盘符与反斜杠。
fn safe_rel(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.len() > 4096 {
        return None;
    }
    let mut path = PathBuf::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        if seg.contains(':') || seg.contains('\\') {
            return None;
        }
        path.push(seg);
    }
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(path)
}

/// 给界面用：统计文件夹里有多少文件、多大。
pub fn scan_dir(root: &Path) -> NegResult<(u64, u64)> {
    let entries = collect_dir(root)?;
    let files = entries.iter().filter(|e| !e.dir).count() as u64;
    let bytes = entries
        .iter()
        .filter(|e| !e.dir)
        .map(|e| e.size)
        .sum::<u64>();
    Ok((files, bytes))
}

fn name_of(path: &Path) -> NegResult<String> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| NegError::Io("无法取得文件名".into()))
}

/// 输出目录用的名字：复合后缀（.tar.gz 等）整个去掉，其余等价 stem_of
fn archive_stem(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    for suf in [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz4", ".tgz", ".tbz2", ".tbz",
        ".txz", ".tzst",
    ] {
        if lower.ends_with(suf) && name.len() > suf.len() {
            return name[..name.len() - suf.len()].to_string();
        }
    }
    stem_of(path)
}

fn stem_of(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string())
}

fn out_dir_of(src: &Path, out_dir: Option<&Path>) -> PathBuf {
    out_dir
        .map(|d| d.to_path_buf())
        .unwrap_or_else(|| src.parent().unwrap_or(Path::new(".")).to_path_buf())
}

/// 门的默认输出路径：自解压门用 .exe，数据门用 .engine
pub fn default_engine_path(src: &Path, out_dir: Option<&Path>, sfx: bool) -> PathBuf {
    let ext = if sfx { "exe" } else { "engine" };
    out_dir_of(src, out_dir).join(format!("{}.{ext}", stem_of(src)))
}

/// 钥匙的默认输出路径：与源同名的 .neg
pub fn default_key_path(src: &Path, out_dir: Option<&Path>) -> PathBuf {
    out_dir_of(src, out_dir).join(format!("{}.neg", stem_of(src)))
}

/// 还原的默认输出路径：去掉 .engine；若名字已被占用就加 _restored
pub fn default_out_path(engine: &Path, out: Option<&Path>) -> PathBuf {
    if let Some(p) = out {
        return p.to_path_buf();
    }
    let dir = engine.parent().unwrap_or(Path::new("."));
    let stem = archive_stem(engine);
    let direct = dir.join(&stem);
    if !direct.exists() {
        return direct;
    }
    dir.join(format!("{stem}_restored"))
}

pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

pub fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}
