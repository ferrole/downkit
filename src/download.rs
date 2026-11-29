//! 单任务下载状态机：续传判定 → Range/If-Range 请求 → 流式落盘 → 校验 → 原子落位。
//!
//! 关键决策（为什么这样做才不损坏数据）：
//! - 续传偏移取 .part 真实文件长度，不信控制文件数字——顺序追加写下两者
//!   理论上一致，但崩溃时机可能落在「文件已写、控制未刷」之间，文件长度
//!   永远是更保守的真值。
//! - 续传必须持有上次响应的 ETag：请求带 `Range: bytes=N-` + `If-Range`。
//!   服务器回 206 = 内容没变，接着追加；回 200 = 内容变过（或弱校验器），
//!   旧 .part 全部作废重下。这是 HTTP 规范里唯一能保证续传不拼出错位文件
//!   的方式，aria2 同款语义。
//! - 错误分 Retryable / Permanent：4xx（除 408/429）与 sha256 不匹配是
//!   永久性的（重试无意义），5xx/网络错误/读超时可重试（指数退避）。

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Event, Inner, Job, JobId, parse_sha256_hex};

/// 单次网络操作（连接触发/头部/每块数据）的空转上限。超过即视为连接
/// 僵死，转成 Retryable 断开续传——服务器停发但 TCP 未断是真实场景
/// （移动网络切换、CDN 抖动），不设防会永久占住一个 worker。
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// 控制文件：跨重启保存续传校验器。偏移不存这里（见模块注释）。
#[derive(Debug, Serialize, Deserialize)]
struct Control {
    url: String,
    etag: Option<String>,
    total: Option<u64>,
}

enum AttemptError {
    /// 网络问题/服务端抖动：退避后重试，.part 保留接着传。`delay` =
    /// Retry-After 声明的等待时间（429/503 时服务器说的算，覆盖指数退避）。
    Retryable {
        msg: String,
        delay: Option<Duration>,
    },
    /// 重下也一样错：4xx、sha256 不匹配等。清掉 .part 止损。
    Permanent(String),
    /// 取消/shutdown：.part 保留，随时续传。
    Canceled,
}

fn retryable(msg: impl Into<String>) -> AttemptError {
    AttemptError::Retryable {
        msg: msg.into(),
        delay: None,
    }
}

pub(crate) fn execute(
    rt: &tokio::runtime::Runtime,
    inner: &Inner,
    id: JobId,
    job: Job,
    cancel: &AtomicBool,
) {
    inner.emit(Event::Started { id });

    // sha256 可选：None = 不校验；给了但形状不合法（64 位 hex）= 任务本身
    // 坏，直接永久失败（不给退避白烧）。
    let expect_sha = match job.sha256.as_deref() {
        None => None,
        Some(s) => match parse_sha256_hex(s) {
            Some(v) => Some(v),
            None => {
                return emit_failed(
                    inner,
                    id,
                    format!("sha256 形状不合法（需 64 位 hex）：{s:?}"),
                    false,
                );
            }
        },
    };

    // dest 已存在 = 之前完成过（完成只经原子 rename，dest 目录里只有完整
    // 文件）。有校验和就验一道，不匹配说明文件坏了，删掉重下。
    if job.dest.exists() {
        match (&expect_sha, sha256_of(&job.dest)) {
            (_, Some(actual)) if expect_sha.is_none_or(|e| e == actual) => {
                let size = fs::metadata(&job.dest).map(|m| m.len()).unwrap_or(0);
                inner.emit(Event::Done {
                    id,
                    dest: job.dest,
                    size,
                    resumed: false,
                });
                return;
            }
            _ => {
                let _ = fs::remove_file(&job.dest);
            }
        }
    }

    for attempt in 0..=inner.cfg.max_retries {
        if cancel.load(Ordering::Relaxed) || inner.is_stopped() {
            inner.emit(Event::Canceled { id });
            return;
        }
        match rt.block_on(attempt_once(inner, id, &job, expect_sha, cancel)) {
            Ok((size, resumed)) => {
                inner.emit(Event::Done {
                    id,
                    dest: job.dest,
                    size,
                    resumed,
                });
                return;
            }
            Err(AttemptError::Canceled) => {
                inner.emit(Event::Canceled { id });
                return;
            }
            Err(AttemptError::Permanent(error)) => {
                emit_failed(inner, id, error, false);
                return;
            }
            Err(AttemptError::Retryable { msg, delay }) => {
                if attempt == inner.cfg.max_retries {
                    emit_failed(inner, id, msg, true);
                    return;
                }
                // 等待时长：Retry-After 说了算（限流方自己给的节流参数，
                // 比指数退避聪明），没有才用指数退避 0.5s、1s、2s、4s…
                // 封顶 30s。Retry-After 封顶 300s——交互式应用不该无声
                // 卡住五分钟以上，超过就当次失败报给上层。
                let backoff = delay
                    .unwrap_or_else(|| {
                        inner
                            .cfg
                            .backoff_base
                            .saturating_mul(1u32 << attempt.min(6))
                            .min(Duration::from_secs(30))
                    })
                    .min(Duration::from_secs(300));
                std::thread::sleep(backoff);
            }
        }
    }
}

