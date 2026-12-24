// SPDX-License-Identifier: MIT
// 青熵 pakgate 的共享库：加密、格式、归档、界面与命令行逻辑。

#[cfg(feature = "gui")]
pub mod cli;
pub mod crypto;
pub mod error;
pub mod format;
#[cfg(feature = "gui")]
pub mod gui;
#[cfg(feature = "legacy")]
pub mod legacy_extra;
pub mod ops;

/// 界面起不来时弹个窗说明原因（GUI 程序没有控制台，错误会被吞掉）
#[cfg(feature = "gui")]
pub fn fatal_dialog(title: &str, message: &str) {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        extern "system" {
            fn MessageBoxW(
                hwnd: *mut c_void,
                text: *const u16,
                caption: *const u16,
                utype: u32,
            ) -> i32;
        }
        let to_wide = |s: &str| -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        };
        let text = to_wide(message);
        let caption = to_wide(title);
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                0x0000_0010,
            );
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}：{message}");
    }
}
