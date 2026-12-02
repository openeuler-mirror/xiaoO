# tests/ — 全仓库唯一测试根目录

功能源码文件不再承载测试代码，全部测试收归本目录，按 unit / system 两类分目录存放。

## 目录结构

| 目录 | 内容 | 接入方式 |
|---|---|---|
| `unit/` | 单元测试，按 crate 镜像 src 结构 | 源文件尾部一行 `#[cfg(test)] #[path = "…"] mod …;` 声明 |
| `system/` | 系统测试（Cargo 集成测试） | crate 内 `[[test]]` 显式 `path` 指向包外路径 |
| 根下辅助文件 | 跨二进制共享的测试基建（如 `loopback_env.rs` / `trace_env.rs`） | tests 文件内嵌套 `#[path] mod` 引入 |

`plugins/` 目录（含 `plugins/tests/`）不参与本约定，维持原位不动。

## 命名规则

单元测试文件一律命名为 `<被测文件名>_test.rs`：

| 源文件（被测） | 测试文件 |
|---|---|
| `<pkg>/src/a/b/foo.rs` | `tests/unit/<pkg>/a/b/foo_test.rs` |
| `<pkg>/src/a/b/foo/mod.rs` | `tests/unit/<pkg>/a/b/foo_test.rs`（与 `foo/` 子目录测试平级共存） |
| `<pkg>/src/lib.rs` / `main.rs` | `tests/unit/<pkg>/lib_test.rs` / `main_test.rs` |
| `<pkg>/src/a/b/foo/tests.rs`（存量拆分文件） | 移动 + 重命名为 `tests/unit/<pkg>/a/b/foo_test.rs` |
| 拆分产生的主题测试 | `<模块>_<主题>_test.rs` |

系统测试：`tests/system/<pkg>/<场景>_test.rs`。

脚本类文件（`.py` / `.sh`，如 mock server、测试辅助脚本）一律命名为
`*_test.py` / `*_test.sh`。`.rs` 辅助文件（不含 `#[test]` 的桩、fixture 构造等）
保留原名，不受 `_test.rs` 规则约束。例外（如统一测试入口 `run.sh`）登记门禁白名单。

## 源文件中的最小残留

功能文件尾部仅保留一行模块声明（测试模块须位于被测模块内才能访问私有项）：

```rust
// crates/core/src/agent_loop.rs 文件尾
#[cfg(test)]
#[path = "../../../tests/unit/core/agent_loop_test.rs"]
mod basics_test;
```

- 迁出文件中 `use super::*` 语义不变（模块树位置未动，仅文件挪位），私有项访问保留；
- 每个源文件至多一个此类声明（杜绝多测试模块回潮，由门禁强制）；
- 多测试模块的源文件须先按职责拆分功能代码，测试跟随被测代码走。

## 系统测试接线

```toml
# crates/mcp/Cargo.toml
[[test]]
name = "mcp_streamable_http"
path = "../../tests/system/mcp/streamable_http_test.rs"
```

`cargo test --workspace` 自动发现；fixture（如 mock server 脚本）放
`tests/system/<pkg>/fixtures/`，脚本类 fixture 命名 `*_test.py` / `*_test.sh`。

## 回环 HTTP 与代理环境

环境设置 `HTTP(S)_PROXY` 且 `NO_PROXY` 未覆盖回环地址时，reqwest 会把发往
`127.0.0.1` 测试桩的请求交给环境代理，桩收不到请求。含客户端回环 HTTP 的
测试二进制必须接线 `tests/loopback_env.rs`：它在测试二进制进入 `main` 之前
把回环地址合并进 `NO_PROXY`（保留既有条目；仅 Linux 生效），对任意启动方式
（`cargo test` / `tests/run.sh` / CI）一律生效：

```rust
// 在该二进制任一已编译入链的 tests 文件头部（相对路径按文件深度调整）：
#[path = "../../loopback_env.rs"]
mod loopback_env;
```

当前已接线：`llm-client`（unit）、`xiaoo-endside`（unit）、
`xiaoo-serverside`（unit）、`mcp_streamable_http`、`serverside_http2_serving`、
`acp_stdio`。往这些二进制新增用例零成本自动覆盖；新增含客户端回环 HTTP 的
测试二进制须补一行接线，评审时把关。接线哨兵测试在
`tests/unit/llm-client/http_test.rs`。

## trace 捕获与 callsite Interest 竞态

tracing 每个宏调用点的 `Interest` 缓存在进程内首次执行时计算，且按"首次执行
所在线程"当时的 dispatcher 取值：发生在无 `set_default` guard 的线程上时落到
全局默认 `NoSubscriber` → 缓存 `never` → 此后该事件在所有线程被静默丢弃，
直到下一次 `set_default` 全量重建。默认 worker 数为 CPU 核数的并行下，某并行
用例恰好在 trace 断言用例的捕获窗口内首次触发同一调用点，trace 断言即概率性
失败（业务结果正常、捕获缺事件；高核数机器概率更高）。

含"`set_default`/`with_default` 安装订阅者并断言捕获内容"用例的测试二进制
必须接线 `tests/trace_env.rs`：它在进入 `main` 之前安装一个全接纳、零输出的
全局兜底 sink，使任何线程的首次注册恒为 `always`（`set_default` 的线程局部
捕获优先级不变；仅 Linux 生效），对任意启动方式一律生效：

```rust
// 在该二进制任一已编译入链的 tests 文件头部（相对路径按文件深度调整）：
#[path = "../../trace_env.rs"]
mod trace_env;
```

当前已接线：`llm-client`（unit）、`xiaoo-endside`（unit，`with_default`
捕获断言）。往已接线二进制新增 trace 断言用例零成本自动覆盖；新增含 trace
断言的测试二进制须补一行接线，评审时把关。回归哨兵测试在
`tests/unit/llm-client/error_boundary_test.rs`
（`trace_capture_survives_guardless_first_use_during_capture_window`，把线上
竞态固化为确定性序列，接线被误删时必失败）。

## 运行方式

```bash
bash tests/run.sh                 # 全量（= cargo test --workspace）
bash tests/run.sh -p xiaoo-core   # 参数原样透传给 cargo test，聚焦单 crate
cargo test --workspace -- --list  # 仅列出全部测试（基线核对用）
```

## 门禁

- `scripts/check-tests-hygiene.sh`：测试卫生门禁——src 中禁止 `#[test]`、
  至多一行 `#[cfg(test)] #[path]` 声明（目标须位于仓库根 tests/ 且文件存在；
  seam 与多声明白名单除外）、`tests/` 下含 `#[test]` 的 `.rs` 必须以 `_test.rs`
  命名、`.py`/`.sh` 脚本必须以 `_test.py`/`_test.sh` 命名（白名单除外）。
  扫描范围由 workspace members 动态推导，`plugins/` 天然排除。
- 已接入 `scripts/ci.sh`（统一 CI 入口），与门面纪律门禁一并执行；ci.sh 只含
  静态门禁、不涉及编译，全量测试执行统一走 `bash tests/run.sh`。
