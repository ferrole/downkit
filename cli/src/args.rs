//! 命令行定义。选项名沿用 aria2 里语义相同的那几个（-o/-d/-i/-j/-m/-U/-q…），
//! 帮助文案走 anycms-i18n——所以语言必须在 clap 构建命令之前就定下来
//! （`crate::lang` 的预扫）。

use std::path::PathBuf;

use anycms_i18n::t;
use clap::{ArgAction, CommandFactory, Parser, ValueEnum, error::ErrorKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum DownloadResult {
    Default,
    Hide,
}

#[derive(Parser)]
#[command(
    name = "dk",
    version,
    about = t!("app.about"),
    disable_help_flag = true,
    disable_version_flag = true
)]
pub struct Cli {
    #[arg(value_name = "URL", help = t!("opts.urls"))]
    pub urls: Vec<String>,

    #[arg(short, long, value_name = "FILE", help = t!("opts.out"))]
    pub out: Option<String>,

    #[arg(short, long, value_name = "DIR", help = t!("opts.dir"))]
    pub dir: Option<PathBuf>,

    #[arg(short = 'i', long = "input-file", value_name = "FILE", help = t!("opts.input_file"))]
    pub input_file: Option<String>,

    #[arg(
        short = 'j',
        long = "max-concurrent-downloads",
        value_name = "N",
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..),
        default_value_t = 3,
        help = t!("opts.jobs"),
    )]
    pub jobs: usize,

    #[arg(short = 'c', long = "continue", action = ArgAction::SetTrue, help = t!("opts.cont"))]
    pub cont: bool,

    #[arg(
        short = 'm',
        long = "max-tries",
        value_name = "N",
        default_value_t = 5,
        help = t!("opts.max_tries"),
    )]
    pub max_tries: u32,

    #[arg(short = 'U', long = "user-agent", value_name = "UA", help = t!("opts.user_agent"))]
    pub user_agent: Option<String>,

    #[arg(long, value_name = "HEADER", help = t!("opts.header"))]
    pub header: Vec<String>,

    #[arg(long = "all-proxy", value_name = "PROXY", help = t!("opts.proxy"))]
    pub proxy: Option<String>,

    #[arg(long, conflicts_with = "proxy", action = ArgAction::SetTrue, help = t!("opts.direct"))]
    pub direct: bool,

    #[arg(long, value_name = "HEX", help = t!("opts.sha256"))]
    pub sha256: Option<String>,

    #[arg(
        long,
        value_name = "SEC",
        default_value_t = 60,
        help = t!("opts.summary_interval"),
    )]
    pub summary_interval: u64,

    #[arg(
        long,
        value_name = "WHEN",
        value_enum,
        default_value_t = DownloadResult::Default,
        help = t!("opts.download_result"),
    )]
    pub download_result: DownloadResult,

    #[arg(short, long, action = ArgAction::SetTrue, help = t!("opts.quiet"))]
    pub quiet: bool,

    #[arg(long, value_name = "LANG", help = t!("opts.lang"))]
    pub lang: Option<String>,

    // 自己定义这两个开关，是为了让它们的说明也走翻译（clap 内置的那份是英文）。
    #[arg(short = 'h', long, action = ArgAction::Help, help = t!("opts.help"))]
    help: Option<bool>,

    #[arg(short = 'V', long, action = ArgAction::Version, help = t!("opts.version"))]
    version: Option<bool>,
}

impl Cli {
    /// 用法错误：按 clap 的格式打到 stderr（带「试试 --help」），退出码 2，
    /// 与 clap 自己的用法错误一致。
    pub fn usage_error(msg: impl std::fmt::Display) -> ! {
        Cli::command()
            .error(ErrorKind::InvalidValue, msg.to_string())
            .exit()
    }

    /// clap 管不了、要在拿到完整任务列表之后才能判的约束。`n` = 任务总数。
    /// 返回已翻译的文案，由调用方决定怎么退出（这样才测得了）。
    pub fn validate(&self, i18n: &anycms_i18n::I18n, n: usize) -> Result<(), String> {
        if n == 0 {
            return Err(i18n.t("err.no_url"));
        }
        if self.out.is_some() && n != 1 {
            return Err(i18n.t("err.out_multiple"));
        }
        if let Some(sha) = &self.sha256 {
            if n != 1 {
                return Err(i18n.t("err.sha256_multiple"));
            }
            if !is_sha256_hex(sha) {
                return Err(i18n.t("err.bad_sha256"));
            }
        }
        Ok(())
    }
}

pub(crate) fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_aria2() {
        let cli = Cli::try_parse_from(["dk", "http://x/y"]).unwrap();
        assert_eq!(cli.jobs, 3);
        assert_eq!(cli.max_tries, 5);
        assert_eq!(cli.summary_interval, 60);
        assert!(!cli.quiet && !cli.cont);
    }

    #[test]
    fn aria2_style_flags_parse() {
        let cli = Cli::try_parse_from([
            "dk",
            "-qc",
            "-j",
            "8",
            "--max-tries=0",
            "-U",
            "ua",
            "--header",
            "X-A: b",
            "--header",
            "X-B: c",
            "--all-proxy",
            "http://127.0.0.1:7890",
            "--summary-interval",
            "0",
            "--download-result",
            "hide",
            "http://x/1",
            "http://x/2",
        ])
        .unwrap();
        assert!(cli.quiet && cli.cont);
        assert_eq!(cli.jobs, 8);
        assert_eq!(cli.max_tries, 0);
        assert_eq!(cli.user_agent.as_deref(), Some("ua"));
        assert_eq!(cli.header, ["X-A: b", "X-B: c"]);
        assert_eq!(cli.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(cli.summary_interval, 0);
        assert_eq!(cli.download_result, DownloadResult::Hide);
        assert_eq!(cli.urls.len(), 2);
    }
}
