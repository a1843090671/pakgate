use std::fmt;

/// 统一错误：每个变体对应一个稳定错误码，界面与命令行共用。
#[derive(Debug)]
pub enum NegError {
    /// 钥匙文件不存在
    NoKey,
    /// 钥匙文件无效（不是我们的钥匙，或已损坏）
    BadKey,
    /// 解压器文件不存在
    NoEngine,
    /// 解压器与钥匙对不上
    BadEngine,
    /// 数据校验失败
    Corrupt,
    /// 钥匙带了密码，但没提供
    NeedPassword,
    /// 密码不对
    BadPassword,
    /// 其它 IO 问题，附带中文说明
    Io(String),
}

pub type NegResult<T> = Result<T, NegError>;

impl NegError {
    pub fn code(&self) -> &'static str {
        match self {
            NegError::NoKey => "ERR_NO_KEY",
            NegError::BadKey => "ERR_BAD_KEY",
            NegError::NoEngine => "ERR_NO_ENGINE",
            NegError::BadEngine => "ERR_BAD_ENGINE",
            NegError::Corrupt => "ERR_CORRUPT",
            NegError::NeedPassword => "ERR_NEED_PASSWORD",
            NegError::BadPassword => "ERR_BAD_PASSWORD",
            NegError::Io(_) => "ERR_IO",
        }
    }

    pub fn message(&self) -> String {
        match self {
            NegError::NoKey => "找不到钥匙文件。门在这里，钥匙没了。".into(),
            NegError::BadKey => "这不是一把有效的钥匙（或者已经损坏）。".into(),
            NegError::NoEngine => "找不到解压器文件。".into(),
            NegError::BadEngine => "这个解压器与钥匙对不上（大小不符）。".into(),
            NegError::Corrupt => {
                "校验失败：钥匙与解压器不匹配，还原出的数据已丢弃。".into()
            }
            NegError::NeedPassword => "这把钥匙带了密码，得先输入密码。".into(),
            NegError::BadPassword => "密码不对，门没开。".into(),
            NegError::Io(msg) => msg.clone(),
        }
    }
}

impl fmt::Display for NegError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code(), self.message())
    }
}

impl std::error::Error for NegError {}
