//! 任务状态 → aria2 版式的各行文本。纯函数，不碰终端。
//!
//! 与 aria2 的差别只有一处取舍：它每个任务都印 `CN:n`（连接数），dk 单文件
//! 单连接、恒为 1，省掉这五个字符留给进度。

use std::time::Instant;

use anycms_i18n::I18n;

use crate::console::{Color, Line, timestamp};
use crate::fmt::{abbrev_size, percent, secfmt};
use crate::state::{JobState, Status, Tracker};

/// 紧凑读数里最多列几个任务（aria2 的 MAX_ITEM）。
const MAX_ITEMS: usize = 5;

/// `done/total(pct%)`；总长未知时没有百分比。
fn size_progress(job: &JobState) -> Line {
    let total = job.total.unwrap_or(0);
    let line = Line::new().push(
        None,
        format!("{}B/{}B", abbrev_size(job.downloaded), abbrev_size(total)),
    );
    match percent(job.downloaded, total) {
        Some(pct) => line.push(Some(Color::Cyan), format!("({pct}%)")),
        None => line,
    }
}

/// `[#gid done/total(pct%) DL:speed ETA:eta]`，aria2 的 printProgress。
/// ETA = 剩余字节 / 当前速度；速度为 0 或总长未知时省略。
pub fn progress(job: &JobState, now: Instant) -> Line {
    let speed = job.speed(now);
    let mut line = Line::new()
        .push(Some(Color::Magenta), "[")
        .push(None, format!("#{} ", job.gid))
        .extend(&size_progress(job));
    if job.status == Status::Active {
        line = line
            .push(None, " DL:")
            .push(Some(Color::Green), format!("{}B", abbrev_size(speed)));
    }
    if speed > 0
        && let Some(eta) = job.total.map(|t| t.saturating_sub(job.downloaded) / speed)
        && eta > 0
    {
        line = line
            .push(None, " ETA:")
            .push(Some(Color::Yellow), secfmt(eta));
    }
    line.push(Some(Color::Magenta), "]")
}

/// 单行读数。只有一个任务在跑就是它的完整进度行；多个任务是 aria2 的紧凑
/// 形式——总速度打头，各任务只留进度，没列出来的连同排队中的并进 `(+N)`。
/// 没有任务在跑时返回空行，调用方不画。
pub fn readout(tracker: &Tracker, now: Instant) -> Line {
    let active: Vec<&JobState> = tracker
        .jobs()
        .iter()
        .filter(|j| j.status == Status::Active)
        .collect();
    let mut line = Line::new();
    match active.as_slice() {
        [] => return line,
        [one] => line = line.extend(&progress(one, now)),
        many => {
            let total: u64 = many.iter().map(|j| j.speed(now)).sum();
            line = line
                .push(Some(Color::Magenta), "[")
                .push(None, "DL:")
                .push(Some(Color::Green), format!("{}B", abbrev_size(total)))
                .push(Some(Color::Magenta), "]");
            for job in many.iter().take(MAX_ITEMS) {
                line = line
                    .push(Some(Color::Magenta), "[")
                    .push(None, format!("#{} ", job.gid))
                    .extend(&size_progress(job))
                    .push(Some(Color::Magenta), "]");
            }
        }
    }
    let waiting = tracker
        .jobs()
        .iter()
        .filter(|j| j.status == Status::Queued)
        .count();
    let hidden = waiting + active.len().saturating_sub(MAX_ITEMS);
    if hidden > 0 {
        line = line.push(None, format!("(+{hidden})"));
    }
    line
}

/// 周期性摘要：标题、`=` 分隔线，然后每个在跑的任务一段（进度行、FILE、
/// `-` 分隔线）。
pub fn summary(i18n: &I18n, tracker: &Tracker, now: Instant, cols: usize) -> Vec<Line> {
    let head = format!(
        "{}{}{}{}",
        i18n.t("summary.title"),
        i18n.t("summary.as_of"),
        timestamp(&i18n.t("summary.time_format")),
        i18n.t("summary.tail")
    );
    let mut lines = vec![
        Line::new().push(None, head),
        Line::new().push(None, "=".repeat(cols)),
    ];
    for job in tracker.jobs().iter().filter(|j| j.status == Status::Active) {
        lines.push(progress(job, now));
        lines.push(Line::new().push(None, format!("FILE: {}", job.dest.display())));
        lines.push(Line::new().push(None, "-".repeat(cols)));
    }
    lines
}

