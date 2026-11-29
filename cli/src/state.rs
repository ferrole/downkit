//! 任务状态跟踪：引擎事件 → 每个任务的进度 / 速度 / 结局。
//!
//! 速度是「最近一个窗口内的平均」而不是相邻两拍进度之差：引擎约 200ms
//! 一拍，抖动大；窗口取 5 秒。传输停住时没有新事件进来，速度靠渲染时刻
//! 反推，随窗口滑过去线性降到 0。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use downkit::{Event, Job, JobId};

use crate::fmt::gid;

const WINDOW: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Queued,
    Active,
    Done,
    Failed,
    /// 被 Ctrl-C / 停机打断，或停机时还在排队。.part 留着，下次接着传。
    Incomplete,
}

/// 一拍进度。`bytes` 是 .part 的总长度（含续传前已有的部分）。
#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    bytes: u64,
}

pub struct JobState {
    pub gid: String,
    pub dest: PathBuf,
    pub status: Status,
    pub downloaded: u64,
    pub total: Option<u64>,
    /// 本次运行实际传输的字节数（续传时不含此前已有的部分）。
    pub transferred: u64,
    error: Option<String>,
    started: Option<Instant>,
    /// 起跑那一刻的已下字节数：速度窗口在窗口填满之前的起点。
    baseline: u64,
    /// 启动前目标文件就已存在（引擎的语义：存在即完整，直接判定完成）。
    dest_existed: bool,
    ended: Option<Instant>,
    samples: VecDeque<Sample>,
}

impl JobState {
    /// `resumed` = 启动前 `.part` 里已有的字节数（续传现场）。它不是本次传输
    /// 的，但第一拍进度就会把它报出来，所以得当作起点。
    fn new(index: usize, job: &Job, resumed: u64) -> Self {
        Self {
            gid: gid(index),
            dest: job.dest.clone(),
            status: Status::Queued,
            downloaded: resumed,
            total: None,
            transferred: 0,
            error: None,
            started: None,
            baseline: resumed,
            dest_existed: job.dest.exists(),
            ended: None,
            samples: VecDeque::new(),
        }
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// 本次运行的平均速度（字节/秒）；没跑起来或耗时长为零时是 None。
    pub fn avg_speed(&self) -> Option<u64> {
        let elapsed = self.ended? - self.started?;
        (elapsed > Duration::ZERO).then(|| transferred_per_sec(self.transferred, elapsed))
    }

    fn set_bytes(&mut self, now: Instant, bytes: u64) {
        // 字节数回退 = 引擎发现内容变过、丢了旧 .part 从头重下：重下的全算本次传输。
        self.transferred += if bytes >= self.downloaded {
            bytes - self.downloaded
        } else {
            bytes
        };
        self.downloaded = bytes;
        self.samples.push_back(Sample { at: now, bytes });
        // 多留一个滑出窗口的旧样本，给窗口起点插值用。
        while self.samples.len() > 2
            && now
                .checked_sub(WINDOW)
                .is_some_and(|cutoff| self.samples[1].at <= cutoff)
        {
            self.samples.pop_front();
        }
    }

    /// 最近一个窗口内的平均速度（字节/秒）。
    pub fn speed(&self, now: Instant) -> u64 {
        let Some((last_at, last_bytes)) = self.samples.back().map(|s| (s.at, s.bytes)) else {
            return 0;
        };
        let (Some(cutoff), Some(first_at)) =
            (now.checked_sub(WINDOW), self.samples.front().map(|s| s.at))
        else {
            return 0;
        };
        // 已经停了整整一个窗口：速度归零。
        if last_at <= cutoff {
            return 0;
        }
        // 窗口起点是 cutoff。窗口还没填满（刚起跑）就以起跑时刻和当时的字节
        // 数为起点，这样第一拍进度就能给出速度，而不是先显示一拍 0B。
        let (anchor_at, anchor_bytes) = if cutoff <= first_at {
            (self.started.unwrap_or(first_at), self.baseline)
        } else {
            (cutoff, self.bytes_at(cutoff))
        };
        transferred_per_sec(last_bytes.saturating_sub(anchor_bytes), now - anchor_at)
    }

    /// 时刻 `t` 的字节数：在相邻两拍之间线性插值。
    fn bytes_at(&self, t: Instant) -> u64 {
        let Some(next) = self.samples.iter().position(|s| s.at >= t) else {
            return self.samples.back().map_or(0, |s| s.bytes);
        };
        let Some(prev) = next.checked_sub(1).and_then(|i| self.samples.get(i)) else {
            return self.samples[next].bytes;
        };
        let span = self.samples[next].at - prev.at;
        if span.is_zero() {
            return self.samples[next].bytes;
        }
        let ratio = (t - prev.at).as_secs_f64() / span.as_secs_f64();
        let delta = self.samples[next].bytes.saturating_sub(prev.bytes) as f64;
        (prev.bytes as f64 + delta * ratio) as u64
    }
}

fn transferred_per_sec(bytes: u64, elapsed: Duration) -> u64 {
    if elapsed.is_zero() {
        return 0;
    }
    (bytes as f64 / elapsed.as_secs_f64()) as u64
}

/// 一次需要写日志的状态变化。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Started(usize),
    Done(usize),
    Failed(usize),
}

