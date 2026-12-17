use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use aes::Aes256;
use blake3::Hasher;
use ctr::cipher::{KeyIvInit, StreamCipher};
use ctr::Ctr64BE;
use rayon::prelude::*;

type AesCtr = Ctr64BE<Aes256>;

/// 加密缓冲里同时攒几个块，这些块一起并行加密。只影响内存与并行度，不影响格式。
const PAR_BLOCKS: usize = 8;

/// 超过这个长度才值得把哈希扔进线程池（太小的块并行反而更慢）。
const HASH_PAR_MIN: usize = 256 * 1024;

/// 落盘时的单片大小：大块一次写下去，页缓存处理反而更慢。
const WRITE_SLICE: usize = 1 << 20;

fn hash_feed(hasher: &mut Hasher, data: &[u8]) {
    if data.len() >= HASH_PAR_MIN {
        hasher.update_rayon(data);
    } else {
        hasher.update(data);
    }
}

/// 用 AES-256-CTR 对一块数据原地异或。AES-NI 硬件加速，速度远超软件哈希。
/// 每块以块序号作为 IV 前缀，保证整条流唯一、可随机访问。
/// 加密与解密是同一个操作。
pub fn apply_keystream(seed: &[u8; 32], index: u64, data: &mut [u8]) {
    let mut iv = [0u8; 16];
    iv[..8].copy_from_slice(&index.to_be_bytes());
    let mut cipher = AesCtr::new_from_slices(seed, &iv).expect("密钥与 IV 长度固定");
    cipher.apply_keystream(data);
}

/// 尽力读满一块，短读继续读，遇到 EOF 返回已读数量。
fn read_block(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = r.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// 加密写入器：明文进来先攒着，攒够若干整块后多线程并行异或，
/// 整批丢给后台线程顺序写盘（读盘与写盘重叠进行），明文校验值在加密前算。
/// 块边界只由流位置决定（每块固定 block 字节、从流开头算起），
/// 与写入的切分方式、缓冲里攒几块、后台何时落盘都无关，产物格式与旧版完全一致。
pub struct KeystreamWriter<W: Write + Send + 'static, P: FnMut(u64, u64)> {
    /// 送给写盘线程的活：Some((缓冲, 长度)) 是数据，None 表示收尾
    tx: Option<Sender<Option<(Vec<u8>, usize)>>>,
    /// 写盘线程用空缓冲换走满缓冲
    free_rx: Receiver<Vec<u8>>,
    /// 写盘线程收尾时把底层写入器和结果还回来
    done_rx: Receiver<(W, io::Result<()>)>,
    seed: [u8; 32],
    block: usize,
    buf: Vec<u8>,
    spare: Option<Vec<u8>>,
    fill: usize,
    index: u64,
    hasher: Hasher,
    total: u64,
    written: u64,
    progress: P,
}

