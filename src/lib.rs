//! downkit —— 策略无关的 HTTP 大文件下载队列。
//!
//! 对齐 aria2 的状态机（断点续传 / 队列并发 / 退避重试 / 校验），
//! 不抄它的传输策略（分段多连接）与接口（RPC）：
//!
//! - 断点续传 = `<dest>.part` 临时文件 + `<dest>.part.ctrl.json` 控制文件。
//!   续传偏移**永远取 .part 的真实文件长度**（单连接顺序追加写，文件长度即
//!   进度，不信任控制文件里的数字），控制文件只负责跨重启保存 `etag`/`total`
//!   这两个续传校验器。
//! - 恢复请求必带 `Range` + `If-Range: <etag>`：服务器内容变过会回 200 全量，
//!   引擎据此丢弃旧 .part 重下——杜绝「新文件尾拼旧文件头」的静默损坏。
//!   没有 etag 的服务器不支持续传（无从验证内容未变，宁重下不损坏）。
//! - 多文件并行（默认并发 3）、单文件单连接：目标场景是几十 MB 级核心/BIOS
//!   包，分段多连接收益小且易触发源站限流（libretro buildbot 对 Cloudflare
//!   限连敏感，实测必须间隔请求）。
//! - 失败按指数退避自动重试；重试耗尽后按 retryable / permanent 两级上抛
//!   （[`Event::Failed`]）——retryable = 网络/服务端问题，调用者稍后重新
//!   enqueue 同一 `{url, dest}` 可从 .part 接着传。
//! - 完成后原子 rename `.part` → dest：dest 所在目录里永远只有完整文件。
//!
//! 跨重启续传：任务随引擎死亡，但 `.part` + 控制文件持久存在；应用重启后对
//! 同一个 `{url, dest}` 重新 [`Engine::enqueue`] 即自动接续。
//!
//! 策略边界：本 crate **信任调用者给的 URL 与路径**——URL 白名单、磁盘配额、
//! 路径沙箱是上层策略层的职责，这里不设防。
//!
//! 引擎生命周期：[`Engine`] 设计为随进程存活（worker 是分离线程），克隆
//! 无害，[`Engine::shutdown`] 显式停机（排空队列后退出，中断中的任务保留
//! .part 供下次续传）。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(crate) mod download;

/// 一个下载任务：url → dest 的可靠传输，可选 sha256 终检。
#[derive(Debug, Clone, Default)]
pub struct Job {
    pub url: String,
    /// 最终落盘路径。所在目录必须已存在或可创建；同目录的 `.part` 临时
    /// 文件会在下载期间出现，完成后原子 rename 成本文件。
    pub dest: PathBuf,
    /// 期望 sha256（64 位 hex，大小写不限）。完成后强校验，不匹配 =
    /// 永久失败并清掉 .part（重下也一样错，失败得干脆）。
    pub sha256: Option<String>,
    /// 附加请求头（如 `Referer`、`Cookie`——不少 ROM/BIOS 站校验来源；
    /// 覆盖引擎级 default_header 的同名键）。故意不提供自动 Cookie jar：
    /// 有状态的 cookie 存储会跨任务串话（插件 A 的会话漏给插件 B），
    /// 静态头由调用者显式给出，边界清晰。
    pub headers: Vec<(String, String)>,
}

/// 任务 id（引擎内单调递增；重启后从 1 重新编号——跨重启续传靠
/// `{url, dest}` 对齐，不靠 id）。
pub type JobId = u64;

/// 事件流：单消费者（上层是唯一订阅者），按任务顺序回投。
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Started {
        id: JobId,
    },
    /// 周期性进度（约 200ms 一拍）。`downloaded` 是 .part 当前真实长度。
    Progress {
        id: JobId,
        downloaded: u64,
        total: Option<u64>,
    },
    Done {
        id: JobId,
        dest: PathBuf,
        size: u64,
        /// 本次完成是否借助了续传（完成时 .part 里已有前缀字节）。
        resumed: bool,
    },
    Failed {
        id: JobId,
        error: String,
        /// true = 网络/服务端问题，重新 enqueue 可续传重试；
        /// false = 校验不匹配/URL 4xx 等，重下也一样错。
        retryable: bool,
    },
    /// 调用者取消或引擎 shutdown 中断。.part + 控制文件保留，随时续传。
    Canceled {
        id: JobId,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub concurrency: usize,
    pub max_retries: u32,
    pub backoff_base: Duration,
    pub progress_interval: Duration,
    /// 同一主机两次请求发起的最小间隔（0 = 不节流）。装一套核心 = 十几个
    /// 文件全打同一域名（buildbot），并发 worker 加上重试很容易凑出连续
    /// 快速请求——节流是比退避更上游的反限流手段。
    pub per_host_interval: Duration,
    /// 引擎级默认请求头（每个任务先挂这批，再被 Job.headers 同名覆盖）。
    pub default_headers: Vec<(String, String)>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // 3 路并行足够把"装一套核心 = 十几个文件"的串行等待压掉，
            // 又不触发源站限流。单文件不分段，理由见 crate 文档。
            concurrency: 3,
            max_retries: 5,
            backoff_base: Duration::from_millis(500),
            progress_interval: Duration::from_millis(200),
            per_host_interval: Duration::ZERO,
            default_headers: Vec::new(),
        }
    }
}

