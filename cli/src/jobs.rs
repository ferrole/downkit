//! 命令行 / 输入文件 → downkit 的 [`Job`] 列表。
//!
//! 输入文件沿用 aria2 的形状：一行一个 URL，`#` 起头是注释，以空白起头的
//! `key=value` 行属于它上面那个 URL。dk 只认引擎用得上的四个下载项选项
//! （out / dir / header / sha256），别的名字直接报错——静默忽略会让人以为
//! 选项生效了。

use std::collections::HashSet;
use std::path::PathBuf;

use anycms_i18n::I18n;
use downkit::Job;
use url::Url;

use crate::args::{Cli, is_sha256_hex};
use crate::i18n::tf;

/// 一个下载任务在命令行/输入文件里的描述。
#[derive(Debug)]
struct Entry {
    url: String,
    out: Option<String>,
    dir: Option<PathBuf>,
    header: Vec<(String, String)>,
    sha256: Option<String>,
}

impl Entry {
    fn bare(url: &str) -> Self {
        Self {
            url: url.to_string(),
            out: None,
            dir: None,
            header: Vec::new(),
            sha256: None,
        }
    }
}

/// 失败原因已是给用户看的成品文案（输入文件的问题带行号）。
pub fn plan(i18n: &I18n, cli: &Cli) -> Result<Vec<Job>, String> {
    let mut entries: Vec<Entry> = cli.urls.iter().map(|u| Entry::bare(u)).collect();
    if let Some(src) = &cli.input_file {
        let text = read_input(src).map_err(|e| {
            tf(
                i18n,
                "err.input_file",
                &[("path", src), ("reason", &e.to_string())],
            )
        })?;
        entries.extend(parse_input(i18n, &text, src)?);
    }
    cli.validate(i18n, entries.len())?;
    check_engine_options(i18n, cli)?;

    let cli_headers = cli
        .header
        .iter()
        .map(|h| split_header(i18n, h))
        .collect::<Result<Vec<_>, _>>()?;

    let mut dests = HashSet::new();
    let mut jobs = Vec::with_capacity(entries.len());
    for mut e in entries {
        if !is_http_url(&e.url) {
            return Err(tf(i18n, "err.not_url", &[("value", &e.url)]));
        }
        if e.sha256.as_deref().is_some_and(|s| !is_sha256_hex(s)) {
            return Err(i18n.t("err.bad_sha256"));
        }
        // 全局的 --out / --sha256 只落在唯一的那个任务上（validate 已保证
        // 命令行恰好给了一个 URL）。
        if cli.input_file.is_none() && cli.urls.len() == 1 {
            e.out = e.out.or_else(|| cli.out.clone());
            e.sha256 = e.sha256.or_else(|| cli.sha256.clone());
        }
        let dir = e
            .dir
            .or_else(|| cli.dir.clone())
            .unwrap_or_else(|| ".".into());
        let name = e.out.unwrap_or_else(|| file_name_of(&e.url));
        let dest = dir.join(name);
        // 两个 worker 往同一个 .part 上追加写 = 静默损坏，必须挡在入队前。
        if !dests.insert(dest.clone()) {
            return Err(tf(
                i18n,
                "err.dup_dest",
                &[("path", &dest.display().to_string())],
            ));
        }
        let mut headers = cli_headers.clone();
        headers.extend(e.header);
        jobs.push(Job {
            url: e.url,
            dest,
            sha256: e.sha256,
            headers,
        });
    }
    Ok(jobs)
}

/// 库信任调用者：代理地址或 User-Agent 非法时引擎在构建客户端那一步 panic。
/// 命令行是边界，这里先挡下来。
fn check_engine_options(i18n: &I18n, cli: &Cli) -> Result<(), String> {
    if let Some(proxy) = &cli.proxy {
        // 引擎（reqwest）接受 http/https 代理，也接受不带 scheme 的 host:port；
        // 带了 scheme 的就严格解析，不做补救。
        let parsed = if proxy.contains("://") {
            Url::parse(proxy)
        } else {
            Url::parse(&format!("http://{proxy}"))
        };
        if !parsed.is_ok_and(|u| matches!(u.scheme(), "http" | "https")) {
            return Err(tf(i18n, "err.bad_proxy", &[("proxy", proxy)]));
        }
    }
    if cli
        .user_agent
        .as_deref()
        .is_some_and(|ua| ua.chars().any(char::is_control))
    {
        return Err(i18n.t("err.bad_user_agent"));
    }
    Ok(())
}