impl<W: Write + Send + 'static, P: FnMut(u64, u64)> KeystreamWriter<W, P> {
    pub fn new(inner: W, seed: [u8; 32], block: usize, total: u64, progress: P) -> Self {
        let (tx, work_rx) = mpsc::channel::<Option<(Vec<u8>, usize)>>();
        let (free_tx, free_rx) = mpsc::channel::<Vec<u8>>();
        let (done_tx, done_rx) = mpsc::channel::<(W, io::Result<()>)>();
        // 专门的写盘线程：只管顺序落盘，把读盘/加密的时间腾出来
        thread::spawn(move || {
            let mut inner = inner;
            let mut result = Ok(());
            while let Ok(job) = work_rx.recv() {
                let Some((buf, n)) = job else { break };
                // 一次塞给系统缓冲太多反而慢（页缓存要成片处理），
                // 按 1MB 切片写，实测比整批 32MB 快一截
                let mut failed = None;
                for part in buf[..n].chunks(WRITE_SLICE) {
                    if let Err(e) = inner.write_all(part) {
                        failed = Some(e);
                        break;
                    }
                }
                if let Some(e) = failed {
                    result = Err(e);
                    break;
                }
                // 缓冲还回去循环用；主线程已经不在了就收工
                if free_tx.send(buf).is_err() {
                    break;
                }
            }
            if result.is_ok() {
                result = inner.flush();
            }
            let _ = done_tx.send((inner, result));
        });
        let cap = block * PAR_BLOCKS;
        Self {
            tx: Some(tx),
            free_rx,
            done_rx,
            seed,
            block,
            buf: vec![0u8; cap],
            spare: None,
            fill: 0,
            index: 0,
            hasher: Hasher::new(),
            total,
            written: 0,
            progress,
        }
    }

    fn blank(&self) -> Vec<u8> {
        vec![0u8; self.block * PAR_BLOCKS]
    }

    /// 把缓冲里的数据算完校验值、并行加密，交给写盘线程。
    /// `all` 为假时只处理完整的块（缓冲满时必然如此）；
    /// `all` 为真时连尾部不足一块的数据一起处理（收尾）。
    fn spill(&mut self, all: bool) -> std::io::Result<()> {
        if self.fill == 0 {
            return Ok(());
        }
        let n = if all {
            self.fill
        } else {
            self.fill / self.block * self.block
        };
        if n == 0 {
            return Ok(());
        }
        hash_feed(&mut self.hasher, &self.buf[..n]);
        let (seed, base, block) = (self.seed, self.index, self.block);
        self.buf[..n]
            .par_chunks_mut(block)
            .enumerate()
            .for_each(|(i, chunk)| apply_keystream(&seed, base + i as u64, chunk));

        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "写入器已经收尾"))?;
        let buf = std::mem::take(&mut self.buf);
        tx.send(Some((buf, n)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "写盘线程已退出"))?;
        // 换一块干净缓冲继续接明文，优先用写盘线程还回来的。
        // 没有闲置缓冲就在这里等——写盘本来就是我们这一侧最慢的环节，
        // 等它一下比反复申请新内存（还要清零）划算得多。
        self.buf = match self.spare.take() {
            Some(b) => b,
            None => self.free_rx.recv().unwrap_or_else(|_| self.blank()),
        };
        self.spare = self.free_rx.try_recv().ok();

        self.index = base + (n.div_ceil(block)) as u64;
        self.written += n as u64;
        self.fill = 0;
        (self.progress)(self.written, self.total);
        Ok(())
    }

    /// 收尾：写出最后不足块的数据，返回底层写入器、流校验值与写入字节数。
    pub fn finish(mut self) -> std::io::Result<(W, [u8; 32], u64)> {
        self.spill(true)?;
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(None);
        }
        let (inner, result) = self
            .done_rx
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "写盘线程已退出"))?;
        result?;
        let digest = *self.hasher.finalize().as_bytes();
        Ok((inner, digest, self.written))
    }
}

impl<W: Write + Send + 'static, P: FnMut(u64, u64)> Write for KeystreamWriter<W, P> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut rest = data;
        while !rest.is_empty() {
            let space = self.buf.len() - self.fill;
            let take = space.min(rest.len());
            self.buf[self.fill..self.fill + take].copy_from_slice(&rest[..take]);
            self.fill += take;
            rest = &rest[take..];
            if self.fill == self.buf.len() {
                self.spill(false)?;
            }
        }
        Ok(data.len())
    }

    /// 数据都还在缓冲里躺着，这里没有什么可刷的（收尾走 finish）。
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 解密读取器：一次读一批密文，多线程并行解出明文，再按顺序喂给调用方。
/// 块边界只由流位置决定，和写入侧完全一致。
pub struct KeystreamReader<R: Read, P: FnMut(u64, u64)> {
    inner: R,
    seed: [u8; 32],
    block: usize,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    index: u64,
    hasher: Hasher,
    total: u64,
    consumed: u64,
    progress: P,
}

impl<R: Read, P: FnMut(u64, u64)> KeystreamReader<R, P> {
    pub fn new(inner: R, seed: [u8; 32], block: usize, total: u64, progress: P) -> Self {
        Self {
            inner,
            seed,
            block,
            buf: vec![0u8; block * PAR_BLOCKS],
            pos: 0,
            len: 0,
            index: 0,
            hasher: Hasher::new(),
            total,
            consumed: 0,
            progress,
        }
    }

    fn refill(&mut self) -> std::io::Result<()> {
        let n = read_block(&mut self.inner, &mut self.buf)?;
        if n == 0 {
            self.pos = 0;
            self.len = 0;
            return Ok(());
        }
        let (seed, base, block) = (self.seed, self.index, self.block);
        self.buf[..n]
            .par_chunks_mut(block)
            .enumerate()
            .for_each(|(i, chunk)| apply_keystream(&seed, base + i as u64, chunk));
        hash_feed(&mut self.hasher, &self.buf[..n]);
        self.index = base + n.div_ceil(block) as u64;
        self.consumed += n as u64;
        self.pos = 0;
        self.len = n;
        (self.progress)(self.consumed, self.total);
        Ok(())
    }

    /// 读完之后取明文校验值。
    pub fn digest(&self) -> [u8; 32] {
        *self.hasher.clone().finalize().as_bytes()
    }
}

impl<R: Read, P: FnMut(u64, u64)> Read for KeystreamReader<R, P> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos == self.len {
            self.refill()?;
            if self.len == 0 {
                return Ok(0);
            }
        }
        let n = (self.len - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}
