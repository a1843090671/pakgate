use sha2::Sha256;

use crate::error::{NegError, NegResult};

/// 钥匙文件头部魔数
pub const MAGIC: [u8; 8] = *b"NEGENT04";
/// 格式版本：v4 = 可选的 LZ4 压缩层
pub const VERSION: u32 = 4;
/// 钥匙文件固定大小
pub const KEY_SIZE: usize = 1024;
/// 有效头部长度，其余为随机填充
pub const HEADER_SIZE: usize = 160;
/// 默认分块大小，4MB，天然对齐 4KB
pub const DEFAULT_BLOCK: u32 = 4 * 1024 * 1024;
/// 密码派生默认迭代次数
pub const DEFAULT_ITER: u32 = 200_000;

/// 钥匙受密码保护：种子由密码派生，钥匙里不存明文种子
pub const FLAG_PASSWORD: u32 = 1 << 0;
/// 门里装的是文件夹归档，而不是单个文件
pub const FLAG_DIR: u32 = 1 << 1;
/// 门里的数据先过 LZ4 压缩再加密
pub const FLAG_LZ4: u32 = 1 << 2;
/// 极速模式：门里是分块 LZ4（每块独立，压缩可以多线程并行）
pub const FLAG_CHUNKED: u32 = 1 << 3;
/// 门里的分块内容是 zstd（体积更小，解压同样可并行）
pub const FLAG_ZSTD: u32 = 1 << 4;

/// PBKDF2-HMAC-SHA256 从密码派生 32 字节种子。
pub fn derive_seed(password: &str, salt: &[u8; 16], iter: u32) -> [u8; 32] {
    let mut seed = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iter, &mut seed);
    seed
}

/// 种子校验值：密码输错或钥匙损坏时能立刻发现，不用等整包解完。
pub fn check_of(seed: &[u8; 32]) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(seed);
    hasher.update(b"ng-check");
    let out = hasher.finalize();
    let mut check = [0u8; 16];
    check.copy_from_slice(&out.as_bytes()[..16]);
    check
}

/// 一把钥匙：记录门里装了什么、怎么开、开出来该长什么样。
pub struct Key {
    pub flags: u32,
    pub block_size: u32,
    /// 门里数据段的长度（压缩后的字节数）
    pub size: u64,
    pub iter: u32,
    pub salt: [u8; 16],
    pub check: [u8; 16],
    pub seed: [u8; 32],
    pub digest: [u8; 32],
    /// 还原出来的明文长度
    pub plain_size: u64,
}

impl Key {
    pub fn needs_password(&self) -> bool {
        self.flags & FLAG_PASSWORD != 0
    }

    pub fn is_dir(&self) -> bool {
        self.flags & FLAG_DIR != 0
    }

    pub fn is_lz4(&self) -> bool {
        self.flags & FLAG_LZ4 != 0
    }

    /// 极速模式的分块 LZ4：解压侧要按块读，不能当普通 LZ4 流解。
    pub fn is_chunked(&self) -> bool {
        self.flags & FLAG_CHUNKED != 0
    }

    /// 分块内容是不是 zstd。
    pub fn is_zstd(&self) -> bool {
        self.flags & FLAG_ZSTD != 0
    }

    /// 序列化为固定的 1024 字节，尾部用系统随机源填充。
    pub fn to_bytes(&self) -> std::io::Result<[u8; KEY_SIZE]> {
        let mut buf = [0u8; KEY_SIZE];
        buf[0..8].copy_from_slice(&MAGIC);
        buf[8..12].copy_from_slice(&VERSION.to_be_bytes());
        buf[12..16].copy_from_slice(&self.flags.to_be_bytes());
        buf[16..20].copy_from_slice(&self.block_size.to_be_bytes());
        buf[20..28].copy_from_slice(&self.size.to_be_bytes());
        buf[28..32].copy_from_slice(&self.iter.to_be_bytes());
        buf[32..48].copy_from_slice(&self.salt);
        buf[48..64].copy_from_slice(&self.check);
        buf[64..96].copy_from_slice(&self.seed);
        buf[96..128].copy_from_slice(&self.digest);
        buf[128..136].copy_from_slice(&self.plain_size.to_be_bytes());
        getrandom::getrandom(&mut buf[HEADER_SIZE..])
            .map_err(|e| std::io::Error::other(format!("随机填充失败：{e}")))?;
        Ok(buf)
    }

    /// 解析钥匙，任何字段异常都视为无效钥匙。
    pub fn parse(bytes: &[u8]) -> NegResult<Key> {
        if bytes.len() != KEY_SIZE || bytes[0..8] != MAGIC {
            return Err(NegError::BadKey);
        }
        let version = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
        if version != VERSION {
            return Err(NegError::BadKey);
        }
        let flags = u32::from_be_bytes(bytes[12..16].try_into().unwrap());
        if flags & !(FLAG_PASSWORD | FLAG_DIR | FLAG_LZ4 | FLAG_CHUNKED | FLAG_ZSTD) != 0 {
            return Err(NegError::BadKey);
        }
        let block_size = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        if block_size < 4096 || block_size > 256 * 1024 * 1024 || block_size % 4096 != 0 {
            return Err(NegError::BadKey);
        }
        let size = u64::from_be_bytes(bytes[20..28].try_into().unwrap());
        let iter = u32::from_be_bytes(bytes[28..32].try_into().unwrap());
        if flags & FLAG_PASSWORD != 0 && (iter == 0 || iter > 10_000_000) {
            return Err(NegError::BadKey);
        }

        let mut salt = [0u8; 16];
        salt.copy_from_slice(&bytes[32..48]);
        let mut check = [0u8; 16];
        check.copy_from_slice(&bytes[48..64]);
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes[64..96]);
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&bytes[96..128]);
        let plain_size = u64::from_be_bytes(bytes[128..136].try_into().unwrap());

        Ok(Key {
            flags,
            block_size,
            size,
            iter,
            salt,
            check,
            seed,
            digest,
            plain_size,
        })
    }

    /// 拿到真正用来开门的种子：有密码就从密码派生并校验，没密码直接用。
    pub fn resolve_seed(&self, password: Option<&str>) -> NegResult<[u8; 32]> {
        if self.needs_password() {
            let password = password
                .filter(|p| !p.is_empty())
                .ok_or(NegError::NeedPassword)?;
            let seed = derive_seed(password, &self.salt, self.iter);
            if check_of(&seed) != self.check {
                return Err(NegError::BadPassword);
            }
            Ok(seed)
        } else {
            if check_of(&self.seed) != self.check {
                return Err(NegError::BadKey);
            }
            Ok(self.seed)
        }
    }
}
