// 两个入口共用的命令行逻辑：完整版和只读版都调这里。

use std::path::Path;
use std::process::ExitCode;

use crate::error::{NegError, NegResult};
use crate::format;
use crate::ops;

pub fn run(f: impl FnOnce() -> NegResult<()>) -> ExitCode {
    match f() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("✗ [{}] {}", e.code(), e.message());
            ExitCode::FAILURE
        }
    }
}

pub fn progress() -> impl FnMut(u64, u64) {
    let mut last = 0u64;
    move |done, total| {
        if total == 0 {
            return;
        }
        let pct = done * 100 / total;
        if pct >= last + 10 || (done == total && pct > last) {
            last = pct;
            println!("  {pct}%");
        }
    }
}

pub fn pack(
    file: &Path,
    out_dir: Option<&Path>,
    password: Option<&str>,
    sfx: bool,
    lz4: bool,
    fast: bool,
    zstd: bool,
    no_key: bool,
) -> NegResult<()> {
    if !file.exists() {
        return Err(NegError::Io(format!(
            "找不到要打包的：{}",
            file.display()
        )));
    }
    // 不带钥匙的包必须是可双击的门，否则没有东西能识别它
    let sfx = sfx || no_key;
    let engine = ops::default_engine_path(file, out_dir, sfx);
    let key = ops::default_key_path(file, out_dir);
    if engine == file || key == file {
        return Err(NegError::Io("输出会覆盖源路径，请换个输出目录".into()));
    }

    println!("门   {}", file.display());
    let info = ops::pack(
        file,
        &engine,
        if no_key { None } else { Some(&key) },
        password,
        sfx,
        lz4,
        fast,
        zstd,
        &mut progress(),
    )?;

    println!();
    println!("✓ 解压器  {}", info.engine.display());
    println!(
        "        {} 字节（{}）{}",
        ops::commas(info.size),
        ops::human_size(info.size),
        if info.is_sfx { "，另加启动器" } else { "" }
    );
    if let Some(data) = &info.data_file {
        println!("✓ 数据    {}", data.display());
        println!(
            "        体积超过 {}，exe 只放启动器，数据单独装。两个文件要放在一起。",
            ops::human_size(ops::MAX_SFX_SELF)
        );
    }
    if info.is_lz4 {
        println!(
            "        明文 {} → 门内 {}（省下 {}）",
            ops::human_size(info.plain_size),
            ops::human_size(info.size),
            ops::human_size(info.plain_size.saturating_sub(info.size))
        );
    }
    if info.is_dir {
        println!("        文件夹：{} 个文件，{} 个子目录", info.files, info.dirs);
    }
    if let Some(key_path) = &info.key_file {
        println!("✓ 钥匙    {}", key_path.display());
        println!(
            "        1,024 字节（{}）",
            if info.password {
                "密码保护，钥匙里没有明文种子"
            } else {
                "无密码，钥匙即钥匙"
            }
        );
    }
    println!();
    if info.is_sfx {
        if info.locked {
            println!("这是一扇自解压门：双击它就能打开界面，把钥匙插进去。");
            println!("门里带的是只读启动器，没有打包功能。");
        } else if info.password {
            println!("这是一个需要密码的包：双击后输入密码即可还原，不需要钥匙。");
        } else {
            println!("这是一个双击即开的包：对方不需要钥匙，也不需要装任何东西。");
        }
    }
    if info.locked {
        println!("提醒：钥匙丢了，门就打不开。这是设计，不是 bug。");
    }
    Ok(())
}

pub fn unpack(
    engine: &Path,
    key: Option<&Path>,
    out: Option<&Path>,
    password: Option<&str>,
) -> NegResult<()> {
    // 拆分模式：传入的可能是小启动器，真实数据在同名 .negdata
    let resolved = ops::resolve_package(engine);
    let engine = resolved.as_deref().unwrap_or(engine);
    let out = ops::default_out_path(engine, out);
    println!("解压器 {}", engine.display());

    // 旧格式（zip / 7z）：能解，但速度受格式里的算法限制
    if let Some(kind) = ops::legacy_kind(engine) {
        println!("包     {}（{} 格式）", engine.display(), kind.name());
        println!("说明   {} 格式，{}", kind.name(), kind.speed_hint());
        println!("       {}", kind.why_slow());
        let info = ops::unpack_legacy(engine, &out, password, &mut progress())?;
        println!();
        println!("✓ 已还原 {}", info.out.display());
        println!("        {} 个文件 / {} 个目录", info.files, info.dirs);
        return Ok(());
    }

    // 不上锁的包：没有密码就直接解，有密码就先验密码
    let unlocked = matches!(ops::sfx_info(engine), Some(i) if !i.locked);
    let info = if unlocked {
        let needs_pw = matches!(ops::sfx_info(engine), Some(i) if i.password);
        println!(
            "包     {}（不上锁{}）",
            engine.display(),
            if needs_pw { "，但有密码" } else { "，直接解" }
        );
        ops::unpack_plain(engine, &out, password, &mut progress())?
    } else {
        let key = key.ok_or(NegError::NoKey)?;
        println!("钥匙   {}", key.display());
        ops::unpack(engine, key, &out, password, &mut progress())?
    };

    println!();
    println!("✓ 已还原 {}", info.out.display());
    if info.is_dir {
        println!("        文件夹：{} 个文件，{} 个子目录", info.files, info.dirs);
    } else {
        let size = std::fs::metadata(&info.out).map(|m| m.len()).unwrap_or(0);
        println!(
            "        {} 字节（{}）",
            ops::commas(size),
            ops::human_size(size)
        );
    }
    if !unlocked {
        println!("        完整性校验通过");
    }
    Ok(())
}

pub fn info(key: &Path) -> NegResult<()> {
    let k = ops::read_key(key)?;
    println!("钥匙 {}", key.display());
    println!("  格式        pakgate v{}", format::VERSION);
    println!(
        "  类型        {}",
        if k.is_dir() { "文件夹归档" } else { "单文件" }
    );
    println!(
        "  保护        {}",
        if k.needs_password() {
            format!("密码保护（PBKDF2 {} 轮）", k.iter)
        } else {
            "无密码（钥匙即钥匙）".to_string()
        }
    );
    println!("  块大小      {}", ops::human_size(k.block_size as u64));
    println!(
        "  明文大小    {} 字节（{}）",
        ops::commas(k.size),
        ops::human_size(k.size)
    );
    println!("  校验值      {}", ops::hex(&k.digest));
    if k.needs_password() {
        println!("  种子        由密码派生，不存明文");
    } else {
        println!("  种子        {}", ops::hex(&k.seed[..8]));
    }
    Ok(())
}
