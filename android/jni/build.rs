// 把 NDK 的 libc++abi.a 直接作为链接输入交给最终的 libpakgate_jni.so。
// unrar 的 C++ 代码用到的 operator new/delete、异常运行时（__cxa_*）都在 libc++abi.a 里，
// 而 libc++_static.a 本身不含这些符号；不补上的话 .so 会带着一堆未定义的 C++ 符号，
// 手机上 System.loadLibrary 直接失败（会悄悄退回网页版内核）。
// 注意不能只往搜索路径里加 NDK sysroot 目录：那会让 -lc 误选同目录的静态 libc.a（x86_64 上报非 PIC 错）。
fn main() {
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_HOME");
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_ROOT");
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("android") {
        return;
    }
    let ndk = match std::env::var_os("ANDROID_NDK_HOME").or_else(|| std::env::var_os("ANDROID_NDK_ROOT")) {
        Some(v) => v,
        None => {
            println!("cargo:warning=没设 ANDROID_NDK_HOME，libc++abi.a 没链上，.so 在手机上会加载失败");
            return;
        }
    };
    // NDK sysroot 里 32 位 ARM 的目录名是 arm-linux-androideabi，不是 Rust 的 armv7-linux-androideabi
    let sysroot_triple = if target.starts_with("armv7") {
        "arm-linux-androideabi".to_string()
    } else {
        target.clone()
    };
    let prebuilt = std::path::PathBuf::from(ndk).join("toolchains").join("llvm").join("prebuilt");
    if let Ok(entries) = std::fs::read_dir(&prebuilt) {
        for e in entries.flatten() {
            let lib = e
                .path()
                .join("sysroot")
                .join("usr")
                .join("lib")
                .join(&sysroot_triple)
                .join("libc++abi.a");
            if lib.is_file() {
                println!("cargo:rustc-link-arg={}", lib.display());
                return;
            }
        }
    }
    println!("cargo:warning=在 NDK 里没找到 {target}/libc++abi.a，.so 在手机上可能加载失败");
}
