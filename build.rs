// 把图标与版本信息编进 exe（Windows 资源段）。
// 不依赖第三方 crate：直接找 Windows SDK 的 rc.exe，产出 .res 交给链接器。

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // 版本号变了要重新生成资源
    println!("cargo:rerun-if-changed=Cargo.toml");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let icon = manifest.join("assets").join("icon.ico");
    if !icon.exists() {
        println!("cargo:warning=缺少 assets/icon.ico，跳过图标资源");
        return;
    }

    let Some(rc_exe) = find_rc() else {
        println!("cargo:warning=没找到 rc.exe（Windows SDK），本次不嵌图标");
        return;
    };

    let (major, minor, patch) = version_triple();
    let rc_path = out_dir.join("pakgate.rc");
    let res_path = out_dir.join("pakgate.res");
    let icon_arg = icon.display().to_string().replace('\\', "\\\\");

    let script = format!(
        r#"#pragma code_page(65001)
1 ICON "{icon}"
1 VERSIONINFO
  FILEVERSION {major},{minor},{patch},0
  PRODUCTVERSION {major},{minor},{patch},0
  FILEFLAGSMASK 0x3fL
  FILEFLAGS 0x0L
  FILEOS 0x40004L
  FILETYPE 0x1L
  FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "080404B0"
    BEGIN
      VALUE "FileDescription", "打包酱 · pakgate"
      VALUE "FileVersion", "{full}"
      VALUE "InternalName", "pakgate"
      VALUE "LegalCopyright", "MIT License"
      VALUE "OriginalFilename", "pakgate.exe"
      VALUE "ProductName", "pakgate"
      VALUE "ProductVersion", "{full}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x804, 1200
  END
END
"#,
        icon = icon_arg,
        major = major,
        minor = minor,
        patch = patch,
        full = format!("{major}.{minor}.{patch}"),
    );
    if std::fs::write(&rc_path, script).is_err() {
        println!("cargo:warning=写 .rc 失败，跳过图标资源");
        return;
    }

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status();
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
        }
        _ => println!("cargo:warning=rc.exe 编译资源失败，本次不嵌图标"),
    }
}

fn version_triple() -> (u32, u32, u32) {
    let raw = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let mut it = raw.split('.').map(|s| {
        s.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<u32>()
            .unwrap_or(0)
    });
    (
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
    )
}

/// 在 Windows SDK 里挑一个 rc.exe（取版本号最大的 x64 目录）
fn find_rc() -> Option<PathBuf> {
    let mut kits: Vec<PathBuf> = Vec::new();
    for base in [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ] {
        let base = PathBuf::from(base);
        let Ok(rd) = std::fs::read_dir(&base) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("10.") {
                continue;
            }
            for arch in ["x64", "x86"] {
                let cand = p.join(arch).join("rc.exe");
                if cand.exists() {
                    kits.push(cand);
                }
            }
        }
    }
    kits.sort();
    kits.into_iter().next_back()
}
