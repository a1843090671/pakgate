// pakgate 安卓原生内核：把 Rust 核心（pakgate 格式 + zip/7z/rar/tar/gz/bz2/xz/zst/lz4）
// 编成 .so，给 WebView 壳通过 JNI 调用。界面仍然在 docs/index.html 里。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jstring};
use jni::JNIEnv;
use pakgate::error::{NegError, NegResult};
use pakgate::ops;

static PROG_DONE: AtomicU64 = AtomicU64::new(0);
static PROG_TOTAL: AtomicU64 = AtomicU64::new(0);

fn jstr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn err_json(code: &str, msg: &str) -> String {
    format!("{{\"ok\":false,\"code\":{},\"error\":{}}}", jstr(code), jstr(msg))
}

fn js_str<'a>(env: &mut JNIEnv<'a>, s: &JString<'a>) -> String {
    env.get_string(s).map(|v| v.into()).unwrap_or_default()
}

/// 输出目录名：和桌面版一样，按压缩包名字去掉后缀
fn stem(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for suf in [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz4", ".tgz", ".tbz2", ".tbz", ".txz",
        ".tzst",
    ] {
        if lower.ends_with(suf) && name.len() > suf.len() {
            return name[..name.len() - suf.len()].to_string();
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => {
            if name.is_empty() {
                "output".to_string()
            } else {
                name.to_string()
            }
        }
    }
}

/// LZ4 专属版辅助：只看文件头魔数，判断它是不是旧格式压缩包（zip/7z/rar/tar/gz/bz2/xz/zst/lz4）。
/// 上锁数据文件（.engine）头是密文，不会命中这里，所以没给钥匙时仍按「上锁了」提示。
#[cfg(not(feature = "legacy"))]
fn looks_like_legacy_magic(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = fs::File::open(path) else { return false };
    let mut b = [0u8; 512];
    let n = f.read(&mut b).unwrap_or(0);
    let h = &b[..n];
    h.starts_with(b"PK\x03\x04")
        || h.starts_with(b"PK\x05\x06")
        || h.starts_with(b"7z\xBC\xAF\x27\x1C")
        || h.starts_with(b"Rar!\x1A\x07")
        || h.starts_with(b"\x1f\x8b")
        || h.starts_with(b"BZh")
        || h.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0])
        || h.starts_with(&[0x28, 0xB5, 0x2F, 0xFD])
        || h.starts_with(&[0x04, 0x22, 0x4D, 0x18])
        || (h.len() >= 262 && &h[257..262] == b"ustar")
}

fn describe_format(engine: &Path) -> String {
    #[cfg(feature = "legacy")]
    if let Some(k) = ops::legacy_kind(engine).or_else(|| ops::sniff_legacy(engine)) {
        return k.name().to_string();
    }
    if let Some(info) = ops::sfx_info(engine) {
        let comp = if info.zstd {
            "zstd 分块"
        } else if info.lz4 {
            if info.chunked {
                "极速 LZ4"
            } else {
                "LZ4"
            }
        } else {
            "不压缩"
        };
        let prot = if info.locked {
            "上锁"
        } else if info.password {
            "有密码"
        } else {
            "无密码"
        };
        return format!("pakgate · {comp} · {prot}");
    }
    if matches!(ops::sniff(engine), Some(ops::Kind::Data)) {
        return "pakgate · 上锁数据".to_string();
    }
    "未知".to_string()
}

fn dir_stats(dir: &Path) -> (u64, u64) {
    let mut size = 0u64;
    let mut count = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = entry.metadata() {
                size += m.len();
                count += 1;
            }
        }
    }
    (size, count)
}

fn friendly_error(e: &NegError, had_pw: bool) -> String {
    match e {
        NegError::NoKey => "这个包上锁了：把 1KB 的 .neg 钥匙文件和它一起选上。".into(),
        NegError::BadKey => "钥匙文件不对（不是 pakgate 的钥匙，或者坏了）。".into(),
        NegError::NeedPassword => "这个包有密码，填上再解。".into(),
        NegError::BadPassword => "密码不对，打不开。".into(),
        _ => {
            if ops::looks_like_password(e) {
                if had_pw {
                    "密码不对，或者压缩包损坏了。".into()
                } else {
                    "这个包有密码，填上再解。".into()
                }
            } else {
                e.message()
            }
        }
    }
}

fn spawn_trash_delete(tp: PathBuf) {
    std::thread::spawn(move || {
        if tp.is_dir() {
            let _ = fs::remove_dir_all(&tp);
        } else {
            let _ = fs::remove_file(&tp);
        }
    });
}

