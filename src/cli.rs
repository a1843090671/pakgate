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
    passwords: &[String],
    deep: bool,
) -> NegResult<()> {
    // 拆分模式：传入的可能是小启动器，真实数据在同名 .negdata
    let resolved = ops::resolve_package(engine);
    let engine = resolved.as_deref().unwrap_or(engine);
    let out = ops::default_out_path(engine, out);
    println!("打开   {}", engine.display());
    let mut verified = false;
    // 命令行给的密码按顺序用：外层先用掉一个，套娃里每层再拿一个
    let mut next_pw = 0usize;
    let take_pw = |next: &mut usize| -> Option<String> {
        let p = passwords.get(*next).cloned();
        if p.is_some() {
            *next += 1;
        }
        p
    };

    // 先看文件头：改过后缀（比如 photo.png 其实是 zip）也认得
    let mut outer_pw: Option<String> = None;
    let info = match ops::sniff(engine) {
        Some(ops::Kind::Zip) | Some(ops::Kind::SevenZ) => {
            let kind = ops::sniff_legacy(engine).unwrap();
            println!(
                "格式   {}（按文件头认出来的，后缀是什么不影响）",
                kind.name()
            );
            println!("       {}", kind.why_slow());
            let mut pw: Option<String> = None;
            loop {
                match ops::unpack_legacy(engine, &out, pw.as_deref(), &mut progress()) {
                    Ok(info) => {
                        outer_pw = pw.clone();
                        break info;
                    }
                    Err(e) => {
                        if pw.is_some() || !ops::looks_like_password(&e) {
                            return Err(e);
                        }
                        match take_pw(&mut next_pw).or_else(|| prompt(1, kind.name())) {
                            Some(p) => pw = Some(p),
                            None => return Err(e),
                        }
                    }
                }
            }
        }
        Some(ops::Kind::Rar) => {
            return Err(NegError::Io(
                "rar 暂时解不了：先用别的工具把里面的 zip / 7z 取出来".into(),
            ))
        }
        Some(ops::Kind::Data) => {
            let key = key.ok_or(NegError::NoKey)?;
            println!("钥匙   {}", key.display());
            verified = true;
            let pw = take_pw(&mut next_pw).or_else(|| prompt(1, "pakgate 数据"));
            outer_pw = pw.clone();
            ops::unpack(engine, key, &out, pw.as_deref(), &mut progress())?
        }
        _ => {
            let unlocked = matches!(ops::sfx_info(engine), Some(i) if !i.locked);
            if unlocked {
                let needs_pw = matches!(ops::sfx_info(engine), Some(i) if i.password);
                println!(
                    "包     {}（不上锁{}）",
                    engine.display(),
                    if needs_pw { "，但有密码" } else { "，直接解" }
                );
                let pw = if needs_pw {
                    take_pw(&mut next_pw).or_else(|| prompt(1, "pakgate 门"))
                } else {
                    None
                };
                outer_pw = pw.clone();
                ops::unpack_plain(engine, &out, pw.as_deref(), &mut progress())?
            } else {
                let key = key.ok_or(NegError::NoKey)?;
                println!("钥匙   {}", key.display());
                verified = true;
                let pw = take_pw(&mut next_pw).or_else(|| prompt(1, "pakgate 门"));
                outer_pw = pw.clone();
                ops::unpack(engine, key, &out, pw.as_deref(), &mut progress())?
            }
        }
    };

    println!();
    println!("✓ 已还原 {}", info.out.display());
    let mut files = info.files;
    let mut dirs = info.dirs;
    if info.is_dir {
        println!("        文件夹：{} 个文件，{} 个子目录", files, dirs);
    } else {
        let size = std::fs::metadata(&info.out).map(|m| m.len()).unwrap_or(0);
        println!(
            "        {} 字节（{}）",
            ops::commas(size),
            ops::human_size(size)
        );
    }
    if verified {
        println!("        完整性校验通过");
    }

    if deep {
        let nested = ops::unpack_nested(
            &info.out,
            outer_pw.as_deref(),
            |layer, kind, retry| {
                if retry {
                    println!("      第 {layer} 层（{kind}）：上一个密码不对，再试一次");
                }
                let pw = take_pw(&mut next_pw).or_else(|| prompt(layer, kind));
                if pw.is_some() {
                    println!("      第 {layer} 层（{kind}）已给密码");
                }
                pw
            },
            &mut progress(),
        )?;
        if nested.layers > 0 {
            files = nested.files;
            dirs = nested.dirs;
            println!();
            println!("✓ 里面还套了 {} 层，已经一路解到底", nested.layers);
            if info.out.is_dir() {
                println!("        最终：{} 个文件，{} 个目录", files, dirs);
            }
        }
    }
    Ok(())
}

/// 当场问第 N 层的密码；不是终端就直接放弃。
fn prompt(layer: u32, kind: &str) -> Option<String> {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return None;
    }
    print!("第 {layer} 层（{kind}）需要密码，输入后回车：");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).ok()?;
    let line = line.trim_end_matches(['\r', '\n']).to_string();
    if line.is_empty() {
        None
    } else {
        Some(line)
    }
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
