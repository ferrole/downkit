//! 集成测试：本地 mock HTTP 服务器钉死下载状态机的关键分叉
//! （fresh / 续传 206 / If-Range 被拒回 200 / sha 不匹配 / 取消 / 已存在）。
//!
//! mock 服务器手搓 HTTP/1.1（std TcpListener，一线程一连接，Connection:
//! close）——只为测试引入 web 框架不值；Range/If-Range 的行为按 RFC 7233
//! 最小子集实现，恰好覆盖引擎消费的语义面。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use downkit::{Engine, EngineBuilder, Event, Job};

/// 测试体：100KB 确定性字节（0..251 循环，避免全 0 让截断错位难暴露）。
fn body() -> Vec<u8> {
    (0..100_000u32).map(|i| (i % 251) as u8).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// 一次请求的语义面：引擎消费的所有头 + 服务器要吐的状态。
struct Req {
    range: Option<String>,
    if_range: Option<String>,
    /// 原始头行（原样记录，测自定义头/UA/Referer 的到达与覆盖语义）。
    raw: Vec<String>,
}

struct Resp {
    status: u16,
    etag: Option<String>,
    body_bytes: Vec<u8>,
    /// >0 时每写这么多字节睡一下（拖慢传输，测取消）。
    trickle: Option<(usize, u64)>,
}

impl Resp {
    fn full(etag: &str) -> Self {
        Self {
            status: 200,
            etag: Some(etag.into()),
            body_bytes: body(),
            trickle: None,
        }
    }
    fn partial(etag: &str, offset: usize) -> Self {
        Self {
            status: 206,
            etag: Some(etag.into()),
            body_bytes: body()[offset..].to_vec(),
            trickle: None,
        }
    }
}

/// 起一个 mock 服务器：handler 按请求语义给响应；每个请求的语义面记录进
/// `log`（测试断言引擎发了什么）。返回地址。线程随进程退出，不回收。
fn spawn_server(
    log: Arc<Mutex<Vec<Req>>>,
    handler: impl Fn(&Req) -> Resp + Send + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = Arc::clone(&log);
            let handler = &handler;
            // 一线程一连接（Connection: close），顺序处理足矣
            handle(stream, &log, handler);
        }
    });
    format!("http://{addr}/file.bin")
}