/// 解包核心：返回给 Java 的 JSON。out_root 是应用缓存里的空目录，实际结果在 out_root/<name>。
pub fn unpack_impl(pkg: &str, key: &str, password: &str, out_root: &str) -> String {
    let t0 = Instant::now();
    PROG_DONE.store(0, Ordering::Relaxed);
    PROG_TOTAL.store(0, Ordering::Relaxed);

    let pkg_path = Path::new(pkg);
    let resolved = ops::resolve_package(pkg_path);
    let engine = resolved.as_deref().unwrap_or(pkg_path);
    let key_path = if key.is_empty() { None } else { Some(Path::new(key)) };
    let orig_name = engine
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = stem(&orig_name);
    let mut format = describe_format(engine);
    // 上锁的数据文件（.engine）文件头就是密文，靠配上的钥匙才知道它是 pakgate 包
    if format == "未知" && key_path.is_some() {
        format = "pakgate · 上锁数据".to_string();
    }

    let out_root_p = Path::new(out_root);
    if let Err(e) = fs::create_dir_all(out_root_p) {
        return err_json("ERR_IO", &format!("创建输出目录失败：{e}"));
    }
    let out = out_root_p.join(&name);
    let mut selftest_note = String::new();
    if ops::selftest_requested() {
        let (nf, mb, ms) = ops::selftest_create(out_root_p);
        selftest_note = format!(
            ",\"selftestFiles\":{},\"selftestMb\":{},\"selftestMs\":{}",
            nf, mb, ms
        );
    }
    let t_rm0 = Instant::now();
    // vc28：旧输出目录不再同步删（1714 个文件要 10.7s）——先改名挪开（瞬时），再交给后台线程删
    let mut trash: Option<PathBuf> = None;
    if out.exists() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let tp = out_root_p.join(format!(".pkgate_old_{}_{}", name, stamp));
        if fs::rename(&out, &tp).is_ok() {
            trash = Some(tp);
        } else {
            let _ = fs::remove_dir_all(&out);
        }
    }
    let rm_us = t_rm0.elapsed().as_micros() as u64;

    let try_once = |pw: Option<&str>, prog: &mut dyn FnMut(u64, u64)| -> NegResult<ops::UnpackInfo> {
        #[cfg(feature = "legacy")]
        {
            match ops::sniff(engine) {
                Some(ops::Kind::Zip)
                | Some(ops::Kind::SevenZ)
                | Some(ops::Kind::Rar)
                | Some(ops::Kind::LegacyExtra(_)) => ops::unpack_legacy(engine, &out, pw, prog),
                Some(ops::Kind::Data) => {
                    let k = key_path.ok_or(NegError::NoKey)?;
                    ops::unpack(engine, k, &out, pw, prog)
                }
                _ => {
                    let unlocked = matches!(ops::sfx_info(engine), Some(i) if !i.locked);
                    if unlocked {
                        ops::unpack_plain(engine, &out, pw, prog)
                    } else {
                        let k = key_path.ok_or(NegError::NoKey)?;
                        ops::unpack(engine, k, &out, pw, prog)
                    }
                }
            }
        }
        #[cfg(not(feature = "legacy"))]
        match ops::sniff(engine) {
            Some(ops::Kind::Data) => {
                let k = key_path.ok_or(NegError::NoKey)?;
                ops::unpack(engine, k, &out, pw, prog)
            }
            _ => match ops::sfx_info(engine) {
                Some(i) if !i.locked => ops::unpack_plain(engine, &out, pw, prog),
                Some(_) => {
                    let k = key_path.ok_or(NegError::NoKey)?;
                    ops::unpack(engine, k, &out, pw, prog)
                }
                // 上锁数据文件（.engine）文件头是密文，sniff 认不出；给了钥匙就按上锁数据解
                None => match key_path {
                    Some(k) => ops::unpack(engine, k, &out, pw, prog),
                    None if looks_like_legacy_magic(engine) => Err(NegError::Io(
                        "这个文件不是 pakgate 包；LZ4 专属版只支持 pakgate LZ4 包，zip / 7z / rar / tar 等旧格式请用完整版。".into(),
                    )),
                    None => Err(NegError::NoKey),
                },
            },
        }
    };

    let mut prog = |done: u64, total: u64| {
        PROG_DONE.store(done, Ordering::Relaxed);
        PROG_TOTAL.store(total, Ordering::Relaxed);
    };

    // 密码候选：密码框里的在最前，后面是密码本（JS 用换行拼起来）；都为空就只试「无密码」
    let candidates: Vec<&str> = password
        .split('\n')
        .map(|s| s.strip_suffix('\r').unwrap_or(s))
        .filter(|s| !s.is_empty())
        .collect();
    let mut attempts: Vec<Option<&str>> = vec![None];
    for p in &candidates {
        attempts.push(Some(*p));
    }
    let mut last_err: Option<NegError> = None;
    let mut opened: Option<ops::UnpackInfo> = None;
    let t_core0 = Instant::now();
    for pw in attempts {
        match try_once(pw, &mut prog) {
            Ok(info) => {
                opened = Some(info);
                break;
            }
            Err(e) => {
                let pw_problem = ops::looks_like_password(&e);
                last_err = Some(e);
                if !pw_problem {
                    break;
                }
            }
        }
    }

    let core_us = t_core0.elapsed().as_micros() as u64;

    let info = match opened {
        Some(i) => i,
        None => {
            let e = last_err.unwrap_or_else(|| NegError::Io("打不开这个文件".into()));
            let msg = if candidates.len() > 1 && ops::looks_like_password(&e) {
                format!("试了 {} 个密码都不对，打不开。", candidates.len())
            } else {
                friendly_error(&e, !candidates.is_empty())
            };
            if let Some(tp) = trash.take() {
                spawn_trash_delete(tp);
            }
            return err_json(e.code(), &msg);
        }
    };

    let stat_us;
    let (size, files, dirs) = if info.is_dir {
        let t_st0 = Instant::now();
        let (sz, _) = dir_stats(&info.out);
        stat_us = t_st0.elapsed().as_micros() as u64;
        (sz, info.files, info.dirs)
    } else {
        let sz = fs::metadata(&info.out).map(|m| m.len()).unwrap_or(0);
        stat_us = 0;
        (sz, 1, 0)
    };
    let elapsed = t0.elapsed().as_millis() as u64;
    let first_us = {
        let f = ops::ST_FIRST_US.load(Ordering::Relaxed);
        if f == u64::MAX { 0 } else { f }
    };
    if let Some(tp) = trash.take() {
        spawn_trash_delete(tp);
    }
        format!(
            "{{\"ok\":true,\"kind\":{},\"isDir\":{},\"name\":{},\"out\":{},\"format\":{},\"files\":{},\"dirs\":{},\"size\":{},\"elapsedMs\":{},\"zipThreads\":{},\"writeThreads\":{},\"flushWorkers\":{}{},\"rmUs\":{},\"coreUs\":{},\"statUs\":{},\"stCreateUs\":{},\"stWriteUs\":{},\"stSendUs\":{},\"stFirstUs\":{},\"stLastUs\":{},\"stBig\":{},\"bigUs\":{},\"decEndUs\":{},\"closeUs\":{},\"za\":{},\"workStats\":{}}}",
            jstr(if info.is_dir { "archive" } else { "file" }),
            info.is_dir,
            jstr(&name),
            jstr(&info.out.to_string_lossy()),
            jstr(&format),
            files,
            dirs,
            size,
            elapsed,
            ops::zip_thread_count(),
            ops::WRITE_WORKERS,
            ops::ST_WORKERS.load(Ordering::Relaxed),
            selftest_note,
            rm_us,
            core_us,
            stat_us,
            ops::ST_CREATE_US.load(Ordering::Relaxed),
            ops::ST_WRITE_US.load(Ordering::Relaxed),
            ops::ST_SEND_US.load(Ordering::Relaxed),
            first_us,
            ops::ST_LAST_US.load(Ordering::Relaxed),
            ops::ST_BIG.load(Ordering::Relaxed),
            ops::ST_BIG_US.load(Ordering::Relaxed),
            ops::ST_DECODER_END_US.load(Ordering::Relaxed),
            ops::ST_CLOSE_US.load(Ordering::Relaxed),
            ops::za_knob_code(),
            jstr(&ops::work_report_json())
        )
}

