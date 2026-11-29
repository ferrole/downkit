# downkit-cli

`dk` 命令行下载器：基于 [downkit](https://github.com/ferrole/downkit) 的可续传
HTTP 下载，控制台读数对齐 aria2。

```console
$ cargo install downkit-cli
$ dk https://example.com/core.zip https://example.com/bios.zip

11/29 22:15:04 [NOTICE] GID#cb9403 - Download has started.
 *** Download Progress Summary as of Sun Nov 29 22:15:05 2026 *** 
===============================================================================
[#cb9403 640KiB/6.0MiB(10%) DL:539KiB ETA:10s]
FILE: /home/me/core.zip
-------------------------------------------------------------------------------

[#cb9403 1.1MiB/6.0MiB(19%) DL:559KiB ETA:8s]        ← 每秒原地刷新

Download Results:
gid   |stat|avg speed  |path/URI
======+====+===========+=======================================================
cb9403|OK  |   665KiB/s|/home/me/core.zip

Status Legend:
(OK):download completed.
```

Ctrl-C 优雅停机并保留 `.part`，重跑同一条命令即续传；再按一次立即退出。

## 选项

选项名沿用 aria2 里语义相同的那些（`dk --help` 查看全部）：

| 选项 | 说明 |
| --- | --- |
| `-o, --out <FILE>`、`-d, --dir <DIR>` | 文件名（仅单个下载）、保存目录 |
| `-i, --input-file <FILE>` | 从文件读地址，每行一个；缩进的 `out=` `dir=` `header=` `sha256=` 行属于上一个地址；`-` 读标准输入 |
| `-j, --max-concurrent-downloads <N>` | 并行下载数（默认 3） |
| `-m, --max-tries <N>` | 重试次数，0 不限（默认 5） |
| `-U, --user-agent <UA>`、`--header <HEADER>` | User-Agent、附加请求头（可重复） |
| `--all-proxy <PROXY>`、`--direct` | 显式代理、忽略环境变量里的代理 |
| `--sha256 <HEX>` | 下载完成后校验 sha256（仅单个下载） |
| `--summary-interval <SEC>`、`--download-result <default\|hide>` | 摘要间隔，0 关闭（默认 60）；结束时是否打印结果表 |
| `-q, --quiet`、`--lang <LANG>` | 不输出任何内容；界面语言（`en`、`zh-CN`，默认取 `DK_LANG`，其次系统语言） |
| `-c, --continue` | dk 始终自动续传，保留它只为兼容 aria2 的习惯 |

## 退出码

沿用 aria2 的约定：

| 码 | 含义 |
| --- | --- |
| 0 | 全部完成 |
| 1 | 其他错误 |
| 2 | 用法错误 |
| 3 | 资源不存在或被拒（HTTP 4xx） |
| 6 | 网络或服务端问题，重试耗尽 |
| 7 | 有未完成的下载（Ctrl-C） |
| 32 | sha256 校验不匹配 |

## 与 aria2 的差别

- 单文件单连接，没有 `-x` / `-s`。
- stdout 不是终端时不画读数行，只输出日志、摘要和结果表，不带任何转义序列。
- 不印 `CN:n`；读数里的 `(+N)` 把排队中的任务也计入。

## 许可

MIT OR Apache-2.0，任选其一：
[LICENSE-MIT](https://github.com/ferrole/downkit/blob/master/LICENSE-MIT)、
[LICENSE-APACHE](https://github.com/ferrole/downkit/blob/master/LICENSE-APACHE)。
