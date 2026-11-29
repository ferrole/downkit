//! dk 端到端：起真实的 dk 子进程打本地 mock 服务器，钉住输出版式、退出码
//! 和落盘结果。
//!
//! mock 服务器手搓 HTTP/1.1（与库的集成测试同款做法），认 ETag 与
//! Range/If-Range——续传是 dk 的主线，得能测。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 路由：`路径 → (内容, 每块之间的停顿)`；`None` = 404。
type Route = Option<(Vec<u8>, Option<Duration>)>;

/// 一次请求里 dk 关心的头。
#[derive(Debug, Clone)]
struct Req {
    range: Option<String>,
    if_range: Option<String>,
    token: Option<String>,
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 起服务器，返回 `(base_url, 请求日志)`。线程随进程退出，不回收。
fn spawn_server(routes: Vec<(&'static str, Route)>) -> (String, Arc<Mutex<Vec<Req>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let routes = Arc::new(routes);
    let logger = Arc::clone(&log);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (log, routes) = (Arc::clone(&logger), Arc::clone(&routes));
            std::thread::spawn(move || serve(stream, &log, &routes));
        }
    });
    (base, log)
}

fn serve(mut stream: TcpStream, log: &Mutex<Vec<Req>>, routes: &[(&str, Route)]) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let (mut range, mut if_range, mut token) = (None, None, None);
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim_end().is_empty() {
            break;
        }
        let header = header.to_ascii_lowercase();
        for (name, slot) in [
            ("range:", &mut range),
            ("if-range:", &mut if_range),
            ("x-token:", &mut token),
        ] {
            if let Some(value) = header.strip_prefix(name) {
                *slot = Some(value.trim().to_string());
            }
        }
    }
    log.lock().unwrap().push(Req {
        range: range.clone(),
        if_range: if_range.clone(),
        token,
    });
    let Some((bytes, pause)) = routes
        .iter()
        .find(|(p, _)| *p == path)
        .and_then(|(_, r)| r.as_ref())
    else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    // If-Range 指向别的版本就忽略 Range，回全量。
    let offset = match &range {
        Some(r) if if_range.as_deref() == Some(ETAG) => r
            .strip_prefix("bytes=")
            .and_then(|s| s.strip_suffix('-'))
            .and_then(|s| s.parse().ok()),
        _ => None,
    };
    let mut head = format!(
        "HTTP/1.1 {}\r\nETag: {ETAG}\r\nConnection: close\r\n",
        if offset.is_some() {
            "206 Partial Content"
        } else {
            "200 OK"
        }
    );
    if let Some(n) = offset {
        head.push_str(&format!(
            "Content-Range: bytes {n}-{}/{}\r\n",
            bytes.len() - 1,
            bytes.len()
        ));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\n\r\n",
        bytes.len() - offset.unwrap_or(0)
    ));
    let _ = stream.write_all(head.as_bytes());
    for piece in bytes[offset.unwrap_or(0)..].chunks(64 * 1024) {
        // 对端提前关了连接（dk 被打断）就到此为止
        if stream.write_all(piece).is_err() {
            return;
        }
        if let Some(pause) = pause {
            std::thread::sleep(*pause);
        }
    }
}

const ETAG: &str = "\"v1\"";

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dk-cli-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 跑一次 dk：固定英文、不出摘要，stdout/stderr 全收回来。
fn dk(args: &[&str]) -> Output {
    dk_command(args).output().unwrap()
}