/// 识别格式：给网页版在 JS 内核认不出（不是 pakgate 包）时兜底。
pub fn inspect_impl(pkg: &str, _key: &str) -> String {
    let pkg_path = Path::new(pkg);
    let resolved = ops::resolve_package(pkg_path);
    let engine = resolved.as_deref().unwrap_or(pkg_path);

    #[cfg(feature = "legacy")]
    if let Some(k) = ops::sniff_legacy(engine).or_else(|| ops::legacy_kind(engine)) {
        return format!(
            "{{\"ok\":true,\"pakgate\":false,\"format\":{},\"note\":{}}}",
            jstr(k.name()),
            jstr(k.why_slow())
        );
    }
    if let Some(info) = ops::sfx_info(engine) {
        return format!(
            "{{\"ok\":true,\"pakgate\":true,\"locked\":{},\"password\":{},\"format\":{}}}",
            info.locked,
            info.password,
            jstr(&describe_format(engine))
        );
    }
    if matches!(ops::sniff(engine), Some(ops::Kind::Data)) {
        return "{\"ok\":true,\"pakgate\":true,\"locked\":true,\"password\":false,\"format\":\"pakgate · 上锁数据\"}".into();
    }
    #[cfg(feature = "legacy")]
    let unknown_msg =
        "认不出这个格式：不是 pakgate 包，也不是 zip / 7z / rar / tar / gz / bz2 / xz / zst / lz4。";
    #[cfg(not(feature = "legacy"))]
    let unknown_msg =
        "认不出这个格式：这个版本只支持 pakgate LZ4 包（zip / 7z / rar / tar 等旧格式请用完整版）。";
    err_json("ERR_UNKNOWN", unknown_msg)
}

