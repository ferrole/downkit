//! 控制台输出：日志行、单行原地刷新的读数、周期性摘要。版式与配色对齐
//! aria2 1.37（`ConsoleStatCalc` / `Logger::writeLog`）。
//!
//! 终端只用到两个纯可打印的控制手段——`\r` 回行首、空格覆盖——所以不依赖
//! 终端对转义序列的支持；颜色转义在非终端 / `NO_COLOR` 下由 anstream 剥掉。

use std::io::{IsTerminal, Write};

use anstream::{AutoStream, ColorChoice};

/// 颜色转义。只在渲染时决定发不发，宽度计算永远只看可见字符。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Magenta,
    Green,
    Yellow,
    Cyan,
    BoldGreen,
    BoldRed,
    BoldBlue,
}

impl Color {
    fn code(self) -> &'static str {
        match self {
            Self::Magenta => "\x1b[35m",
            Self::Green => "\x1b[32m",
            Self::Yellow => "\x1b[33m",
            Self::Cyan => "\x1b[36m",
            Self::BoldGreen => "\x1b[1;32m",
            Self::BoldRed => "\x1b[1;31m",
            Self::BoldBlue => "\x1b[1;34m",
        }
    }
}

/// 一行文本：若干段，各带可选颜色。`push` 按值返回，方便链式拼装。
#[derive(Default)]
pub struct Line(Vec<(Option<Color>, String)>);

impl Line {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(mut self, color: Option<Color>, text: impl Into<String>) -> Self {
        self.0.push((color, text.into()));
        self
    }

    /// 追加另一行的全部段落。
    pub fn extend(mut self, other: &Line) -> Self {
        self.0.extend(other.0.iter().cloned());
        self
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 渲染成可写出的字符串。`limit` 是可见宽度上限，超出部分截掉——读数行
    /// 一旦折行，`\r` 就回不到行首了。
    pub fn render(&self, color: bool, limit: usize) -> String {
        let mut out = String::new();
        let mut left = limit;
        for (c, text) in &self.0 {
            if left == 0 {
                break;
            }
            let cut = text.chars().count().min(left);
            left -= cut;
            let piece: String = text.chars().take(cut).collect();
            match c.filter(|_| color) {
                Some(c) => {
                    out.push_str(c.code());
                    out.push_str(&piece);
                    out.push_str("\x1b[0m");
                }
                None => out.push_str(&piece),
            }
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Notice,
    Error,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Self::Notice => "NOTICE",
            Self::Error => "ERROR",
        }
    }

    fn color(self) -> Color {
        match self {
            Self::Notice => Color::BoldGreen,
            Self::Error => Color::BoldRed,
        }
    }
}

pub struct Console {
    out: AutoStream<std::io::Stdout>,
    /// stdout 是终端：读数行原地刷新。重定向时不画读数，只留日志、摘要和结果。
    tty: bool,
    color: bool,
    /// `-q`：什么都不输出，只剩退出码。
    quiet: bool,
    /// 当前行上还挂着一条没换行的读数：写任何别的东西之前先把它擦掉。
    readout_shown: bool,
}

impl Console {
    pub fn new(quiet: bool) -> Self {
        let raw = std::io::stdout();
        let choice = AutoStream::choice(&raw);
        let tty = raw.is_terminal();
        Self {
            color: matches!(choice, ColorChoice::Always | ColorChoice::AlwaysAnsi),
            out: AutoStream::new(raw, choice),
            tty,
            quiet,
            readout_shown: false,
        }
    }

    /// 可见宽度上限：终端宽度减一（有些终端写满最后一列会自动换行）。
    pub fn cols(&self) -> usize {
        let width = if self.tty {
            terminal_size::terminal_size().map_or(80, |(w, _)| w.0.max(1) as usize)
        } else {
            80
        };
        (width - 1).max(1)
    }

    fn write(&mut self, s: &str) {
        if self.quiet {
            return;
        }
        // 写不出去（`| head` 提前关了管道等）不是下载失败的理由，静默继续。
        let _ = self.out.write_all(s.as_bytes());
        let _ = self.out.flush();
    }

    /// 擦掉当前行的读数（如果有）。收尾时必须调一次：否则退出后 shell 提示符
    /// 会接在读数后面。
    pub fn clear_readout(&mut self) {
        if self.readout_shown {
            self.write(&format!("\r{}\r", " ".repeat(self.cols())));
            self.readout_shown = false;
        }
    }

    /// 日志行：`MM/DD HH:MM:SS [NOTICE] 消息`，时间取本地时区（aria2 同款）。
    pub fn log(&mut self, level: Level, msg: &str) {
        self.clear_readout();
        let line = Line::new()
            .push(None, timestamp("%m/%d %H:%M:%S"))
            .push(None, " [")
            .push(Some(level.color()), level.name())
            .push(None, "] ")
            .push(None, msg);
        self.writeln(&line);
    }

    /// 写一行并换行。
    pub fn writeln(&mut self, line: &Line) {
        self.clear_readout();
        let mut s = line.render(self.color, usize::MAX);
        s.push('\n');
        self.write(&s);
    }

    /// 画读数行：不换行，下一次画之前用 `\r` + 空格擦掉重画。
    pub fn readout(&mut self, line: &Line) {
        if !self.tty {
            return;
        }
        self.clear_readout();
        let s = line.render(self.color, self.cols());
        self.write(&s);
        self.readout_shown = true;
    }
}

/// `chrono` 的格式串出错会 panic。格式串来自我们自己的翻译文件，两个语言
/// 都有测试盖着（见 i18n 测试），所以直接用。
pub fn timestamp(fmt: &str) -> String {
    chrono::Local::now().format(fmt).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_truncates_by_visible_width_and_escapes_only_when_colored() {
        let line = Line::new()
            .push(Some(Color::Green), "DL:")
            .push(Some(Color::Yellow), "1.2Mi")
            .push(None, " tail");
        assert_eq!(line.render(false, 100), "DL:1.2Mi tail");
        assert_eq!(
            line.render(true, 100),
            "\x1b[32mDL:\x1b[0m\x1b[33m1.2Mi\x1b[0m tail"
        );
        assert_eq!(line.render(false, 5), "DL:1.");
        // 截断点落在带色段里也要收尾 reset
        assert_eq!(line.render(true, 5), "\x1b[32mDL:\x1b[0m\x1b[33m1.\x1b[0m");
        assert_eq!(line.render(true, 0), "");
    }
}