fn dk_command(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dk"));
    cmd.args(["--lang", "en"]).args(args).env("NO_COLOR", "1");
    cmd
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn single_download_prints_aria2_style_results() {
    let dir = tmp_dir("single");
    let payload = body(1, 300 * 1024);
    let (base, _) = spawn_server(vec![("/ok.bin", Some((payload.clone(), None)))]);
    let out = dk(&[
        "--summary-interval",
        "0",
        "-d",
        dir.to_str().unwrap(),
        &format!("{base}/ok.bin"),
    ]);
    assert_eq!(code(&out), 0);
    assert_eq!(std::fs::read(dir.join("ok.bin")).unwrap(), payload);
    let out = stdout(&out);
    assert!(
        out.contains("[NOTICE] GID#") && out.contains("- Download has started."),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "Download complete: {}",
            dir.join("ok.bin").display()
        )),
        "{out}"
    );
    assert!(
        out.contains("\nDownload Results:\ngid   |stat|avg speed  |path/URI\n======+====+"),
        "{out}"
    );
    assert!(out.contains("|OK  |"), "{out}");
    assert!(
        out.ends_with("Status Legend:\n(OK):download completed.\n"),
        "{out}"
    );
    // 不是终端：没有原地刷新的读数，也没有任何转义序列
    assert!(!out.contains('\r') && !out.contains('\x1b'), "{out}");
}

#[test]
fn multiple_downloads_each_get_a_row() {
    let dir = tmp_dir("multi");
    let payload = body(2, 200 * 1024);
    let (base, _) = spawn_server(vec![
        ("/a.bin", Some((payload.clone(), None))),
        ("/b.bin", Some((payload.clone(), None))),
        ("/c.bin", Some((payload.clone(), None))),
    ]);
    let out = dk(&[
        "--summary-interval",
        "0",
        "-d",
        dir.to_str().unwrap(),
        "-j",
        "2",
        &format!("{base}/a.bin"),
        &format!("{base}/b.bin"),
        &format!("{base}/c.bin"),
    ]);
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    for name in ["a.bin", "b.bin", "c.bin"] {
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), payload);
    }
    assert_eq!(stdout(&out).matches("|OK  |").count(), 3);
}

#[test]
fn http_404_is_err_and_exits_3() {
    let dir = tmp_dir("404");
    let (base, _) = spawn_server(vec![]);
    let out = dk(&["-d", dir.to_str().unwrap(), &format!("{base}/missing.bin")]);
    assert_eq!(code(&out), 3);
    assert!(stdout(&out).contains("[ERROR] GID#"), "{}", stdout(&out));
    assert!(!dir.join("missing.bin").exists());
}

#[test]
fn checksum_mismatch_exits_32() {
    let dir = tmp_dir("sha");
    let (base, _) = spawn_server(vec![("/a.bin", Some((body(3, 64 * 1024), None)))]);
    let out = dk(&[
        "-d",
        dir.to_str().unwrap(),
        "-o",
        "x.bin",
        "--sha256",
        &"0".repeat(64),
        &format!("{base}/a.bin"),
    ]);
    assert_eq!(code(&out), 32);
    // 校验失败要清场，不留一个永远验不过的文件
    assert!(!dir.join("x.bin").exists());
}

#[test]
fn resumes_from_a_part_left_by_an_interrupted_run() {
    let dir = tmp_dir("resume");
    let payload = body(4, 400 * 1024);
    let (base, log) = spawn_server(vec![("/a.bin", Some((payload.clone(), None)))]);
    // 上次中断的现场：半截 .part + 控制文件（库 README 写明的断点续传语义）
    std::fs::write(dir.join("a.bin.part"), &payload[..150 * 1024]).unwrap();
    std::fs::write(
        dir.join("a.bin.ctrl.json"),
        format!(
            r#"{{"url":"{base}/a.bin","etag":"\"v1\"","total":{}}}"#,
            payload.len()
        ),
    )
    .unwrap();
    let out = dk(&["-d", dir.to_str().unwrap(), &format!("{base}/a.bin")]);
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), payload);
    let reqs = log.lock().unwrap();
    let resumed = reqs.iter().any(|r| {
        r.range == Some(format!("bytes={}-", 150 * 1024)) && r.if_range.as_deref() == Some(ETAG)
    });
    assert!(resumed, "{reqs:?}");
    // 续传现场清掉
    assert!(!dir.join("a.bin.part").exists() && !dir.join("a.bin.ctrl.json").exists());
}