pub(crate) struct Inner {
    cfg: Config,
    client: reqwest::Client,
    /// 队列与取消旗标同一把锁：worker「弹出任务 + 登记取消旗标」和
    /// cancel()「查队列 / 置旗标」必须原子交错，否则存在 cancel 看不到
    /// 队列任务、worker 又覆盖旗标的窗口。
    queue: Mutex<Queue>,
    cv: Condvar,
    shutdown: AtomicBool,
    next_id: AtomicU64,
    /// 同主机节流：host → 该主机下一个允许发起请求的时刻。
    host_pacing: Mutex<HashMap<String, Instant>>,
    events_tx: Sender<Event>,
    events_rx: Mutex<Option<Receiver<Event>>>,
}

#[derive(Default)]
pub(crate) struct Queue {
    jobs: VecDeque<(JobId, Job)>,
    /// 运行中任务的取消旗标（worker 弹出时登记）。排队中的任务取消 =
    /// 直接出队，不占这里。
    cancel_flags: HashMap<JobId, Arc<AtomicBool>>,
}

impl Inner {
    fn emit(&self, ev: Event) {
        // 接收端被丢弃（宿主不订阅了）→ 事件无处投递，静默丢弃即可。
        let _ = self.events_tx.send(ev);
    }

    fn is_stopped(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }
}

/// 下载引擎。克隆廉价（Arc 共享），设计为随进程存活。
#[derive(Clone)]
pub struct Engine(Arc<Inner>);

/// 出站代理策略：未设置（reqwest 默认，读环境变量）/ 显式直连 / 指定代理。
#[derive(Debug, Clone, Default)]
enum ProxySetting {
    #[default]
    Unset,
    Direct,
    Url(String),
}

#[derive(Debug, Clone, Default)]
pub struct EngineBuilder {
    cfg: Config,
    user_agent: Option<String>,
    proxy: ProxySetting,
}

impl EngineBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// worker 线程数 = 同时下载的文件数（默认 3）。
    pub fn concurrency(mut self, n: usize) -> Self {
        self.cfg.concurrency = n.max(1);
        self
    }

    /// 单任务最大重试次数（默认 5，指数退避 0.5s 起、封顶 30s）。
    pub fn max_retries(mut self, n: u32) -> Self {
        self.cfg.max_retries = n;
        self
    }

    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = Some(ua.into());
        self
    }

    /// 同一主机两次请求的最小间隔（默认 0 = 不节流）。反限流的上游手段：
    /// 与其撞了 429 再退避，不如请求发起时就拉开间距。
    pub fn per_host_interval_ms(mut self, ms: u64) -> Self {
        self.cfg.per_host_interval = Duration::from_millis(ms);
        self
    }

    /// 引擎级默认请求头（如全站统一的 `Referer`）。任务级 `Job::headers`
    /// 同名键覆盖这里。
    pub fn default_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.cfg.default_headers.push((name.into(), value.into()));
        self
    }

    /// 显式出站代理（`http://host:port`）。回环地址（127.0.0.1/localhost/
    /// ::1）永远绕过代理：reqwest 的代理层不认 OS 排除列表，本地测试服务
    /// 器会被误送进代理（与同系列的 rhai-httpx 同款语义）。
    pub fn proxy_url(mut self, url: impl Into<String>) -> Self {
        self.proxy = ProxySetting::Url(url.into());
        self
    }

    /// 显式直连：忽略 `HTTP_PROXY` 等环境变量（与 [`Self::proxy_url`] 一道
    /// 构成确定性的出站策略——默认 `Unset` 仍会读环境变量，适合交给调用
    /// 方自由发挥；宿主设置页选了明确模式时应传明确策略）。
    pub fn direct(mut self) -> Self {
        self.proxy = ProxySetting::Direct;
        self
    }

    pub fn build(self) -> Engine {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .user_agent(
                self.user_agent
                    .unwrap_or_else(|| format!("downkit/{}", env!("CARGO_PKG_VERSION"))),
            );
        match &self.proxy {
            ProxySetting::Url(url) => {
                let proxy = reqwest::Proxy::all(url)
                    .expect("downkit: 代理 URL 无法解析")
                    .no_proxy(no_proxy_loopback());
                builder = builder.proxy(proxy);
            }
            ProxySetting::Direct => builder = builder.no_proxy(),
            ProxySetting::Unset => {}
        }
        let client = builder.build().expect("reqwest client 构建失败");
        let (events_tx, events_rx) = channel();
        let inner = Arc::new(Inner {
            cfg: self.cfg,
            client,
            queue: Mutex::new(Queue::default()),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            host_pacing: Mutex::new(HashMap::new()),
            events_tx,
            events_rx: Mutex::new(Some(events_rx)),
        });
        for worker_id in 0..inner.cfg.concurrency {
            let inner = Arc::clone(&inner);
            std::thread::Builder::new()
                .name(format!("downkit-worker-{worker_id}"))
                .spawn(move || worker_loop(inner))
                .expect("downkit worker 线程创建失败");
        }
        Engine(inner)
    }
}