fn emit_failed(inner: &Inner, id: JobId, error: String, retryable: bool) {
    inner.emit(Event::Failed {
        id,
        error,
        retryable,
    });
}

fn part_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into());
    dest.with_file_name(format!("{name}.part"))
}

fn ctrl_path(dest: &Path) -> PathBuf {
    part_path(dest).with_extension("ctrl.json")
}

fn part_len(part: &Path) -> u64 {
    fs::metadata(part).map(|m| m.len()).unwrap_or(0)
}

fn sha256_of(path: &Path) -> Option<[u8; 32]> {
    let f = File::open(path).ok()?;
    let mut r = BufReader::new(f);
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finalize().into())
}

async fn attempt_once(
    inner: &Inner,
    id: JobId,
    job: &Job,
    expect_sha: Option<[u8; 32]>,
    cancel: &AtomicBool,
) -> Result<(u64, bool), AttemptError> {
    let part = part_path(&job.dest);
    let ctrl_file = ctrl_path(&job.dest);
    if let Some(parent) = job.dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AttemptError::Permanent(format!("创建目标目录失败: {e}")))?;
    }

    let ctrl: Option<Control> = fs::read(&ctrl_file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|c: &Control| c.url == job.url); // url 变了 = 上一次的校验器作废

    let mut offset = part_len(&part);
    // .part 长度已到 total = 上次就是完整下完但没来得及 rename（崩溃窗
    // 口），直接跳到校验落位，不发请求。
    if let Some(c) = &ctrl
        && offset > 0
        && c.total == Some(offset)
    {
        return finalize(&part, &job.dest, &ctrl_file, expect_sha, offset, true);
    }
    // 无 ETag 就无法验证内容未变——续传一律禁止，宁重下不损坏。
    let can_resume = offset > 0 && ctrl.as_ref().and_then(|c| c.etag.as_ref()).is_some();

    // 同主机节流：请求发起前占槽等待（见 Config::per_host_interval 注释）。
    host_pace(inner, &job.url).await;

    let mut req = inner.client.get(&job.url);
    // 头合并：引擎级 default 在前、任务级在后，同名键（不分大小写）
    // 由任务级替换而非追加——reqwest 的 header() 是多值追加，不先去重
    // 会发出两个 Referer/Cookie，服务器取第一个 = 引擎级赢了，语义反了。
    let mut merged: Vec<(String, String)> = Vec::new();
    for (k, v) in inner.cfg.default_headers.iter().chain(job.headers.iter()) {
        if let Some(slot) = merged.iter_mut().find(|(ek, _)| ek.eq_ignore_ascii_case(k)) {
            slot.1 = v.clone();
        } else {
            merged.push((k.clone(), v.clone()));
        }
    }
    for (k, v) in &merged {
        req = req.header(k, v);
    }
    if can_resume {
        let etag = ctrl.as_ref().unwrap().etag.clone().unwrap();
        req = req
            .header("Range", format!("bytes={offset}-"))
            .header("If-Range", etag);
    }

    let resp = tokio::time::timeout(READ_TIMEOUT, req.send())
        .await
        .map_err(|_| retryable("连接/响应头超时（30 秒）"))?
        .map_err(network_err)?;
    let status = resp.status();

    // 416 = Range 起点越过文件尾：本地 .part 与服务器内容错位。要先于
    // 通用 4xx 判定——它不是「重下也一样错」，而是「换一次内容对齐机会」。
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        return if offset == 0 {
            Err(AttemptError::Permanent(
                "HTTP 416 且无本地前缀：服务器拒绝空 Range".into(),
            ))
        } else {
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&ctrl_file);
            Err(retryable(
                "HTTP 416：本地 .part 与服务器内容错位，已清除重下",
            ))
        };
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
    {
        // 限流类响应尊重 Retry-After（秒数形态；HTTP-date 形态不解析，
        // 退回指数退避——为它引入日期解析依赖不值）。
        return Err(AttemptError::Retryable {
            msg: format!("HTTP {status}"),
            delay: retry_after(&resp),
        });
    }
    if !status.is_success() {
        return Err(AttemptError::Permanent(format!("HTTP {status}")));
    }

    // 200 且本想续传 = If-Range 被拒（内容变过/弱校验器）：旧 .part 作废。
    let resumed = can_resume && status == reqwest::StatusCode::PARTIAL_CONTENT;
    if can_resume && !resumed {
        offset = 0;
    }
    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_len = resp.content_length();
    let total = content_len.map(|rest| offset + rest);

    let mut file = if resumed {
        OpenOptions::new()
            .append(true)
            .open(&part)
            .map_err(|e| retryable(format!("打开 .part 失败: {e}")))?
    } else {
        File::create(&part).map_err(|e| retryable(format!("创建 .part 失败: {e}")))?
    };

    let mut resp = resp;
    let mut last_flush = Instant::now();
    loop {
        // 每块检查取消/shutdown：中断点即保留点（.part + 控制文件已刷盘）。
        if cancel.load(Ordering::Relaxed) || inner.is_stopped() {
            let _ = file.flush();
            persist_ctrl(&ctrl_file, job, etag.as_deref(), total);
            return Err(AttemptError::Canceled);
        }
        // 每块读超时：本 runtime 上只有这一个 future，超时即放弃连接
        // （Response drop = 连接关闭），下轮重试从 .part 接着传。
        let chunk = match tokio::time::timeout(READ_TIMEOUT, resp.chunk()).await {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => break, // 流结束
            Ok(Err(e)) => return Err(network_err(e)),
            Err(_elapsed) => {
                return Err(retryable(format!(
                    "读超时（{} 秒无数据），连接已断开待续传",
                    READ_TIMEOUT.as_secs()
                )));
            }
        };
        file.write_all(&chunk)
            .map_err(|e| retryable(format!("写 .part 失败: {e}")))?;
        if last_flush.elapsed() >= inner.cfg.progress_interval {
            let _ = file.flush();
            persist_ctrl(&ctrl_file, job, etag.as_deref(), total);
            // downloaded 语义统一为 .part 真实长度（flush 过，metadata 准）。
            inner.emit(Event::Progress {
                id,
                downloaded: part_len(&part),
                total,
            });
            last_flush = Instant::now();
        }
    }
    let _ = file.flush();
    drop(file);

    let size = part_len(&part);
    // 传输提前断走上面的 network_err → Retryable；这里拦截「连接优雅结束
    // 但长度不足」的半截流（内容长度声明了却没给够）。
    if let Some(t) = total
        && size != t
    {
        return Err(retryable(format!("传输不完整（{size}/{t} 字节）")));
    }
    finalize(&part, &job.dest, &ctrl_file, expect_sha, size, resumed)
}