/// 打包核心：sfx=false 输出「上锁数据 .engine + 钥匙 .neg」；
/// sfx=true 输出单个自解压门（opener_path 指定模板），不加锁。返回给 Java 的 JSON。
pub fn pack_impl(
    src_root: &str,
    engine_path: &str,
    key_path: &str,
    password: &str,
    sfx: bool,
    opener_path: &str,
) -> String {
    let t0 = Instant::now();
    PROG_DONE.store(0, Ordering::Relaxed);
    PROG_TOTAL.store(0, Ordering::Relaxed);

    ops::set_opener_override(if sfx && !opener_path.is_empty() {
        Some(PathBuf::from(opener_path))
    } else {
        None
    });
    let password_opt = if password.is_empty() { None } else { Some(password) };
    let key_opt = if sfx { None } else { Some(Path::new(key_path)) };
    let mut prog = |done: u64, total: u64| {
        PROG_DONE.store(done, Ordering::Relaxed);
        PROG_TOTAL.store(total, Ordering::Relaxed);
    };
    match ops::pack_sources(
        &[PathBuf::from(src_root)],
        Path::new(engine_path),
        key_opt,
        password_opt,
        sfx,
        &mut prog,
    ) {
        Ok(info) => {
            let engine_name = Path::new(engine_path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key_name = if sfx {
                String::new()
            } else {
                Path::new(key_path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            let engine_size = fs::metadata(engine_path).map(|m| m.len()).unwrap_or(0);
            let key_size = if sfx {
                0
            } else {
                fs::metadata(key_path).map(|m| m.len()).unwrap_or(0)
            };
            let elapsed = t0.elapsed().as_millis() as u64;
            format!(
                "{{\"ok\":true,\"engineName\":{},\"keyName\":{},\"engineSize\":{},\"keySize\":{},\"files\":{},\"dirs\":{},\"elapsedMs\":{}}}",
                jstr(&engine_name),
                jstr(&key_name),
                engine_size,
                key_size,
                info.files,
                info.dirs,
                elapsed
            )
        }
        Err(e) => err_json(e.code(), &e.message()),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_pakgate_app_MainActivity_nativeVersion<'a>(
    env: JNIEnv<'a>,
    _class: JClass<'a>,
) -> jstring {
    let v = env!("CARGO_PKG_VERSION");
    env.new_string(v)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_pakgate_app_MainActivity_nativeProgress<'a>(
    env: JNIEnv<'a>,
    _class: JClass<'a>,
) -> jstring {
    let done = PROG_DONE.load(Ordering::Relaxed);
    let total = PROG_TOTAL.load(Ordering::Relaxed);
    let s = format!("{done},{total}");
    env.new_string(s)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_pakgate_app_MainActivity_nativeInspect<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass<'a>,
    pkg: JString<'a>,
    key: JString<'a>,
) -> jstring {
    let pkg_s = js_str(&mut env, &pkg);
    let key_s = js_str(&mut env, &key);
    let json = inspect_impl(&pkg_s, &key_s);
    env.new_string(json)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_pakgate_app_MainActivity_nativeUnpack<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass<'a>,
    pkg: JString<'a>,
    key: JString<'a>,
    password: JString<'a>,
    out_root: JString<'a>,
) -> jstring {
    let pkg_s = js_str(&mut env, &pkg);
    let key_s = js_str(&mut env, &key);
    let pw_s = js_str(&mut env, &password);
    let out_s = js_str(&mut env, &out_root);
    let json = unpack_impl(&pkg_s, &key_s, &pw_s, &out_s);
    env.new_string(json)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_pakgate_app_MainActivity_nativePack<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass<'a>,
    src_root: JString<'a>,
    engine_path: JString<'a>,
    key_path: JString<'a>,
    password: JString<'a>,
    sfx: jboolean,
    opener_path: JString<'a>,
) -> jstring {
    let src_s = js_str(&mut env, &src_root);
    let engine_s = js_str(&mut env, &engine_path);
    let key_s = js_str(&mut env, &key_path);
    let pw_s = js_str(&mut env, &password);
    let opener_s = js_str(&mut env, &opener_path);
    let json = pack_impl(&src_s, &engine_s, &key_s, &pw_s, sfx != 0, &opener_s);
    env.new_string(json)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pakgate_jni_test_{}_{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn jstr_field(json: &str, key: &str) -> String {
        let pat = format!("\"{key}\":\"");
        let i = json.find(&pat).unwrap_or_else(|| panic!("缺字段 {key}: {json}")) + pat.len();
        let mut out = String::new();
        let mut chars = json[i..].chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                let n = chars.next().unwrap();
                out.push(match n {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    '"' => '"',
                    '\\' => '\\',
                    o => o,
                });
            } else if c == '"' {
                break;
            } else {
                out.push(c);
            }
        }
        out
    }

    fn find_file(root: &Path, name: &str) -> Option<Vec<u8>> {
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).ok()?.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.file_name().map(|n| n.to_string_lossy() == name).unwrap_or(false) {
                    return fs::read(&p).ok();
                }
            }
        }
        None
    }

    fn tar_bytes() -> Vec<u8> {
        let mut tb = tar::Builder::new(Vec::new());
        let a = b"hello from a.txt\n";
        let mut h = tar::Header::new_gnu();
        h.set_size(a.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tb.append_data(&mut h, "a.txt", &a[..]).unwrap();
        let b = b"sub file content 1234567890";
        let mut h2 = tar::Header::new_gnu();
        h2.set_size(b.len() as u64);
        h2.set_mode(0o644);
        h2.set_cksum();
        tb.append_data(&mut h2, "sub/b.txt", &b[..]).unwrap();
        tb.into_inner().unwrap()
    }

    #[test]
    fn stem_cases() {
        assert_eq!(stem("photos.tar.gz"), "photos");
        assert_eq!(stem("a.negdata"), "a");
        assert_eq!(stem("setup.exe"), "setup");
        assert_eq!(stem("noext"), "noext");
    }

    #[cfg(feature = "legacy")]
    #[test]
    fn zip_roundtrip() {
        let d = tmp("zip");
        let zpath = d.join("demo.zip");
        {
            let f = fs::File::create(&zpath).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opt = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("hello.txt", opt).unwrap();
            zw.write_all(b"hello zip world").unwrap();
            zw.add_directory("sub/", opt).unwrap();
            zw.start_file("sub/data.bin", opt).unwrap();
            zw.write_all(&[0u8, 1, 2, 255, 254, 0, 7]).unwrap();
            zw.finish().unwrap();
        }
        let out = tmp("zip_out");
        let j = unpack_impl(zpath.to_str().unwrap(), "", "", out.to_str().unwrap());
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(jstr_field(&j, "kind"), "archive");
        assert_eq!(jstr_field(&j, "format"), "zip");
        assert_eq!(jstr_field(&j, "name"), "demo");
        assert_eq!(find_file(&out.join("demo"), "hello.txt").unwrap(), b"hello zip world");
        assert_eq!(find_file(&out.join("demo"), "data.bin").unwrap(), vec![0u8, 1, 2, 255, 254, 0, 7]);
    }

    #[cfg(feature = "legacy")]
    #[test]
    fn legacy_tar_family_and_streams() {
        let d = tmp("legacy");
        let tar = tar_bytes();
        let mut cases: Vec<(String, Vec<u8>)> = Vec::new();

        cases.push(("t.tar".into(), tar.clone()));
        {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(&tar).unwrap();
            cases.push(("t.tar.gz".into(), enc.finish().unwrap()));
        }
        {
            let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
            enc.write_all(&tar).unwrap();
            cases.push(("t.tar.bz2".into(), enc.finish().unwrap()));
        }
        {
            let mut out = Vec::new();
            lzma_rs::xz_compress(&mut Cursor::new(&tar), &mut out).unwrap();
            cases.push(("t.tar.xz".into(), out));
        }
        cases.push(("t.tar.zst".into(), zstd::encode_all(&tar[..], 3).unwrap()));
        {
            let mut enc = lz4_flex::frame::FrameEncoder::new(Vec::new());
            enc.write_all(&tar).unwrap();
            cases.push(("t.tar.lz4".into(), enc.finish().unwrap()));
        }
        {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(b"single gz payload").unwrap();
            cases.push(("note.txt.gz".into(), enc.finish().unwrap()));
        }
        {
            let mut out = Vec::new();
            lzma_rs::xz_compress(&mut Cursor::new(&b"single xz payload"[..]), &mut out).unwrap();
            cases.push(("note.txt.xz".into(), out));
        }
        cases.push(("note.txt.zst".into(), zstd::encode_all(&b"single zst payload"[..], 3).unwrap()));
        {
            let mut enc = lz4_flex::frame::FrameEncoder::new(Vec::new());
            enc.write_all(b"single lz4 payload").unwrap();
            cases.push(("note.txt.lz4".into(), enc.finish().unwrap()));
        }

        for (name, bytes) in cases {
            let p = d.join(&name);
            fs::write(&p, &bytes).unwrap();
            let out = tmp(&format!("legacy_out_{}", name.replace('.', "_")));
            let j = unpack_impl(p.to_str().unwrap(), "", "", out.to_str().unwrap());
            assert!(j.contains("\"ok\":true"), "{name}: {j}");
            assert_eq!(jstr_field(&j, "kind"), "archive", "{name}");
            let dir = out.join(jstr_field(&j, "name"));
            if name.starts_with("t.tar") {
                assert_eq!(find_file(&dir, "a.txt").unwrap(), b"hello from a.txt\n", "{name}");
                assert_eq!(find_file(&dir, "b.txt").unwrap(), b"sub file content 1234567890", "{name}");
            } else {
                let payload = match name.as_str() {
                    "note.txt.gz" => b"single gz payload".to_vec(),
                    "note.txt.xz" => b"single xz payload".to_vec(),
                    "note.txt.zst" => b"single zst payload".to_vec(),
                    _ => b"single lz4 payload".to_vec(),
                };
                let got = find_file(&dir, "note.txt").unwrap_or_else(|| panic!("{name}: 找不到 note.txt"));
                assert_eq!(got, payload, "{name}");
            }
        }
    }

    #[cfg(feature = "legacy")]
    #[test]
    fn sevenz_roundtrip() {
        let d = tmp("7z");
        let src = d.join("srcdir");
        fs::create_dir_all(src.join("inner")).unwrap();
        fs::write(src.join("one.txt"), b"seven zip content").unwrap();
        fs::write(src.join("inner/two.txt"), b"second file").unwrap();
        let zpath = d.join("pack.7z");
        sevenz_turbo::compress_to_path(&src, &zpath).unwrap();
        let out = tmp("7z_out");
        let j = unpack_impl(zpath.to_str().unwrap(), "", "", out.to_str().unwrap());
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(jstr_field(&j, "format"), "7z");
        let dir = out.join(jstr_field(&j, "name"));
        assert_eq!(find_file(&dir, "one.txt").unwrap(), b"seven zip content");
        assert_eq!(find_file(&dir, "two.txt").unwrap(), b"second file");
    }

    fn sample_dir(d: &Path) -> PathBuf {
        let src = d.join("photos");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"alpha content alpha content").unwrap();
        fs::write(src.join("sub/b.bin"), (0..=255u8).cycle().take(5000).collect::<Vec<u8>>()).unwrap();
        src
    }

    #[test]
    fn pakgate_door_roundtrip() {
        let d = tmp("door");
        let src = sample_dir(&d);
        let engine = d.join("photos.exe");
        // 打包门需要同目录有个只读启动器当门脸；测试环境里临时放一个占位文件
        let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
        let opener = exe_dir.join("pakgate-opener.exe");
        let made = !opener.exists();
        if made {
            fs::write(&opener, b"MZ fake opener").unwrap();
        }
        let mut noop = |_: u64, _: u64| {};
        let packed = ops::pack_sources(&[src.clone()], &engine, None, None, true, &mut noop);
        if made {
            let _ = fs::remove_file(&opener);
        }
        packed.unwrap();

        let out = tmp("door_out");
        let j = unpack_impl(engine.to_str().unwrap(), "", "", out.to_str().unwrap());
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(jstr_field(&j, "kind"), "archive");
        assert_eq!(jstr_field(&j, "name"), "photos");
        let dir = out.join("photos");
        assert_eq!(find_file(&dir, "a.txt").unwrap(), b"alpha content alpha content");
        assert_eq!(find_file(&dir, "b.bin").unwrap().len(), 5000);

        // 不带钥匙但设了密码的门（unpack_plain 的密码分支）
        let locked_pw = d.join("withpw.exe");
        if made {
            fs::write(&opener, b"MZ fake opener").unwrap();
        }
        let packed = ops::pack_sources(&[src.clone()], &locked_pw, None, Some("open sesame"), true, &mut noop);
        if made {
            let _ = fs::remove_file(&opener);
        }
        packed.unwrap();
        let out2 = tmp("door_pw_out");
        let e = locked_pw.to_str().unwrap();
        let o = out2.to_str().unwrap();
        let j = unpack_impl(e, "", "", o);
        assert!(j.contains("\"ok\":false"), "{j}");
        assert_eq!(jstr_field(&j, "error"), "这个包有密码，填上再解。");
        let j = unpack_impl(e, "", "nope", o);
        assert!(j.contains("\"ok\":false"), "{j}");
        assert_eq!(jstr_field(&j, "error"), "密码不对，打不开。");
        let j = unpack_impl(e, "", "open sesame", o);
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(find_file(&out2.join("withpw"), "a.txt").unwrap(), b"alpha content alpha content");

        // 密码本：多个密码用换行拼起来，前面的不对会自动往后试
        let j = unpack_impl(e, "", "wrong1\nwrong2\nopen sesame", o);
        assert!(j.contains("\"ok\":true"), "{j}");
        let j = unpack_impl(e, "", "bad1\nbad2", o);
        assert!(j.contains("\"ok\":false"), "{j}");
        assert!(jstr_field(&j, "error").contains("2 个密码"), "{j}");
    }

    #[test]
    fn pakgate_locked_roundtrip() {
        let d = tmp("locked");
        let src = sample_dir(&d);
        let engine = d.join("secret.engine");
        let key = d.join("secret.neg");
        let mut noop = |_: u64, _: u64| {};
        ops::pack_sources(&[src.clone()], &engine, Some(&key), Some("pw123"), false, &mut noop).unwrap();

        let out = tmp("locked_out");
        let e = engine.to_str().unwrap();
        let k = key.to_str().unwrap();
        let o = out.to_str().unwrap();

        let j = unpack_impl(e, k, "", o);
        assert!(j.contains("\"ok\":false"), "{j}");
        assert_eq!(jstr_field(&j, "error"), "这个包有密码，填上再解。");

        let j = unpack_impl(e, k, "wrong", o);
        assert!(j.contains("\"ok\":false"), "{j}");
        assert_eq!(jstr_field(&j, "error"), "密码不对，打不开。");

        let j = unpack_impl(e, "", "pw123", o);
        assert!(j.contains("\"ok\":false"), "{j}");
        assert!(jstr_field(&j, "error").contains("钥匙"), "{j}");

        let j = unpack_impl(e, k, "pw123", o);
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(jstr_field(&j, "name"), "secret");
        let dir = out.join("secret");
        assert_eq!(find_file(&dir, "a.txt").unwrap(), b"alpha content alpha content");
        assert_eq!(find_file(&dir, "b.bin").unwrap().len(), 5000);
    }

    #[test]
    fn pakgate_locked_single_file() {
        let d = tmp("single");
        let file = d.join("photo.jpg");
        let payload: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        fs::write(&file, &payload).unwrap();
        let engine = d.join("photo.engine");
        let key = d.join("photo.neg");
        let mut noop = |_: u64, _: u64| {};
        ops::pack_sources(&[file.clone()], &engine, Some(&key), None, false, &mut noop).unwrap();

        let out = tmp("single_out");
        let j = unpack_impl(engine.to_str().unwrap(), key.to_str().unwrap(), "", out.to_str().unwrap());
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(jstr_field(&j, "kind"), "file");
        assert_eq!(jstr_field(&j, "name"), "photo");
        let out_file = PathBuf::from(jstr_field(&j, "out"));
        assert_eq!(fs::read(out_file).unwrap(), payload);
    }

    #[test]
    fn pack_impl_roundtrip() {
        let d = tmp("pack");
        let src = sample_dir(&d);
        let engine = d.join("photos.engine");
        let key = d.join("photos.neg");
        let out = tmp("pack_out");

        let j = pack_impl(
            src.to_str().unwrap(),
            engine.to_str().unwrap(),
            key.to_str().unwrap(),
            "",
            false,
            "",
        );
        assert!(j.contains("\"ok\":true"), "{j}");
        assert!(engine.exists(), "engine 文件不存在: {j}");
        assert!(key.exists(), "key 文件不存在: {j}");

        let j = unpack_impl(
            engine.to_str().unwrap(),
            key.to_str().unwrap(),
            "",
            out.to_str().unwrap(),
        );
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(jstr_field(&j, "name"), "photos");
        assert_eq!(
            find_file(&out.join("photos"), "a.txt").unwrap(),
            b"alpha content alpha content"
        );
        assert_eq!(find_file(&out.join("photos"), "b.bin").unwrap().len(), 5000);

        // 带密码：不带密码解不开（需要密码），带对密码能解开
        let engine2 = d.join("pw.engine");
        let key2 = d.join("pw.neg");
        let j = pack_impl(
            src.to_str().unwrap(),
            engine2.to_str().unwrap(),
            key2.to_str().unwrap(),
            "pw123",
            false,
            "",
        );
        assert!(j.contains("\"ok\":true"), "{j}");

        let out2 = tmp("pack_pw_out");
        let j = unpack_impl(
            engine2.to_str().unwrap(),
            key2.to_str().unwrap(),
            "",
            out2.to_str().unwrap(),
        );
        assert!(j.contains("\"ok\":false"), "{j}");

        let j = unpack_impl(
            engine2.to_str().unwrap(),
            key2.to_str().unwrap(),
            "pw123",
            out2.to_str().unwrap(),
        );
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(
            find_file(&out2.join("pw"), "a.txt").unwrap(),
            b"alpha content alpha content"
        );
        assert_eq!(find_file(&out2.join("pw"), "b.bin").unwrap().len(), 5000);

        // 不加锁单文件门（自解压 exe）：模板存在时直接打门，双击即开
        let tpl = d.join("pakgate-opener.exe");
        fs::write(&tpl, b"MZ fake opener").unwrap();
        let e2 = d.join("photos.exe");
        let j = pack_impl(
            src.to_str().unwrap(),
            e2.to_str().unwrap(),
            "",
            "",
            true,
            tpl.to_str().unwrap(),
        );
        assert!(j.contains("\"ok\":true"), "{j}");
        assert!(e2.exists(), "exe 门不存在: {j}");
        assert!(jstr_field(&j, "keyName").is_empty(), "{j}");

        let out3 = tmp("pack_sfx_out");
        let j = unpack_impl(e2.to_str().unwrap(), "", "", out3.to_str().unwrap());
        assert!(j.contains("\"ok\":true"), "{j}");
        assert_eq!(jstr_field(&j, "name"), "photos");
        assert_eq!(
            find_file(&out3.join("photos"), "a.txt").unwrap(),
            b"alpha content alpha content"
        );
        assert_eq!(find_file(&out3.join("photos"), "b.bin").unwrap().len(), 5000);
        ops::set_opener_override(None);
    }

    #[test]
    fn unknown_and_inspect() {
        let d = tmp("misc");
        let junk = d.join("junk.bin");
        fs::write(&junk, b"not an archive at all").unwrap();
        let out = tmp("misc_out");
        let j = unpack_impl(junk.to_str().unwrap(), "", "", out.to_str().unwrap());
        assert!(j.contains("\"ok\":false"), "{j}");

        #[cfg(feature = "legacy")]
        {
            let zpath = d.join("x.zip");
            {
                let f = fs::File::create(&zpath).unwrap();
                let mut zw = zip::ZipWriter::new(f);
                let opt = zip::write::SimpleFileOptions::default();
                zw.start_file("a.txt", opt).unwrap();
                zw.write_all(b"x").unwrap();
                zw.finish().unwrap();
            }
            let j = inspect_impl(zpath.to_str().unwrap(), "");
            assert!(j.contains("\"ok\":true") && j.contains("\"pakgate\":false"), "{j}");
            assert_eq!(jstr_field(&j, "format"), "zip");
        }

        let j = inspect_impl(junk.to_str().unwrap(), "");
        assert!(j.contains("\"ok\":false"), "{j}");
    }
}