/// 全部任务的状态表。
pub struct Tracker {
    jobs: Vec<JobState>,
    ids: HashMap<JobId, usize>,
}

impl Tracker {
    /// `part_len` 报告一个任务启动前 `.part` 里已有的字节数（见 [`JobState::new`]）。
    pub fn new(jobs: &[Job], part_len: impl Fn(&Path) -> u64) -> Self {
        Self {
            jobs: jobs
                .iter()
                .enumerate()
                .map(|(i, j)| JobState::new(i, j, part_len(&j.dest)))
                .collect(),
            ids: HashMap::new(),
        }
    }

    /// 记下 `Engine::enqueue` 返回的 id 对应哪个任务。
    pub fn register(&mut self, id: JobId, index: usize) {
        self.ids.insert(id, index);
    }

    pub fn jobs(&self) -> &[JobState] {
        &self.jobs
    }

    /// 吸收一个引擎事件，返回需要写日志的变化。
    pub fn apply(&mut self, ev: &Event, now: Instant) -> Option<Change> {
        let index = *match ev {
            Event::Started { id }
            | Event::Progress { id, .. }
            | Event::Done { id, .. }
            | Event::Failed { id, .. }
            | Event::Canceled { id } => self.ids.get(id)?,
        };
        let job = &mut self.jobs[index];
        match ev {
            Event::Started { .. } => {
                job.status = Status::Active;
                job.started = Some(now);
                job.baseline = job.downloaded;
                Some(Change::Started(index))
            }
            Event::Progress {
                downloaded, total, ..
            } => {
                job.set_bytes(now, *downloaded);
                job.total = *total;
                None
            }
            Event::Done { size, .. } => {
                // 目标文件启动前就在、期间又没收到过进度 = 引擎没走网络直接判定
                // 完成。不算传输量，否则平均速度会是「文件大小除以零点几毫秒」。
                if job.dest_existed && job.samples.is_empty() {
                    job.downloaded = *size;
                } else {
                    job.set_bytes(now, *size);
                }
                job.status = Status::Done;
                job.ended = Some(now);
                Some(Change::Done(index))
            }
            Event::Failed { error, .. } => {
                job.status = Status::Failed;
                job.error = Some(error.clone());
                job.ended = Some(now);
                Some(Change::Failed(index))
            }
            Event::Canceled { .. } => {
                job.status = Status::Incomplete;
                job.ended = Some(now);
                None
            }
        }
    }

    /// 停机收尾：还在排队或运行的一律算未完成（排队中的任务不会再有事件）。
    pub fn settle(&mut self, now: Instant) {
        for job in &mut self.jobs {
            if matches!(job.status, Status::Queued | Status::Active) {
                job.status = Status::Incomplete;
                job.ended = Some(now);
            }
        }
    }

    /// 每个任务都有了结局（完成 / 失败 / 未完成）。
    pub fn all_settled(&self) -> bool {
        self.jobs
            .iter()
            .all(|j| !matches!(j.status, Status::Queued | Status::Active))
    }