/// 校验 sha256（如有）→ 原子 rename 落位 → 清控制文件。
fn finalize(
    part: &Path,
    dest: &Path,
    ctrl_file: &Path,
    expect_sha: Option<[u8; 32]>,
    size: u64,
    resumed: bool,
) -> Result<(u64, bool), AttemptError> {
    if let Some(expect) = expect_sha {
        match sha256_of(part) {
            Some(actual) if actual == expect => {}
            Some(_) => {
                // 不匹配清掉 .part + 控制文件：重下大概率一样错，失败得
                // 干脆，别留一个永远验不过的缓存。
                let _ = fs::remove_file(part);
                let _ = fs::remove_file(ctrl_file);
                return Err(AttemptError::Permanent(
                    "sha256 校验不匹配：内容与声明不符".into(),
                ));
            }
            None => {
                return Err(retryable("读取 .part 校验失败"));
            }
        }
    }
    // 同目录 rename 是原子的；Windows 上目标存在会失败，先清（finalize
    // 前提是 dest 不存在，这里只防并发竞争）。
    let _ = fs::remove_file(dest);
    fs::rename(part, dest).map_err(|e| retryable(format!("落位 rename 失败: {e}")))?;
    let _ = fs::remove_file(ctrl_file);
    Ok((size, resumed))
}

fn persist_ctrl(ctrl_file: &Path, job: &Job, etag: Option<&str>, total: Option<u64>) {
    let c = Control {
        url: job.url.clone(),
        etag: etag.map(str::to_string),
        total,
    };
    if let Ok(json) = serde_json::to_vec(&c) {
        let _ = fs::write(ctrl_file, json);
    }
}

/// 网络层错误一律可重试（连接重置/读超时/DNS 抖动…），.part 保留续传。
fn network_err(e: reqwest::Error) -> AttemptError {
    retryable(format!("网络错误: {e}"))
}

/// Retry-After 头解析（限流方自己给的节流参数）：只认整数秒；HTTP-date
/// 形态返回 None 退回指数退避。
fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    let v = resp.headers().get("retry-after")?.to_str().ok()?;
    v.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// 同主机节流：请求发起前占槽等待。间隔按「请求发起时刻」计——下一个
/// 请求的允许时刻 = 本次发起 + interval，与传输耗时无关（慢传输不会
/// 顺延后续请求的排队时钟，节流语义稳定）。
async fn host_pace(inner: &Inner, url: &str) {
    if inner.cfg.per_host_interval.is_zero() {
        return;
    }
    let Some(host) = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
    else {
        return;
    };
    let wait = {
        let mut m = inner.host_pacing.lock().unwrap();
        let now = Instant::now();
        let earliest = m.get(&host).copied().unwrap_or(now);
        let wait = earliest.saturating_duration_since(now);
        m.insert(host, now.max(earliest) + inner.cfg.per_host_interval);
        wait
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
}
