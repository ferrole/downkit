//! 界面语言。翻译文件在 `locales/`，编译期嵌入；进程只有一种语言，启动时
//! 定死。
//!
//! 顺序：先看 `--lang`，没有再按 DK_LANG、LANGUAGE、LC_ALL、LC_MESSAGES、LANG
//! 取系统语言，都对不上回退到 en。环境变量是 `zh_CN.UTF-8` 这种形态，要先
//! 规范成 `zh-CN` 再交给 anycms-i18n 协商。

use anycms_i18n::{I18n, I18nBuilder, embed_locales, negotiate_locale, set_global};

pub const FALLBACK: &str = "en";

/// 构建指定默认语言的实例（测试里也用它拿到确定的语言）。
pub fn build(locale: &str) -> I18n {
    let translations = embed_locales!("locales");
    I18nBuilder::new()
        .default_locale(locale)
        .fallback_locale(FALLBACK)
        .embedded_translations(translations)
        .and_then(I18nBuilder::build)
        .expect("dk: locales/*.toml 无法解析")
}

/// 启动入口：定语言、建实例、装进全局（clap 的帮助文案只能经全局 `t!` 取）。
pub fn init(explicit: Option<&str>) -> I18n {
    let available: Vec<&str> = embed_locales!("locales").iter().map(|(l, _)| *l).collect();
    let wanted = explicit
        .map(str::to_string)
        .or_else(system_locale)
        .unwrap_or_else(|| FALLBACK.into());
    let i18n = build(&negotiate_locale(&wanted, &available, FALLBACK));
    // 只有首次调用能装上；重复调用（测试）保持第一个实例即可。
    let _ = set_global(i18n.clone());
    i18n
}

/// 从参数里预扫 `--lang`：帮助文案本身是翻译的，clap 一构建命令就要它。
/// 只认 `--lang=value`、`--lang value` 两种形态，`--` 之后不看；给了多次以
/// 最后一次为准（与 clap 一致）。形态不对的留给 clap 去报错。
pub fn pre_scan_lang<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut lang = None;
    let mut args = args.into_iter().skip(1);
    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "--" => break,
            "--lang" => {
                lang = args.next().map(|v| v.as_ref().to_string());
            }
            _ if arg.starts_with("--lang=") => {
                lang = Some(arg["--lang=".len()..].to_string());
            }
            _ => {}
        }
    }
    // 值缺失或看着像别的选项：不是我们要的语言，交给 clap 判。
    lang.filter(|v| !v.is_empty() && !v.starts_with('-'))
}

fn system_locale() -> Option<String> {
    let raw = ["DK_LANG", "LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty() && v != "C" && v != "POSIX")?;
    // 只取 `zh_CN` 这一段：编码（.UTF-8）和修饰词（@latin）都不参与匹配。
    let tag = raw.split(['.', '@']).next()?.replace('_', "-");
    Some(tag)
}

/// 插值版的 `t`：库自带的 `t_with_args` 每次都要显式传 locale。
pub fn tf(i18n: &I18n, key: &str, args: &[(&str, &str)]) -> String {
    i18n.t_with_args(key, i18n.default_locale(), args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_scan_lang_forms() {
        let scan =
            |a: &[&str]| pre_scan_lang(a.iter().map(|s| s.to_string())).map(|v| v.to_string());
        assert_eq!(
            scan(&["dk", "http://x", "--lang", "zh-CN"]).as_deref(),
            Some("zh-CN")
        );
        assert_eq!(
            scan(&["dk", "--lang=ja", "http://x"]).as_deref(),
            Some("ja")
        );
        assert_eq!(scan(&["dk", "http://x"]), None);
        assert_eq!(scan(&["dk", "--", "--lang", "zh-CN"]), None);
        assert_eq!(scan(&["dk", "--lang"]), None);
        assert_eq!(scan(&["dk", "--lang", "--quiet"]), None);
        assert_eq!(scan(&["dk", "--lang="]), None);
        // 给了多次以最后一次为准
        assert_eq!(
            scan(&["dk", "--lang", "en", "--lang=zh-CN"]).as_deref(),
            Some("zh-CN")
        );
        assert_eq!(
            scan(&["dk", "--lang=zh-CN", "--lang", "en"]).as_deref(),
            Some("en")
        );
    }

    #[test]
    fn both_locales_build_and_fall_back() {
        let zh = build("zh-CN");
        assert_eq!(zh.t("results.title"), "下载结果：");
        let en = build("en");
        assert_eq!(en.t("results.title"), "Download Results:");
        // 缺的键原样返回键名，插值用 %{name}
        assert_eq!(
            tf(&en, "log.complete", &[("path", "/a b")]),
            "Download complete: /a b"
        );
        assert_eq!(en.t("no.such.key"), "no.such.key");
    }
}
