//! `dk`：基于 downkit 的命令行下载器，控制台读数对齐 aria2。

mod app;
mod args;
mod console;
mod fmt;
mod i18n;
mod jobs;
mod state;
mod view;

use std::process::ExitCode;

use clap::Parser;

use crate::args::Cli;

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // 帮助文案本身是翻译的，语言要在 clap 构建命令之前定下来。
    let explicit = i18n::pre_scan_lang(args.iter().map(|a| a.to_string_lossy()));
    let i18n = i18n::init(explicit.as_deref());
    // --help / --version 和用法错误在这里打印并退出。
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(err) => err.exit(),
    };
    match jobs::plan(&i18n, &cli) {
        Ok(jobs) => ExitCode::from(app::run(&i18n, &cli, jobs) as u8),
        Err(msg) => Cli::usage_error(msg),
    }
}
