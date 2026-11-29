//! 运行循环：入队 → 消费引擎事件 → 定时刷新读数 / 摘要 → 收尾出结果。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anycms_i18n::I18n;
use downkit::{Engine, EngineBuilder, Job};

use crate::args::{Cli, DownloadResult};
use crate::console::{Console, Level, Line};
use crate::i18n::tf;
use crate::state::{Change, Status, Tracker};
use crate::view;

/// 读数刷新间隔（aria2 的 calculateStat 每秒至多一次）。
const TICK: Duration = Duration::from_secs(1);
/// 没有事件时也定期醒来，看 Ctrl-C 和停机宽限期到没到。
const POLL: Duration = Duration::from_millis(100);
/// Ctrl-C 之后留给运行中任务收尾的时间。worker 在每块数据之间检查停机旗标，
/// 但一次读阻塞最长要等到引擎的读超时（30 秒），所以不能无限等：宽限期一过
/// 就带着现有的 .part 直接退出，反正续传现场随进度落了盘。
const GRACE: Duration = Duration::from_millis(1000);

/// 跑完所有任务，返回进程退出码（见 [`Tracker::exit_code`]）。
pub fn run(i18n: &I18n, cli: &Cli, jobs: Vec<Job>) -> i32 {
    let mut console = Console::new(cli.quiet);
    let interrupts = install_interrupt_handler();
    let engine = build_engine(cli);
    let rx = engine.take_events().expect("downkit: 事件接收端已被取走");

    let mut tracker = Tracker::new(&jobs, part_len);
    for (index, job) in jobs.into_iter().enumerate() {
        let id = engine.enqueue(job);
        tracker.register(id, index);
    }

    // aria2：启动后第一拍就出一份摘要，之后每个间隔一份。
    let start = Instant::now();
    let mut next_tick = start;
    let mut next_summary = start;
    let mut stopping: Option<Instant> = None;

    while !tracker.all_settled() {
        let now = Instant::now();
        let wake = next_tick.min(now + POLL);
        match rx.recv_timeout(wake.saturating_duration_since(now)) {
            Ok(ev) => {
                // 速度窗口按接收时刻计。
                if let Some(change) = tracker.apply(&ev, Instant::now()) {
                    log_change(&mut console, i18n, &tracker, change);
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        let count = interrupts.load(Ordering::SeqCst);
        if count >= 2 {
            console.log(Level::Notice, &i18n.t("log.emergency"));
            break;
        }
        if count == 1 && stopping.is_none() {
            console.log(Level::Notice, &i18n.t("log.shutdown"));
            engine.shutdown();
            stopping = Some(now);
        }

        if now >= next_tick {
            let running = tracker.jobs().iter().any(|j| j.status == Status::Active);
            let waiting = tracker.jobs().iter().any(|j| j.status == Status::Queued);
            // 还有任务排队却没一个起跑（刚入队、任务交接的空档）：这一拍没东西
            // 可画，别把它消费掉，稍后再来看。
            next_tick = if running || !waiting {
                now + TICK
            } else {
                now + POLL
            };
            if running && stopping.is_none() && cli.summary_interval > 0 && now >= next_summary {
                next_summary = now + Duration::from_secs(cli.summary_interval);
                for line in view::summary(i18n, &tracker, now, console.cols()) {
                    console.writeln(&line);
                }
                console.writeln(&Line::new());
            }
            let line = view::readout(&tracker, now);
            if !line.is_empty() {
                console.readout(&line);
            }
        }

        if let Some(since) = stopping
            && now >= since + GRACE
        {
            break;
        }
    }

    finish(&mut console, i18n, cli, &mut tracker)
}

/// 收尾：读数擦掉，未完成的逐个点名，结果表，续传提示。
fn finish(console: &mut Console, i18n: &I18n, cli: &Cli, tracker: &mut Tracker) -> i32 {
    console.clear_readout();
    tracker.settle(Instant::now());
    for job in tracker.jobs() {
        if job.status == Status::Incomplete {
            let path = job.dest.display().to_string();
            let msg = tf(
                i18n,
                "log.not_complete",
                &[("gid", &job.gid), ("path", &path)],
            );
            console.log(Level::Notice, &msg);
        }
    }
    if cli.download_result != DownloadResult::Hide {
        for line in view::results(i18n, tracker) {
            console.writeln(&line);
        }
    }
    if tracker.any_incomplete() {
        console.writeln(&Line::new());
        console.writeln(&Line::new().push(None, i18n.t("log.resume_hint")));
    }
    tracker.exit_code()
}

/// 日志：开始 / 完成 / 失败三种变化各一行。
fn log_change(console: &mut Console, i18n: &I18n, tracker: &Tracker, change: Change) {
    let (level, msg) = match change {
        Change::Started(i) => {
            let gid = &tracker.jobs()[i].gid;
            (Level::Notice, tf(i18n, "log.started", &[("gid", gid)]))
        }
        Change::Done(i) => {
            let path = tracker.jobs()[i].dest.display().to_string();
            (Level::Notice, tf(i18n, "log.complete", &[("path", &path)]))
        }
        Change::Failed(i) => {
            let job = &tracker.jobs()[i];
            let msg = tf(
                i18n,
                "log.failed",
                &[("gid", &job.gid), ("error", job.error().unwrap_or(""))],
            );
            (Level::Error, msg)
        }
    };
    console.log(level, &msg);
}

/// 启动前 `.part` 里已有的字节数（续传现场）。文件名约定 `<dest>.part` 是库的
/// README 写明的断点续传语义；拿不到就当 0，只会让平均速度虚高，不影响下载。
fn part_len(dest: &Path) -> u64 {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    std::fs::metadata(dest.with_file_name(format!("{name}.part"))).map_or(0, |m| m.len())
}

fn build_engine(cli: &Cli) -> Engine {
    // aria2 的 --max-tries=0 是不限次数；引擎里 0 表示不重试，用上限值表示不限。
    let max_tries = if cli.max_tries == 0 {
        u32::MAX
    } else {
        cli.max_tries
    };
    let mut builder = EngineBuilder::new()
        .concurrency(cli.jobs)
        .max_retries(max_tries);
    if let Some(ua) = &cli.user_agent {
        builder = builder.user_agent(ua.clone());
    }
    if let Some(proxy) = &cli.proxy {
        builder = builder.proxy_url(proxy.clone());
    }
    if cli.direct {
        builder = builder.direct();
    }
    builder.build()
}

fn install_interrupt_handler() -> Arc<AtomicU32> {
    let count = Arc::new(AtomicU32::new(0));
    let bumps = Arc::clone(&count);
    // 装不上（极少见）就保持系统默认行为——Ctrl-C 直接终止进程：.part 与控制
    // 文件随进度落盘，续传现场仍然在，只是看不到结果表。此时计数器永远是 0。
    let _ = ctrlc::set_handler(move || {
        bumps.fetch_add(1, Ordering::SeqCst);
    });
    count
}