fn handle(mut stream: TcpStream, log: &Mutex<Vec<Req>>, handler: &impl Fn(&Req) -> Resp) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut range = None;
    let mut if_range = None;
    let mut raw = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        raw.push(h.to_string());
        // hyper 发出的头名一律小写（HeaderName 规范化），大小写不敏感解析
        let lower = h.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("range:") {
            range = Some(v.trim().to_string());
        }
        if let Some(v) = lower.strip_prefix("if-range:") {
            if_range = Some(v.trim().to_string());
        }
    }
    let req = Req {
        range,
        if_range,
        raw,
    };
    let resp = handler(&req);
    log.lock().unwrap().push(req);

    let stream = &mut stream;
    let status_text = match resp.status {
        200 => "OK",
        206 => "Partial Content",
        _ => "Unknown",
    };
    let mut head = format!(
        "HTTP/1.1 {} {status_text}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.body_bytes.len()
    );
    if let Some(etag) = &resp.etag {
        head.push_str(&format!("ETag: {etag}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    let (chunk, delay_ms) = resp.trickle.unwrap_or((usize::MAX, 0));
    for piece in resp.body_bytes.chunks(chunk.max(1)) {
        stream.write_all(piece).unwrap();
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
    }
}

fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("downkit-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 拉取事件直到等下一个匹配谓词的事件（超时 10 秒即失败——测试环境本地
/// 传输是毫秒级，卡住=状态机出 bug，不该干等）。
fn wait_event(rx: &std::sync::mpsc::Receiver<Event>, f: impl Fn(&Event) -> bool) -> Event {
    let deadline = Duration::from_secs(10);
    loop {
        match rx.recv_timeout(deadline) {
            Ok(ev) => {
                if f(&ev) {
                    return ev;
                }
            }
            Err(RecvTimeoutError::Timeout) => panic!("10 秒内未等到目标事件"),
            Err(RecvTimeoutError::Disconnected) => panic!("事件通道已关闭"),
        }
    }
}

fn engine_with_events() -> (Engine, std::sync::mpsc::Receiver<Event>) {
    let engine = EngineBuilder::new().build();
    let rx = engine.take_events().unwrap();
    (engine, rx)
}

#[test]
fn fresh_download_with_sha() {
    let dir = tmp_dir("fresh");
    let log = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_server(log, |req| {
        assert!(req.range.is_none(), "首次下载不应带 Range");
        Resp::full("\"v1\"")
    });
    let dest = dir.join("file.bin");
    let (engine, rx) = engine_with_events();
    engine.enqueue(Job {
        url,
        dest: dest.clone(),
        sha256: Some(sha256_hex(&body())),
        headers: Vec::new(),
    });
    let ev = wait_event(&rx, |ev| matches!(ev, Event::Done { .. }));
    let Event::Done { size, resumed, .. } = ev else {
        unreachable!()
    };
    assert_eq!(size, body().len() as u64);
    assert!(!resumed);
    assert_eq!(std::fs::read(&dest).unwrap(), body());
    // .part 与控制文件都已清场（ctrl 是 "file.bin.ctrl.json"——part 的
    // with_extension 会替换掉 .part 后缀）
    assert!(!dest.with_extension("bin.part").exists());
    assert!(!PathBuf::from(format!("{}.ctrl.json", dest.display())).exists());
    engine.shutdown();
}

#[test]
fn resume_from_existing_part() {
    let dir = tmp_dir("resume");
    let log = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_server(Arc::clone(&log), |req| {
        let offset = req
            .range
            .as_deref()
            .and_then(|r| r.strip_prefix("bytes="))
            .and_then(|r| r.split('-').next())
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let etag_ok = req.if_range.as_deref() == Some("\"v1\"");
        if req.range.is_some() && etag_ok {
            Resp::partial("\"v1\"", offset)
        } else {
            Resp::full("\"v1\"")
        }
    });
    let dest = dir.join("file.bin");
    // 预置半截 .part + 控制文件（模拟上次中断的现场）
    let half = &body()[..50_000];
    std::fs::write(format!("{}.part", dest.display()), half).unwrap();
    std::fs::write(
        format!("{}.ctrl.json", dest.display()),
        format!(
            r#"{{"url":"{url}","etag":"\"v1\"","total":{}}}"#,
            body().len()
        ),
    )
    .unwrap();

    let (engine, rx) = engine_with_events();
    engine.enqueue(Job {
        url,
        dest: dest.clone(),
        sha256: Some(sha256_hex(&body())),
        headers: Vec::new(),
    });
    let Event::Done { resumed, size, .. } = wait_event(&rx, |ev| matches!(ev, Event::Done { .. }))
    else {
        unreachable!()
    };
    assert!(resumed, "应走续传路径");
    assert_eq!(size, body().len() as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), body());
    // 服务器确实收到过一次 Range + If-Range 请求
    let reqs = log.lock().unwrap();
    assert!(
        reqs.iter()
            .any(|r| r.range.is_some() && r.if_range.as_deref() == Some("\"v1\""))
    );
    engine.shutdown();
}

/// If-Range 被拒（服务器内容变过，etag 不匹配）→ 必须回 200 全量，
/// 引擎丢弃旧 .part 重下，最终文件正确——防「新尾拼旧头」损坏的核心用例。
#[test]
fn etag_change_discards_part() {
    let dir = tmp_dir("etag");
    let log = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_server(Arc::clone(&log), |_req| Resp::full("\"v2\""));
    let dest = dir.join("file.bin");
    // 旧内容（v1）的半截现场，服务器已经是 v2
    std::fs::write(format!("{}.part", dest.display()), &body()[..50_000]).unwrap();
    std::fs::write(
        format!("{}.ctrl.json", dest.display()),
        format!(
            r#"{{"url":"{url}","etag":"\"v1\"","total":{}}}"#,
            body().len()
        ),
    )
    .unwrap();

    let (engine, rx) = engine_with_events();
    engine.enqueue(Job {
        url,
        dest: dest.clone(),
        sha256: Some(sha256_hex(&body())),
        headers: Vec::new(),
    });
    let Event::Done { resumed, .. } = wait_event(&rx, |ev| matches!(ev, Event::Done { .. })) else {
        unreachable!()
    };
    assert!(!resumed, "If-Range 被拒必须全量重下");
    assert_eq!(std::fs::read(&dest).unwrap(), body());
    engine.shutdown();
}

#[test]
fn sha_mismatch_is_permanent() {
    let dir = tmp_dir("sha");
    let log = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_server(log, |_| Resp::full("\"v1\""));
    let dest = dir.join("file.bin");
    let wrong_sha = sha256_hex(&[0u8; 32]);
    let (engine, rx) = engine_with_events();
    engine.enqueue(Job {
        url,
        dest: dest.clone(),
        sha256: Some(wrong_sha),
        headers: Vec::new(),
    });
    let Event::Failed {
        retryable, error, ..
    } = wait_event(&rx, |ev| matches!(ev, Event::Failed { .. }))
    else {
        unreachable!()
    };
    assert!(!retryable, "sha 不匹配是永久错误");
    assert!(error.contains("sha256"));
    assert!(!dest.exists(), "失败应清场（不留验不过的 .part）");
    engine.shutdown();
}

/// 慢速流式传输中途取消：.part 保留（可续传现场），收到 Canceled。
#[test]
fn cancel_midway_keeps_part() {
    let dir = tmp_dir("cancel");
    let log = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_server(log, |_| Resp {
        status: 200,
        etag: Some("\"v1\"".into()),
        body_bytes: body(),
        trickle: Some((1_000, 10)), // 1KB/10ms ≈ 100KB 用 1 秒，足够中途取消
    });
    let dest = dir.join("file.bin");
    let (engine, rx) = engine_with_events();
    let id = engine.enqueue(Job {
        url,
        dest: dest.clone(),
        sha256: None,
        headers: Vec::new(),
    });
    // 等第一批进度再取消（传输确实开始了）
    wait_event(&rx, |ev| matches!(ev, Event::Progress { .. }));
    assert!(engine.cancel(id));
    let Event::Canceled { .. } = wait_event(&rx, |ev| matches!(ev, Event::Canceled { .. })) else {
        unreachable!()
    };
    assert!(dest.with_extension("bin.part").exists(), "取消应保留 .part");
    engine.shutdown();
}

/// dest 已存在且校验通过 = 之前完成过，零网络请求直接 Done。
#[test]
fn existing_complete_dest_skips_network() {
    let dir = tmp_dir("exists");
    let log = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_server(log, |_| panic!("不应发起任何请求"));
    let dest = dir.join("file.bin");
    std::fs::write(&dest, body()).unwrap();
    let (engine, rx) = engine_with_events();
    engine.enqueue(Job {
        url,
        dest: dest.clone(),
        sha256: Some(sha256_hex(&body())),
        headers: Vec::new(),
    });
    let Event::Done { size, .. } = wait_event(&rx, |ev| matches!(ev, Event::Done { .. })) else {
        unreachable!()
    };
    assert_eq!(size, body().len() as u64);
    engine.shutdown();
}

/// 任务级自定义头（Referer/Cookie 等）真实到达服务器；引擎级 default 头
/// 被任务级同名键覆盖（覆盖语义靠断言 Referer 出现的值验证）。
#[test]
fn job_headers_and_default_override() {
    let dir = tmp_dir("headers");
    let log = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_server(log.clone(), |_| Resp::full("\"v1\""));
    let dest = dir.join("file.bin");
    let engine = EngineBuilder::new()
        .default_header("user-agent", "downkit-default-ua")
        .default_header("referer", "https://engine-default.example/")
        .build();
    let rx = engine.take_events().unwrap();
    engine.enqueue(Job {
        url,
        dest: dest.clone(),
        sha256: None,
        headers: vec![
            ("referer".into(), "https://job-level.example/page".into()),
            ("cookie".into(), "session=abc123".into()),
        ],
    });
    wait_event(&rx, |ev| matches!(ev, Event::Done { .. }));

    let reqs = log.lock().unwrap();
    let first = &reqs[0];
    let header = |name: &str| {
        first
            .raw
            .iter()
            .find(|l| l.to_ascii_lowercase().starts_with(&format!("{name}:")))
            .map(|l| l.split_once(':').unwrap().1.trim().to_string())
    };
    // 任务级 Referer 覆盖引擎级默认值
    assert_eq!(
        header("referer").as_deref(),
        Some("https://job-level.example/page")
    );
    // Cookie 原样到达（BIOS 站会话校验场景）
    assert_eq!(header("cookie").as_deref(), Some("session=abc123"));
    // 未被覆盖的引擎级 UA 仍在
    assert_eq!(header("user-agent").as_deref(), Some("downkit-default-ua"));
    engine.shutdown();
}
