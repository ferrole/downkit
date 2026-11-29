# downkit

策略无关的 HTTP 大文件下载队列：断点续传（`Range` + `If-Range`）、多文件
并行、指数退避重试、sha256 终检、进度事件。aria2 的状态机、不带它的分段
传输与 RPC——目标场景是几十 MB 级模拟器核心/BIOS 包（单文件单连接，
多文件并行，不触发源站限流）。

## 用法

```toml
[dependencies]
downkit = "0.1"
```

```rust
let engine = downkit::EngineBuilder::new()
    .concurrency(3)               // 同时下载的文件数
    .user_agent("myapp/1.0")      // 全引擎 UA
    .proxy_url("http://127.0.0.1:7890") // 显式代理（回环自动豁免）；不设则读 HTTP_PROXY 等环境变量
    .per_host_interval_ms(500)    // 同主机请求最小间隔（反限流上游手段）
    .default_header("referer", "https://example.com/") // 引擎级默认头
    .build();
let rx = engine.take_events().unwrap(); // 单消费者事件流

let expected_hex = "…".to_string(); // 64 位 sha256，大小写不限
let id = engine.enqueue(downkit::Job {
    url: "https://example.com/core.zip".into(),
    dest: "/cache/core.zip".into(),
    sha256: Some(expected_hex),   // 可选，完成后强校验
    headers: vec![                // 任务级头（同名覆盖引擎级）
        ("referer".into(), "https://example.com/page".into()),
        ("cookie".into(), "session=…".into()),
    ],
});

for ev in rx {
    match ev {
        downkit::Event::Progress { downloaded, total, .. } => { /* 进度条 */ }
        downkit::Event::Done { dest, size, resumed, .. } => { /* 落位完成 */ }
        downkit::Event::Failed { retryable, .. } => { /* retryable=true 可重新 enqueue 续传 */ }
        downkit::Event::Canceled { .. } | downkit::Event::Started { .. } => {}
    }
}
```

## 断点续传语义

- 现场 = `<dest>.part` + `<dest>.part.ctrl.json`（实际文件名形如
  `core.zip.part` / `core.zip.ctrl.json`），都在 dest 同目录，完成后清场。
- 续传偏移取 `.part` 真实长度（顺序追加写，文件长度即进度）；控制文件只
  存跨重启要用的 `etag`/`total`。
- 恢复请求带 `Range: bytes=N-` + `If-Range: <etag>`：服务器回 206 接着传，
  回 200（内容变过）则丢弃旧 `.part` 全量重下——绝不拼接错位内容。
- 无 ETag 的服务器不支持续传（无从验证内容未变，宁重下不损坏）。
- 跨重启续传：对同一 `{url, dest}` 重新 `enqueue` 即自动接续。

## 边界

本 crate **信任调用者**给的 URL 与路径：URL 白名单、磁盘配额、路径沙箱
是上层策略层的职责。每块网络读有 30s 空转超时，僵死
连接转 retryable 错误断开重续，不会永久占住 worker。

## 反爬 / 代理

- **指数退避重试**：429/503 时优先尊重 `Retry-After`（封顶 300s），否则
  0.5s→30s 指数退避。
- **同主机节流**：`per_host_interval_ms` 从请求发起侧拉开同域名间距，
  比撞了限流再退避更上游。
- **代理**：`proxy_url` 显式配置（宿主读系统代理后经它传入）；回环地址
  永远绕过代理。不设时代理跟随环境变量（reqwest 默认读 `HTTP_PROXY` 等）；
  `.direct()` 是显式直连，忽略环境变量。
- **请求头**：引擎级 `default_header` + 任务级 `Job::headers`（同名键
  大小写不敏感覆盖）。UA / Referer / Cookie 都是普通请求头，不做自动
  Cookie jar（跨任务串话）。

## 最低 Rust 版本

`rust-version = "1.98"`。

## 许可

MIT OR Apache-2.0，任选其一：[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)。