/// 只认 http(s)，且要能解析成 URL：其余的交给引擎只会在重试里空转几轮，
/// 再报一个难懂的「网络错误」。
fn is_http_url(s: &str) -> bool {
    Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// `-i -` 读标准输入（aria2 同款约定）。
fn read_input(src: &str) -> std::io::Result<String> {
    if src == "-" {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut text)?;
        Ok(text)
    } else {
        std::fs::read_to_string(src)
    }
}

fn parse_input(i18n: &I18n, text: &str, src: &str) -> Result<Vec<Entry>, String> {
    let mut entries: Vec<Entry> = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !raw.starts_with([' ', '\t']) {
            entries.push(Entry::bare(line));
            continue;
        }
        let at = |msg: String| {
            tf(
                i18n,
                "err.input_line",
                &[
                    ("path", src),
                    ("line", &(idx + 1).to_string()),
                    ("reason", &msg),
                ],
            )
        };
        let Some(cur) = entries.last_mut() else {
            return Err(at(i18n.t("err.orphan_option")));
        };
        let Some((key, value)) = line.split_once('=') else {
            return Err(at(i18n.t("err.bad_option")));
        };
        match key.trim() {
            "out" => cur.out = Some(value.trim().to_string()),
            "dir" => cur.dir = Some(PathBuf::from(value.trim())),
            "header" => {
                let header = split_header(i18n, value).map_err(at)?;
                cur.header.push(header);
            }
            "sha256" => cur.sha256 = Some(value.trim().to_string()),
            other => return Err(at(tf(i18n, "err.unknown_option", &[("key", other)]))),
        }
    }
    Ok(entries)
}

/// `NAME: VALUE` → (NAME, VALUE)。形状不对的头交下去只会在引擎里变成
/// 重试几轮之后的「网络错误」，不如在这里说清楚。
fn split_header(i18n: &I18n, raw: &str) -> Result<(String, String), String> {
    let bad = || tf(i18n, "err.bad_header", &[("header", raw)]);
    let Some((name, value)) = raw.split_once(':') else {
        return Err(bad());
    };
    let name = name.trim();
    let name_ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic() && b != b':');
    let value_ok = !value.bytes().any(|b| b.is_ascii_control() && b != b'\t');
    if !(name_ok && value_ok) {
        return Err(bad());
    }
    Ok((name.to_string(), value.trim().to_string()))
}

/// URL → 落盘文件名：取路径最后一段并做百分号解码；路径为空（根地址、
/// 以 `/` 结尾）就用 `index.html`，与浏览器一致。
pub fn file_name_of(url: &str) -> String {
    let last = url_path(url)
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let name = percent_decode(last);
    // 解码后可能钻出路径分隔符、`..` 或控制字符：这是命令行边界，不能信。
    let safe = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control);
    if name.is_empty() {
        "index.html".into()
    } else if safe {
        name
    } else {
        "download".into()
    }
}

/// 只留路径：去掉 `scheme://authority` 与 `?query`、`#fragment`。
fn url_path(url: &str) -> &str {
    let Some((_, rest)) = url.split_once("://") else {
        return "";
    };
    match rest.find('/') {
        Some(i) => rest[i..].split(['?', '#']).next().unwrap_or_default(),
        None => "",
    }
}