/// 回环豁免清单（与同系列的 rhai-httpx 保持同一硬编码集合）。
fn no_proxy_loopback() -> Option<reqwest::NoProxy> {
    reqwest::NoProxy::from_string("127.0.0.1,localhost,::1,[::1]")
}

impl Engine {
    /// 入队一个任务，立即返回 id。同一 `{url, dest}` 重新 enqueue 会
    /// 检测残留 .part 自动续传（跨重启续传的入口）。
    pub fn enqueue(&self, job: Job) -> JobId {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        self.0.queue.lock().unwrap().jobs.push_back((id, job));
        self.0.cv.notify_one();
        id
    }

    /// 取消任务（排队中 = 直接出队；运行中 = 尽快中断，.part 保留）。
    /// 未知 id 返回 false。
    pub fn cancel(&self, id: JobId) -> bool {
        let mut q = self.0.queue.lock().unwrap();
        if let Some(pos) = q.jobs.iter().position(|(jid, _)| *jid == id) {
            q.jobs.remove(pos);
            drop(q);
            self.0.emit(Event::Canceled { id });
            return true;
        }
        if let Some(flag) = q.cancel_flags.get(&id) {
            flag.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// 取走事件接收端（只能取一次；不取则事件在通道里积压）。
    pub fn take_events(&self) -> Option<Receiver<Event>> {
        self.0.events_rx.lock().unwrap().take()
    }

    /// 排队中 + 运行中任务数。
    pub fn pending(&self) -> usize {
        let q = self.0.queue.lock().unwrap();
        q.jobs.len() + q.cancel_flags.len()
    }

    /// 停机：不再取新任务，运行中的任务尽快中断（保留 .part），队列
    /// 排空后 worker 退出。enqueue 之后调用不再有生产者消费它。
    pub fn shutdown(&self) {
        self.0.shutdown.store(true, Ordering::Relaxed);
        self.0.cv.notify_all();
    }
}

fn worker_loop(inner: Arc<Inner>) {
    // 每个 worker 一台 current-thread runtime：downkit 用 async reqwest
    // 纯粹是为了「每块读超时」——blocking 客户端没有 read timeout，服务器
    // 停发数据但连接未断时下载会永久挂死占住 worker。runtime 上只跑本
    // worker 的下载 future，块间做文件写/取消检查都在同一根线程，无并发
    // 调度，逻辑与同步版本等价。
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("downkit tokio runtime 构建失败");
    loop {
        let (id, job, cancel) = {
            let mut q = inner.queue.lock().unwrap();
            loop {
                if let Some((id, job)) = q.jobs.pop_front() {
                    // 登记取消旗标与出队同一临界区（见 Queue 注释）
                    let flag = Arc::new(AtomicBool::new(false));
                    q.cancel_flags.insert(id, Arc::clone(&flag));
                    break (id, job, flag);
                }
                if inner.is_stopped() {
                    return;
                }
                q = inner.cv.wait(q).unwrap();
            }
        };
        download::execute(&rt, &inner, id, job, &cancel);
        inner.queue.lock().unwrap().cancel_flags.remove(&id);
    }
}

/// 64 位 hex（大小写不限）→ 32 字节。返回 None = 形状不合法。
pub(crate) fn parse_sha256_hex(s: &str) -> Option<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let hex_val = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (hex_val(pair[0])? << 4) | hex_val(pair[1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_parse() {
        let s = "a".repeat(64);
        assert_eq!(parse_sha256_hex(&s), Some([0xaa; 32]));
        assert_eq!(parse_sha256_hex(&s.to_uppercase()), Some([0xaa; 32]));
        assert_eq!(parse_sha256_hex("zz64"), None);
        assert_eq!(parse_sha256_hex(&"a".repeat(63)), None);
    }
}