    pub fn any_incomplete(&self) -> bool {
        self.jobs.iter().any(|j| j.status == Status::Incomplete)
    }

    /// aria2 的退出码约定：全部完成 0；有失败取最后一个失败任务的码；只有
    /// 未完成的 7。
    pub fn exit_code(&self) -> i32 {
        let failed = self.jobs.iter().filter(|j| j.status == Status::Failed);
        if let Some(code) = failed
            .filter_map(|j| j.error())
            .map(exit_code_of)
            .next_back()
        {
            return code;
        }
        if self.jobs.iter().any(|j| j.status != Status::Done) {
            7
        } else {
            0
        }
    }
}

/// downkit 的 `Event::Failed` 只给文案，这里按它自己的文案前缀归类成 aria2
/// 的退出码（集成测试钉着这几条前缀）：
/// 3 资源不存在/被拒、6 网络或服务端问题（重试耗尽）、32 校验和不匹配、1 其他。
fn exit_code_of(error: &str) -> i32 {
    if error.starts_with("sha256 校验不匹配") {
        return 32;
    }
    if let Some(code) = error.strip_prefix("HTTP ").and_then(http_status) {
        return match code {
            408 | 429 => 6,
            400..=499 => 3,
            _ => 6,
        };
    }
    if ["网络错误", "读超时", "连接/响应头超时"]
        .iter()
        .any(|p| error.starts_with(p))
    {
        return 6;
    }
    1
}