#[test]
fn already_complete_download_makes_no_request() {
    let dir = tmp_dir("exists");
    let (base, log) = spawn_server(vec![]);
    std::fs::write(dir.join("have.bin"), b"already here").unwrap();
    let out = dk(&["-d", dir.to_str().unwrap(), &format!("{base}/have.bin")]);
    assert_eq!(code(&out), 0);
    // 没走网络：平均速度是 0，不是「文件大小除以零点几毫秒」
    assert!(
        stdout(&out).contains("|OK  |       0B/s|"),
        "{}",
        stdout(&out)
    );
    assert!(log.lock().unwrap().is_empty(), "目标已存在不应发请求");
}

#[cfg(unix)]
#[test]
fn ctrl_c_keeps_the_part_and_a_rerun_resumes() {
    let dir = tmp_dir("ctrlc");
    let payload = body(5, 1_400 * 1024);
    // 每块 64KiB 停 60ms：全程约 1.3 秒，够在半路打断
    let (base, log) = spawn_server(vec![(
        "/slow.bin",
        Some((payload.clone(), Some(Duration::from_millis(60)))),
    )]);
    let args = [
        "--summary-interval",
        "0",
        "-d",
        dir.to_str().unwrap(),
        &format!("{base}/slow.bin"),
    ];
    let child = dk_command(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let part = dir.join("slow.bin.part");
    let deadline = Instant::now() + Duration::from_secs(10);
    while part_len(&part) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // 控制文件落盘后再打断，续传校验器（ETag）才齐
    while !dir.join("slow.bin.ctrl.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let before = part_len(&part);
    assert!(before > 0, "下载迟迟没有开始");
    // SAFETY: kill 对一个我们自己起、且尚未 wait 回收的 pid 发标准信号。
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let out = child.wait_with_output().unwrap();
    assert_eq!(code(&out), 7);
    let out = stdout(&out);
    assert!(out.contains("Shutdown sequence commencing"), "{out}");
    assert!(
        out.contains("|INPR|") && out.contains("dk will resume download"),
        "{out}"
    );
    assert!(
        part_len(&part) >= before && !dir.join("slow.bin").exists(),
        "中断应保留 .part"
    );

    // 重跑同一条命令：从 .part 接着传
    let out = dk(&args);
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    assert_eq!(std::fs::read(dir.join("slow.bin")).unwrap(), payload);
    assert!(
        log.lock().unwrap().iter().any(|r| r.range.is_some()),
        "第二次运行应带 Range 续传"
    );
}

#[cfg(unix)]
fn part_len(part: &Path) -> u64 {
    std::fs::metadata(part).map(|m| m.len()).unwrap_or(0)
}

#[test]
fn input_file_carries_per_download_options() {
    let dir = tmp_dir("input");
    let payload = body(6, 100 * 1024);
    let (base, log) = spawn_server(vec![
        ("/a.bin", Some((payload.clone(), None))),
        ("/b.bin", Some((payload.clone(), None))),
    ]);
    let list = dir.join("list.txt");
    std::fs::write(
        &list,
        format!(
            "# cores\n{base}/a.bin\n  out=renamed.zip\n  header=X-Token: abc\n\n{base}/b.bin\n  dir={}/nested\n  sha256={}\n",
            dir.display(),
            sha256_hex(&payload)
        ),
    )
    .unwrap();
    // 显式给 -d：没有 -d 时落盘路径相对于子进程的工作目录（也就是本包的目录）。
    let out = dk(&["-d", dir.to_str().unwrap(), "-i", list.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    assert_eq!(std::fs::read(dir.join("renamed.zip")).unwrap(), payload);
    assert_eq!(
        std::fs::read(dir.join("nested").join("b.bin")).unwrap(),
        payload
    );
    let reqs = log.lock().unwrap();
    assert!(
        reqs.iter().any(|r| r.token.as_deref() == Some("abc")),
        "{reqs:?}"
    );
}

#[test]
fn input_file_reads_stdin_and_rejects_unknown_option() {
    let dir = tmp_dir("stdin");
    let payload = body(7, 32 * 1024);
    let (base, _) = spawn_server(vec![("/a.bin", Some((payload.clone(), None)))]);
    let mut child = dk_command(&["-d", dir.to_str().unwrap(), "-i", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{base}/a.bin\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), payload);

    let list = dir.join("list.txt");
    std::fs::write(&list, format!("{base}/a.bin\n  split=8\n")).unwrap();
    let out = dk(&["-i", list.to_str().unwrap()]);
    assert_eq!(code(&out), 2);
    let err = text(&out.stderr);
    assert!(err.contains("list.txt:2") && err.contains("split"), "{err}");
}

#[test]
fn usage_errors_exit_2() {
    for (args, needle) in [
        (vec![], "no URL given"),
        (
            vec!["-o", "x", "http://h/a", "http://h/b"],
            "--out can only be used",
        ),
        (vec!["ftp://h/a"], "not an http(s) URL"),
        (vec!["http://h/a", "http://h/a"], "same file"),
        (vec!["-j", "0", "http://h/a"], "error:"),
        (
            vec!["--all-proxy", "socks4://h:1", "http://h/a"],
            "--all-proxy",
        ),
        (vec!["-U", "a\nb", "http://h/a"], "--user-agent"),
        (vec!["--header", "nope", "http://h/a"], "NAME: VALUE"),
    ] {
        let out = dk(&args);
        assert_eq!(code(&out), 2, "{args:?}");
        assert!(text(&out.stderr).contains(needle), "{args:?}");
    }
}

#[test]
fn quiet_prints_nothing_but_keeps_exit_codes() {
    let dir = tmp_dir("quiet");
    let (base, _) = spawn_server(vec![("/a.bin", Some((body(8, 32 * 1024), None)))]);
    for (path, want) in [("/a.bin", 0), ("/missing.bin", 3)] {
        let out = dk(&["-q", "-d", dir.to_str().unwrap(), &format!("{base}{path}")]);
        assert_eq!(code(&out), want);
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    }
}

#[test]
fn lang_switches_console_text() {
    let dir = tmp_dir("lang");
    let (base, _) = spawn_server(vec![("/a.bin", Some((body(9, 16 * 1024), None)))]);
    let run = |lang: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_dk"))
            .args([
                "--lang",
                lang,
                "--summary-interval",
                "0",
                "-d",
                dir.to_str().unwrap(),
                "-o",
                &format!("{lang}.bin"),
                &format!("{base}/a.bin"),
            ])
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        (code(&out), stdout(&out))
    };
    let (code_zh, zh) = run("zh-CN");
    assert_eq!(code_zh, 0);
    assert!(
        zh.contains("下载完成：") && zh.contains("下载结果：") && zh.contains("(OK):下载完成。"),
        "{zh}"
    );
    // --lang 优先于机器上的语言环境
    let (code_en, en) = run("en");
    assert_eq!(code_en, 0);
    assert!(
        en.contains("Download Results:") && !en.contains("下载结果"),
        "{en}"
    );
}

#[test]
fn summary_block_reaches_redirected_output() {
    let dir = tmp_dir("summary");
    // 每块停 10ms：全程约半秒，第一拍摘要落下时任务还在跑
    let (base, _) = spawn_server(vec![(
        "/slow.bin",
        Some((body(10, 3 * 1024 * 1024), Some(Duration::from_millis(10)))),
    )]);
    let out = dk(&[
        "--summary-interval",
        "1",
        "-d",
        dir.to_str().unwrap(),
        &format!("{base}/slow.bin"),
    ]);
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    let out = stdout(&out);
    assert!(
        out.contains(" *** Download Progress Summary as of "),
        "{out}"
    );
    assert!(
        out.contains(&format!("\nFILE: {}\n", dir.join("slow.bin").display())),
        "{out}"
    );
}