/// 结束时的结果表与状态标识（aria2 的 showDownloadResults）。
pub fn results(i18n: &I18n, tracker: &Tracker) -> Vec<Line> {
    let mut lines = vec![
        Line::new(),
        Line::new().push(None, i18n.t("results.title")),
        Line::new().push(None, "gid   |stat|avg speed  |path/URI"),
        Line::new().push(None, format!("======+====+===========+{}", "=".repeat(55))),
    ];
    lines.extend(tracker.jobs().iter().map(result_row));
    // 图例只列出现过的状态。
    let has = |s| tracker.jobs().iter().any(|j| j.status == s);
    let legend: Vec<String> = [
        (Status::Done, "results.ok"),
        (Status::Failed, "results.err"),
        (Status::Incomplete, "results.inpr"),
    ]
    .into_iter()
    .filter(|(s, _)| has(*s))
    .map(|(_, key)| i18n.t(key))
    .collect();
    if !legend.is_empty() {
        lines.push(Line::new());
        lines.push(Line::new().push(None, i18n.t("results.legend")));
        lines.push(Line::new().push(None, legend.join("")));
    }
    lines
}

fn result_row(job: &JobState) -> Line {
    let (name, color) = match job.status {
        Status::Done => ("OK", Color::BoldGreen),
        Status::Incomplete => ("INPR", Color::BoldBlue),
        Status::Failed | Status::Queued | Status::Active => ("ERR", Color::BoldRed),
    };
    let speed = job
        .avg_speed()
        .map_or_else(|| "n/a".into(), |v| format!("{}B/s", abbrev_size(v)));
    // 状态列固定 4 宽：着色只罩住状态词本身，补白在外面（aria2 同款）。
    let pad = " ".repeat(4 - name.len());
    Line::new()
        .push(None, format!("{}|", job.gid))
        .push(Some(color), name)
        .push(None, pad)
        .push(None, "|")
        .push(None, format!("{speed:>11}|"))
        .push(None, job.dest.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    use crate::i18n;
    use downkit::{Event, Job};

    /// 按 `(结局, 已下字节, 总长)` 造一个任务：用真实事件喂出来，状态路径与
    /// 运行时一致。进度在 t0 → t0 + 2 秒之间匀速到达（11 拍，首拍为 0），
    /// 结局事件在 t0 + 2 秒。
    fn tracker(spec: &[(Status, u64, Option<u64>)]) -> (Tracker, Instant) {
        let jobs: Vec<Job> = spec
            .iter()
            .enumerate()
            .map(|(i, _)| Job {
                url: format!("http://h/{i}"),
                dest: Path::new("/dl").join(format!("{i}.zip")),
                sha256: None,
                headers: Vec::new(),
            })
            .collect();
        let mut t = Tracker::new(&jobs, |_| 0);
        let t0 = Instant::now();
        let full = Duration::from_secs(2);
        for (i, (status, bytes, total)) in spec.iter().enumerate() {
            let id = i as downkit::JobId + 1;
            t.register(id, i);
            if *status == Status::Queued {
                continue;
            }
            t.apply(&Event::Started { id }, t0);
            for k in 0..=10u64 {
                let at = t0 + full * k as u32 / 10;
                t.apply(
                    &Event::Progress {
                        id,
                        downloaded: bytes * k / 10,
                        total: *total,
                    },
                    at,
                );
            }
            let t1 = t0 + full;
            let _ = match status {
                Status::Done => t.apply(
                    &Event::Done {
                        id,
                        dest: Path::new("x").into(),
                        size: *bytes,
                        resumed: false,
                    },
                    t1,
                ),
                Status::Failed => t.apply(
                    &Event::Failed {
                        id,
                        error: "HTTP 404 Not Found".into(),
                        retryable: false,
                    },
                    t1,
                ),
                Status::Active => None,
                _ => t.apply(&Event::Canceled { id }, t1),
            };
        }
        (t, t0)
    }

    fn plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.render(false, usize::MAX)).collect()
    }

    /// 传输停了一个窗口以上再渲染：速度归零。
    const IDLE: Duration = Duration::from_secs(7);

    #[test]
    fn progress_line_matches_aria2_shape() {
        let (t, t0) = tracker(&[(Status::Active, 12 * 1024 * 1024, Some(120 * 1024 * 1024))]);
        // 2 秒下完 12MiB：速度 6MiB/s，剩 108MiB → ETA 18s
        let line = progress(&t.jobs()[0], t0 + Duration::from_secs(2)).render(false, usize::MAX);
        assert!(line.starts_with("[#"), "{line}");
        let tail = &line[line.find(' ').unwrap()..];
        assert_eq!(tail, " 12MiB/120MiB(10%) DL:6.0MiB ETA:18s]");
    }

    #[test]
    fn eta_and_speed_omit_when_unknown_or_idle() {
        // 总长未知：有 DL 没有 ETA；停转之后速度是 0
        let (t, t0) = tracker(&[(Status::Active, 1024, None)]);
        let line = progress(&t.jobs()[0], t0 + IDLE).render(false, usize::MAX);
        assert!(line.ends_with(" 1.0KiB/0B DL:0B]"), "{line}");
        // 已完成的任务不再印 DL
        let (done, t0) = tracker(&[(Status::Done, 2048, Some(2048))]);
        let line = progress(&done.jobs()[0], t0 + IDLE).render(false, usize::MAX);
        assert!(
            line.contains("2.0KiB/2.0KiB(100%)") && !line.contains("DL"),
            "{line}"
        );
    }

    #[test]
    fn readout_single_full_multi_compact() {
        let (single, t0) = tracker(&[
            (Status::Active, 1024, Some(2048)),
            (Status::Queued, 0, None),
        ]);
        let line = readout(&single, t0 + IDLE).render(false, usize::MAX);
        // 单任务：完整进度行；排队数并入 (+N)
        assert!(line.starts_with("[#") && line.ends_with("](+1)"), "{line}");

        let (multi, t0) = tracker(&[
            (Status::Active, 1024, Some(2048)),
            (Status::Active, 0, None),
            (Status::Queued, 0, None),
            (Status::Queued, 0, None),
        ]);
        let line = readout(&multi, t0 + IDLE).render(false, usize::MAX);
        // 多任务：总速度打头，各任务只留进度
        assert!(line.starts_with("[DL:0B][#"), "{line}");
        assert!(line.ends_with("](+2)"), "{line}");
        assert_eq!(line.matches("[#").count(), 2, "{line}");

        let (idle, t0) = tracker(&[(Status::Done, 1, Some(1))]);
        assert_eq!(readout(&idle, t0).render(false, usize::MAX), "");
    }

    #[test]
    fn summary_lists_active_downloads() {
        let i18n = i18n::build("en");
        let (t, t0) = tracker(&[
            (Status::Done, 1, Some(1)),
            (Status::Active, 1024, Some(2048)),
        ]);
        let lines = plain(&summary(&i18n, &t, t0 + Duration::from_secs(2), 10));
        assert_eq!(lines.len(), 5);
        assert!(
            lines[0].starts_with(" *** Download Progress Summary as of "),
            "{lines:?}"
        );
        assert!(lines[0].ends_with(" *** "), "{lines:?}");
        assert_eq!(lines[1], "==========");
        // 2 秒下了 1024 字节：512 B/s，剩 1024 → ETA 2s
        assert!(
            lines[2].starts_with("[#") && lines[2].contains(" 1.0KiB/2.0KiB(50%) DL:512B ETA:2s]"),
            "{lines:?}"
        );
        assert_eq!(lines[3], "FILE: /dl/1.zip");
        assert_eq!(lines[4], "----------");
    }

    #[test]
    fn results_table_matches_aria2_layout() {
        let i18n = i18n::build("en");
        let (t, _) = tracker(&[
            (Status::Done, 2 * 1024 * 1024, Some(2 * 1024 * 1024)),
            (Status::Failed, 0, None),
            (Status::Incomplete, 512 * 1024, Some(1024 * 1024)),
        ]);
        let g = |i: usize| t.jobs()[i].gid.as_str();
        assert_eq!(
            plain(&results(&i18n, &t)),
            [
                "".to_string(),
                "Download Results:".to_string(),
                "gid   |stat|avg speed  |path/URI".to_string(),
                "======+====+===========+======================================================="
                    .to_string(),
                format!("{}|OK  |   1.0MiB/s|/dl/0.zip", g(0)),
                format!("{}|ERR |       0B/s|/dl/1.zip", g(1)),
                format!("{}|INPR|   256KiB/s|/dl/2.zip", g(2)),
                "".to_string(),
                "Status Legend:".to_string(),
                "(OK):download completed.(ERR):error occurred.(INPR):download in-progress."
                    .to_string(),
            ]
        );
        // 中文沿用 aria2 官方翻译的用词
        let zh = i18n::build("zh-CN");
        let rows = plain(&results(&zh, &t));
        assert_eq!(rows[1], "下载结果：");
        assert_eq!(rows[9], "(OK):下载完成。(ERR):发生错误。(INPR):下载中。");
    }

    #[test]
    fn legend_only_lists_statuses_that_occurred() {
        let i18n = i18n::build("en");
        let (t, _) = tracker(&[(Status::Done, 1, Some(1)), (Status::Done, 1, Some(1))]);
        let rows = plain(&results(&i18n, &t));
        assert_eq!(rows.last().unwrap(), "(OK):download completed.");
    }

    #[test]
    fn status_cell_is_four_columns_wide_even_colored() {
        let (t, _) = tracker(&[(Status::Done, 1, Some(1))]);
        let row = result_row(&t.jobs()[0]);
        let plain = row.render(false, usize::MAX);
        let colored = row.render(true, usize::MAX);
        assert!(plain.contains("|OK  |"), "{plain}");
        assert!(colored.contains("|\x1b[1;32mOK\x1b[0m  |"), "{colored}");
    }
}