/// 取 `HTTP 404 Not Found` 开头的状态码。
fn http_status(rest: &str) -> Option<u16> {
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn job(url: &str) -> Job {
        Job {
            url: url.into(),
            dest: Path::new(url).to_path_buf(),
            sha256: None,
            headers: Vec::new(),
        }
    }

    #[test]
    fn speed_is_windowed_and_decays_when_stalled() {
        let mut t = Tracker::new(&[job("http://h/a")], |_| 0);
        t.register(1, 0);
        let t0 = Instant::now();
        let tick = Duration::from_millis(200);
        t.apply(&Event::Started { id: 1 }, t0);
        // 每拍 200 字节 = 1000 B/s
        let mut now = t0;
        let mut bytes = 0;
        for _ in 0..30 {
            now += tick;
            bytes += 200;
            t.apply(
                &Event::Progress {
                    id: 1,
                    downloaded: bytes,
                    total: Some(100_000),
                },
                now,
            );
        }
        let speed_at = |later: Duration| t.jobs()[0].speed(now + later);
        assert_eq!(speed_at(Duration::ZERO), 1000);
        // 停 1 秒：5 秒窗口里只有 4 秒在传
        assert!((speed_at(Duration::from_secs(1)) as i64 - 800).abs() < 30);
        assert!((speed_at(Duration::from_millis(2500)) as i64 - 500).abs() < 30);
        assert_eq!(speed_at(WINDOW), 0);
        assert_eq!(speed_at(Duration::from_secs(60)), 0);
        assert_eq!(t.jobs()[0].transferred, 6000);
    }

    #[test]
    fn first_tick_already_reports_speed() {
        // 全新下载：起跑 200ms 后的第一拍就给出速度
        let mut t = Tracker::new(&[job("http://h/a")], |_| 0);
        t.register(1, 0);
        let t0 = Instant::now();
        t.apply(&Event::Started { id: 1 }, t0);
        let tick = Duration::from_millis(200);
        t.apply(
            &Event::Progress {
                id: 1,
                downloaded: 1000,
                total: Some(100_000),
            },
            t0 + tick,
        );
        assert_eq!(t.jobs()[0].speed(t0 + tick), 5000);
        // 续传：已有的 50000 字节不算进速度
        let mut t = Tracker::new(&[job("http://h/a")], |_| 50_000);
        t.register(1, 0);
        t.apply(&Event::Started { id: 1 }, t0);
        t.apply(
            &Event::Progress {
                id: 1,
                downloaded: 50_200,
                total: Some(100_000),
            },
            t0 + tick,
        );
        assert_eq!(t.jobs()[0].speed(t0 + tick), 1000);
    }

    #[test]
    fn existing_dest_counts_as_no_transfer() {
        let dest = std::env::temp_dir().join(format!("dk-state-{}.bin", std::process::id()));
        std::fs::write(&dest, b"already here").unwrap();
        let mut t = Tracker::new(&[job(dest.to_str().unwrap())], |_| 0);
        let t0 = Instant::now();
        t.register(1, 0);
        t.apply(&Event::Started { id: 1 }, t0);
        t.apply(
            &Event::Done {
                id: 1,
                dest: dest.clone(),
                size: 11,
                resumed: false,
            },
            t0 + Duration::from_millis(5),
        );
        let done = &t.jobs()[0];
        assert_eq!(
            (done.status, done.downloaded, done.transferred),
            (Status::Done, 11, 0)
        );
        assert_eq!(done.avg_speed(), Some(0));
        std::fs::remove_file(dest).unwrap();
    }

    #[test]
    fn transferred_counts_only_this_run() {
        // 续传现场：.part 里已有 50000 字节
        let mut t = Tracker::new(&[job("http://h/a")], |_| 50_000);
        t.register(1, 0);
        let t0 = Instant::now();
        t.apply(&Event::Started { id: 1 }, t0);
        // 第一拍进度就已含此前下好的 50000 字节
        t.apply(
            &Event::Progress {
                id: 1,
                downloaded: 50_200,
                total: Some(100_000),
            },
            t0,
        );
        t.apply(
            &Event::Progress {
                id: 1,
                downloaded: 50_400,
                total: Some(100_000),
            },
            t0,
        );
        // If-Range 被拒从头重下：字节数回退，已传的照算
        t.apply(
            &Event::Progress {
                id: 1,
                downloaded: 100,
                total: Some(100_000),
            },
            t0,
        );
        t.apply(
            &Event::Done {
                id: 1,
                dest: Path::new("x").into(),
                size: 100_000,
                resumed: true,
            },
            t0,
        );
        assert_eq!(t.jobs()[0].transferred, 200 + 200 + 100_000);
        assert_eq!(t.jobs()[0].status, Status::Done);
    }

    #[test]
    fn exit_codes_follow_aria2() {
        assert_eq!(exit_code_of("HTTP 404 Not Found"), 3);
        assert_eq!(exit_code_of("HTTP 403 Forbidden"), 3);
        assert_eq!(exit_code_of("HTTP 429 Too Many Requests"), 6);
        assert_eq!(exit_code_of("HTTP 503 Service Unavailable"), 6);
        assert_eq!(exit_code_of("sha256 校验不匹配：内容与声明不符"), 32);
        assert_eq!(exit_code_of("网络错误: connection refused"), 6);
        assert_eq!(exit_code_of("读超时（30 秒无数据），连接已断开待续传"), 6);
        assert_eq!(exit_code_of("创建目标目录失败: x"), 1);
    }

    #[test]
    fn tracker_settles_and_picks_exit_code() {
        let mut t = Tracker::new(
            &[job("http://h/a"), job("http://h/b"), job("http://h/c")],
            |_| 0,
        );
        assert!(!t.all_settled());
        for (id, _) in [(1, 0), (2, 1), (3, 2)] {
            t.register(id, id as usize - 1);
        }
        let now = Instant::now();
        assert_eq!(
            t.apply(&Event::Started { id: 1 }, now),
            Some(Change::Started(0))
        );
        assert_eq!(
            t.apply(
                &Event::Done {
                    id: 1,
                    dest: Path::new("a").into(),
                    size: 10,
                    resumed: false
                },
                now
            ),
            Some(Change::Done(0))
        );
        assert_eq!(
            t.apply(
                &Event::Failed {
                    id: 2,
                    error: "HTTP 404 Not Found".into(),
                    retryable: false
                },
                now
            ),
            Some(Change::Failed(1))
        );
        assert!(!t.all_settled());
        t.settle(now);
        assert!(t.all_settled());
        assert_eq!(t.jobs()[2].status, Status::Incomplete);
        assert!(t.any_incomplete());
        // 失败优先于未完成
        assert_eq!(t.exit_code(), 3);
    }
}
