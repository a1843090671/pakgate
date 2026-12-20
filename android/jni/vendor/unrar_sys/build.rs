// pakgate 补丁版：原版用 cfg!(windows) 判断的是「编译机」而不是「目标机」，
// 在 Windows 上交叉编译安卓时会误把 Windows 专用的 isnt.cpp 编进去，并链接 powrprof/shell32。
// 这里改成看目标系统（CARGO_CFG_TARGET_OS），其它逻辑保持不变。
fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" {
        println!("cargo:rustc-link-lib=powrprof");
        println!("cargo:rustc-link-lib=shell32");
        if target_env == "gnu" {
            println!("cargo:rustc-link-lib=pthread");
        }
    } else if target_os != "android" {
        println!("cargo:rustc-link-lib=pthread");
    }
    let mut files: Vec<String> = [
        "strlist",
        "strfn",
        "pathfn",
        "smallfn",
        "global",
        "file",
        "filefn",
        "filcreat",
        "archive",
        "arcread",
        "unicode",
        "system",
        "crypt",
        "crc",
        "rawread",
        "encname",
        "match",
        "timefn",
        "rdwrfn",
        "consio",
        "options",
        "errhnd",
        "rarvm",
        "secpassword",
        "rijndael",
        "getbits",
        "sha1",
        "sha256",
        "blake2s",
        "hash",
        "extinfo",
        "extract",
        "volume",
        "list",
        "find",
        "unpack",
        "headers",
        "threadpool",
        "rs16",
        "cmddata",
        "ui",
        "filestr",
        "scantree",
        "dll",
        "qopen",
    ]
    .iter()
    .map(|&s| format!("vendor/unrar/{s}.cpp"))
    .collect();
    if target_os == "windows" {
        files.push("vendor/unrar/isnt.cpp".to_string());
    }
    let mut build = cc::Build::new();
    build
        .cpp(true) // Switch to C++ library compilation.
        .opt_level(2)
        .std("c++14")
        .warnings(false)
        .extra_warnings(false)
        .flag_if_supported("-stdlib=libc++")
        .flag_if_supported("-fPIC")
        .flag_if_supported("-Wno-switch")
        .flag_if_supported("-Wno-parentheses")
        .flag_if_supported("-Wno-macro-redefined")
        .flag_if_supported("-Wno-dangling-else")
        .flag_if_supported("-Wno-logical-op-parentheses")
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-unused-variable")
        .flag_if_supported("-Wno-unused-function")
        .flag_if_supported("-Wno-missing-braces")
        .flag_if_supported("-Wno-unknown-pragmas")
        .flag_if_supported("-Wno-deprecated-declarations")
        .define("_FILE_OFFSET_BITS", Some("64"))
        .define("_LARGEFILE_SOURCE", None)
        .define("RAR_SMP", None)
        .define("RARDLL", None)
        .files(&files);
    if target_os == "android" {
        // 安卓端只打包一个 libpakgate_jni.so：把 libc++ 静态链进去，
        // 否则运行时会因为缺 libc++_shared.so 导致 loadLibrary 失败（之前就踩了这个坑）
        build.cpp_link_stdlib("c++_static");
    } else {
        // 原版行为：不显式链接标准库（windows-gnu 下动态链接会出问题）
        build.cpp_link_stdlib(None);
    }
    build.compile("libunrar.a");
}
