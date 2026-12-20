// SPDX-License-Identifier: MIT
// 青熵 pakgate 完整版：打包 + 还原。
// 打包功能只留在这里；分发出去的门里嵌的是只读启动器。

// 正式版双击不弹黑框；调试版保留控制台方便看输出
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use pakgate::{cli, gui};

#[derive(Parser)]
#[command(
    name = "pakgate",
    version,
    about = "拿门开钥匙：1KB 钥匙 + 等大解压器（娱乐向，非真实压缩工具）"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// 打开界面并载入压缩包（文件关联/双击时用）
    Open {
        /// 要还原的压缩包；.neg 钥匙也可以一起给
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// 把文件或文件夹打包成「等大的解压器 + 1KB 钥匙」
    Pack {
        /// 要打包的文件或文件夹
        file: PathBuf,
        /// 输出目录（默认与源同目录）
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// 给钥匙设一个密码（不设则钥匙即钥匙）
        #[arg(long)]
        password: Option<String>,
        /// 做成双击可开的自解压门（exe，会多带一个只读启动器）
        #[arg(long)]
        sfx: bool,
        /// 不上锁：产出一个双击即开的包，不需要钥匙
        #[arg(long)]
        no_key: bool,
    },
    /// 用钥匙解开解压器（不上锁的包不需要钥匙）
    Unpack {
        /// 解压器文件
        engine: PathBuf,
        /// 1KB 钥匙文件（不上锁的包可以省略）
        key: Option<PathBuf>,
        /// 输出位置（默认自动命名）
        #[arg(long)]
        out: Option<PathBuf>,
        /// 密码；套娃一层层要密码时按顺序给：--password 1 --password 2
        #[arg(long, action = clap::ArgAction::Append)]
        password: Vec<String>,
        /// 密码本文件：一行一个密码，解包时自动挨个试
        #[arg(long)]
        pwbook: Option<PathBuf>,
        /// 一路解到底：里面还套着 zip / 7z / rar / 门就继续解
        #[arg(long)]
        deep: bool,
    },
    /// 查看钥匙里记录的信息
    Info {
        /// 1KB 钥匙文件
        key: PathBuf,
    },
}

fn run_gui(files: Vec<PathBuf>) -> ExitCode {
    match gui::run(false, files) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            pakgate::fatal_dialog(
                "pakgate 界面启动失败",
                &format!(
                    "{e}\n\n最常见的原因是显卡驱动没装好（界面需要 OpenGL 3.3）。\n装好显卡驱动后重试即可；命令行模式不受影响。"
                ),
            );
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        None => run_gui(Vec::new()),
        Some(Command::Open { files }) => run_gui(files),
        Some(Command::Pack {
            file,
            out_dir,
            password,
            sfx,
            no_key,
        }) => cli::run(|| {
            cli::pack(
                &file,
                out_dir.as_deref(),
                password.as_deref(),
                sfx,
                no_key,
            )
        }),
        Some(Command::Unpack {
            engine,
            key,
            out,
            password,
            pwbook,
            deep,
        }) => cli::run(|| {
            cli::unpack(
                &engine,
                key.as_deref(),
                out.as_deref(),
                &password,
                pwbook.as_deref(),
                deep,
            )
        }),
        Some(Command::Info { key }) => cli::run(|| cli::info(&key)),
    }
}