/// 逐字节百分号解码；形状不对的 `%` 原样保留，非 UTF-8 字节按 U+FFFD 处理。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((hi << 4 | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser;

    use super::*;
    fn en() -> I18n {
        crate::i18n::build("en")
    }

    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("dk").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn file_name_from_url() {
        assert_eq!(file_name_of("http://h/a/b.zip"), "b.zip");
        assert_eq!(file_name_of("http://h/a/b.zip?x=1#frag"), "b.zip");
        assert_eq!(file_name_of("http://h/a/c?u=/x/y.zip"), "c");
        assert_eq!(file_name_of("http://h/core%20pack.zip"), "core pack.zip");
        assert_eq!(file_name_of("http://h/"), "index.html");
        assert_eq!(file_name_of("http://h"), "index.html");
        assert_eq!(file_name_of("https://h?dl=1"), "index.html");
        assert_eq!(file_name_of("http://h/%2e%2e"), "download");
        assert_eq!(file_name_of("http://h/a%2Fb"), "download");
        assert_eq!(file_name_of("http://h/%00a"), "download");
        assert_eq!(file_name_of("http://h/100%"), "100%");
        assert_eq!(file_name_of("http://h/%e4%b8%ad.zip"), "中.zip");
    }

    #[test]
    fn input_file_aria2_shape() {
        let text = "\n# comment\nhttp://h/1.zip\n  out=one.zip\nhttp://h/2.zip\n  dir=sub\n  header=X-A: b\n  sha256=ab\n";
        let entries = parse_input(&en(), text, "list.txt").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].out.as_deref(), Some("one.zip"));
        assert_eq!(entries[1].dir.as_deref(), Some(Path::new("sub")));
        assert_eq!(entries[1].header, [("X-A".into(), "b".into())]);
        assert_eq!(entries[1].sha256.as_deref(), Some("ab"));
    }

    #[test]
    fn input_file_errors_carry_line_numbers() {
        let i18n = en();
        let orphan = parse_input(&i18n, "  out=x\n", "l.txt").unwrap_err();
        assert!(orphan.contains("l.txt:1"), "{orphan}");
        let no_eq = parse_input(&i18n, "http://h/a\n  out\n", "l.txt").unwrap_err();
        assert!(no_eq.contains("l.txt:2"), "{no_eq}");
        let unknown = parse_input(&i18n, "http://h/a\n  split=8\n", "l.txt").unwrap_err();
        assert!(
            unknown.contains("l.txt:2") && unknown.contains("split"),
            "{unknown}"
        );
    }

    #[test]
    fn headers_split_at_first_colon() {
        let i18n = en();
        assert_eq!(
            split_header(&i18n, "cookie: a=b:c").unwrap(),
            ("cookie".into(), "a=b:c".into())
        );
        for bad in ["no-colon", "bad name: v", ": v", "x: a\r\nb"] {
            assert!(split_header(&i18n, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn plan_maps_cli_flags_onto_jobs() {
        let i18n = en();
        let sha = "a".repeat(64);
        let jobs = plan(
            &i18n,
            &cli(&[
                "-d",
                "out",
                "-o",
                "renamed.zip",
                "--sha256",
                &sha,
                "--header",
                "referer: https://h/",
                "http://h/a.zip",
            ]),
        )
        .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].dest, PathBuf::from("out").join("renamed.zip"));
        assert_eq!(jobs[0].sha256.as_deref(), Some(sha.as_str()));
        assert_eq!(jobs[0].headers, [("referer".into(), "https://h/".into())]);
    }

    #[test]
    fn plan_rejects_bad_input_before_starting_the_engine() {
        let i18n = en();
        let sha = "a".repeat(64);
        assert!(plan(&i18n, &cli(&["ftp://h/a"])).is_err());
        assert!(
            plan(&i18n, &cli(&["http://h/a", "http://h/a"]))
                .unwrap_err()
                .contains("a")
        );
        assert!(plan(&i18n, &cli(&["--header", "nope", "http://h/a"])).is_err());
        // --out / --sha256 只许用于单个下载
        assert!(plan(&i18n, &cli(&["-o", "x", "http://h/a", "http://h/b"])).is_err());
        assert!(plan(&i18n, &cli(&["--sha256", &sha, "http://h/a", "http://h/b"])).is_err());
        assert!(plan(&i18n, &cli(&["--sha256", "zz", "http://h/a"])).is_err());
        assert!(plan(&i18n, &cli(&[])).is_err());
        // 解析不了的地址
        assert!(plan(&i18n, &cli(&["http://"])).is_err());
        assert!(plan(&i18n, &cli(&["http://h/a b"])).is_ok());
    }

    #[test]
    fn engine_options_are_validated_before_the_engine_can_panic() {
        let i18n = en();
        assert!(plan(&i18n, &cli(&["--all-proxy", "socks4://h:1", "http://h/a"])).is_err());
        assert!(plan(&i18n, &cli(&["--all-proxy", "http://[bad", "http://h/a"])).is_err());
        assert!(
            plan(
                &i18n,
                &cli(&["--all-proxy", "http://127.0.0.1:7890", "http://h/a"])
            )
            .is_ok()
        );
        assert!(
            plan(
                &i18n,
                &cli(&["--all-proxy", "127.0.0.1:7890", "http://h/a"])
            )
            .is_ok()
        );
        assert!(plan(&i18n, &cli(&["-U", "a\nb", "http://h/a"])).is_err());
        assert!(plan(&i18n, &cli(&["-U", "dk/1.0", "http://h/a"])).is_ok());
    }
}
