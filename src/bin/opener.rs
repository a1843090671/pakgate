// SPDX-License-Identifier: MIT
// 青熵 pakgate 只读启动器：只能开门，没有打包功能。
// 这个程序会被完整版嵌进每一扇自解压门里。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use pakgate::{cli, gui};

#[derive(Parser)]
#[command(
    name = "pakgate-opener",
    version,
    about = "只读启动器：用 1KB 钥匙打开一扇门"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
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

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        None => match gui::run(true, Vec::new()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                pakgate::fatal_dialog(
                    "pakgate 界面启动失败",
                    &format!(
                        "{e}\n\n最常见的原因是显卡驱动没装好（界面需要 OpenGL 3.3）。\n装好显卡驱动后重试即可。"
                    ),
                );
                ExitCode::FAILURE
            }
        },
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
