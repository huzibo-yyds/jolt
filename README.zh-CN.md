<div align="center">

# ⚡️ jolt

**适用于 macOS 和 Linux 的终端电池与能耗监控工具。**

[![Release](https://img.shields.io/github/v/release/huzibo-yyds/jolt?style=flat-square&label=stable)](https://github.com/huzibo-yyds/jolt/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/huzibo-yyds/jolt/ci.yml?style=flat-square&label=ci)](https://github.com/huzibo-yyds/jolt/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)

[English](README.md) | **简体中文**

[功能特性](#功能特性) • [安装方式](#安装方式) • [使用说明](#使用说明) • [参与贡献](#参与贡献)

</div>

<p align="center">
  <img src="docs/demo.gif" alt="jolt 演示" width="1000">
</p>

## 关于

`jolt` 帮助笔记本用户直观定位究竟是什么在消耗电量。它在简洁且支持自定义主题的终端界面（TUI）中，实时展示整机与分项功耗、进程能耗排行以及电池健康状态。

> **Fork 说明（macOS 27 与 Apple Silicon M5+ 兼容与增强）：**
> 本仓库基于 [`jordond/jolt`](https://github.com/jordond/jolt) 分支维护，重点针对新版 macOS（macOS 27+）与新一代 Apple Silicon 芯片（Apple M5+）进行了兼容修复与低开销优化：
> - **macOS 27+ 免 `sudo` 读取 CPU / GPU / SoC 功耗**：通过 `IOReport` 读取 `AppleCLPC` 聚合能耗计数器（配合 `PMP` 功耗直方图与 SMC DRAM 回退，并过滤冻结的 `Energy Model` 补发尖峰；CLPC report ID 适配自 [`vladkens/macmon`](https://github.com/vladkens/macmon)，MIT 协议）。
> - **macOS 27+ 电池容量与能量修复**：当顶层字段缺失时，自动解析嵌套的 `BatteryData`（`AppleRawMaxCapacity`、`AppleRawCurrentCapacity`、`DesignCapacity`、`FullChargeCapacity`、`RemainingCapacity`），修复原先出现约 `1 Wh` 异常读数的问题。
> - **macOS 27+ 电池温度回退**：当 `AppleSmartBattery` 缺少顶层 `Temperature` 字段时，自动回退读取 AppleSMC 电池温度传感器（`TB0T` / `TB1T` / `TB2T`）。
> - **Apple M5+ 核心拓扑识别**：读取 `hw.perflevel*.name`（`Super`、`Performance`、`Efficiency`），准确展示如 `4S+6E` 等核心拓扑，不再误报为 `4P+6E`。
> - **进程累计 CPU 时间与守护进程同步修复**：修正 `sysinfo::Process::accumulated_cpu_time()` 毫秒转秒的单位换算（解决累计 CPU 时间虚高 1000 倍的问题）；补全守护进程快照中的 `power_mode` 与 `energy_wh` 同步；在合并进程组模式下按 `K` 会正确向组内所有进程发送终止信号。
> - **更低的后台资源占用**：移除守护进程与 TUI 中的 50ms / 10ms 忙轮询唤醒；用原生进程内 IOKit / `plist` 调用替代周期性 `ioreg` / `pmset` / `PlistBuddy` 子进程开销；精简 `sysinfo` 进程采集字段；在关闭历史记录且无前台订阅者时让守护进程自动进入空闲待机。
> - **活动监视器风格内存压力与界面优化**：按 macOS 活动监视器口径计算已用内存，并直接依据内核 `kern.memorystatus_vm_pressure_level` 将 `Mem` 渲染为绿 / 黄 / 红压力状态（附带压力百分比）；通过 `libquarantine` 将 macOS `.xpc` 辅助服务（如 `WebKit.WebContent`、`MTLCompilerService`）归属到对应的宿主应用；按 CPU 核心数自适应调整负载（Load）告警阈值；优化紧凑时长显示、数值列右对齐与电池面板布局。

## 功能特性

- **电池状态** — 电量百分比、预计剩余时间、电池健康度、循环次数与电池温度
- **功耗监控** — 整机实时功耗与 CPU / GPU 分项功耗拆解
- **进程能耗追踪** — 按能耗影响（Impact）排序并用颜色标注严重程度，支持识别 macOS XPC 宿主应用
- **系统与内存压力** — 实时 CPU、Load、运行时间及与活动监视器一致的绿/黄/红内存压力指示
- **历史曲线图** — 实时追踪电量、功耗与温度随时间的变化趋势
- **多套主题** — 内置 10+ 配色主题，支持明暗外观自动检测
- **后台守护进程** — 即使未打开 TUI 也可持续采集历史能耗数据
- **进程管理** — 直接在终端界面中结束异常高耗电进程（支持整个合并进程组）

## 安装方式

### 一键安装（macOS & Linux）

```shell
curl -fsSL https://raw.githubusercontent.com/huzibo-yyds/jolt/main/install.sh | bash
```

### 下载预编译二进制包

前往 [GitHub Releases](https://github.com/huzibo-yyds/jolt/releases/latest) 下载适用于 macOS（Apple Silicon / Intel）或 Linux（x86_64 / aarch64）的最新预编译版本。

### Cargo（从 Git 安装）

```shell
cargo install --git https://github.com/huzibo-yyds/jolt jolt-tui
```

### Nix

直接运行：

```shell
nix run github:huzibo-yyds/jolt
```

安装到当前 profile：

```shell
nix profile install github:huzibo-yyds/jolt
```

### 从源码编译

```shell
git clone https://github.com/huzibo-yyds/jolt.git
cd jolt
cargo build --release
./target/release/jolt
```

更多编译细节请参见 [从源码构建](#从源码构建)。

## 使用说明

直接运行即可启动 `jolt` 终端界面：

```shell
jolt
```

查看全部命令行子命令与参数：

```shell
A beautiful battery and energy monitor for your terminal

Usage: jolt [OPTIONS] [COMMAND]

Commands:
  ui       Launch the terminal UI (default)
  pipe     Output metrics as JSON for scripting
  debug    Print system and battery debug info
  config   Manage configuration
  theme    Manage themes
  daemon   Control the background daemon
  history  View and export historical data
  logs     View daemon logs
  help     Print this message or the help of the given subcommand(s)

Options:
      --log-level <LOG_LEVEL>  Set log level (error, warn, info, debug, trace)
  -h, --help                   Print help
  -V, --version                Print version
```

常用子命令速览：
- `jolt ui`：启动终端交互界面（默认命令）
- `jolt pipe`：以 JSON 格式输出实时指标，便于脚本集成
- `jolt debug`：打印系统、传感器与电池调试信息
- `jolt config` / `jolt theme`：管理配置与配色主题
- `jolt daemon`：控制后台数据采集守护进程
- `jolt history` / `jolt logs`：查看/导出历史数据与守护进程日志

### 快捷键

| 按键 | 功能 |
| --- | --- |
| `j` / `k` | 向上 / 向下移动选中项 |
| `Enter` | 展开 / 折叠合并后的进程组 |
| `K` | 结束选中的进程（或合并进程组） |
| `g` | 切换底部图表（电量 / 功耗） |
| `t` | 打开主题选择器 |
| `s` | 打开设置面板 |
| `h` | 查看历史记录 |
| `?` | 显示帮助 |
| `q` | 退出 |

### 后台守护进程（Daemon）

`jolt` 内置后台守护进程，用于在后台持续采集历史能耗数据：

```shell
# 启动守护进程
jolt daemon start

# 查看运行状态
jolt daemon status

# 停止守护进程
jolt daemon stop
```

## 平台支持

| 平台 | 电池信息 | 功耗指标 | 说明 |
| --- | --- | --- | --- |
| macOS (Apple Silicon) | ✅ | ✅ | 完整支持（含 macOS 27+ 与 M5+） |
| macOS (Intel) | ✅ | ❌ | 仅支持电池信息 |
| Linux | ✅ | ✅ | 需要 RAPL 读取权限 |

Linux 功耗指标权限配置请参考 [Linux 配置指南](docs/linux-setup.md)。

## 从源码构建

### 环境要求

需要先安装 Rust 工具链，详见 [Rust 官方安装文档](https://rust-lang.org/learn/get-started/)。

### 编译运行

```shell
git clone https://github.com/huzibo-yyds/jolt.git
cd jolt

# Debug 构建
cargo build
./target/debug/jolt

# Release 构建（开启优化）
cargo build --release
./target/release/jolt
```

## 参与贡献

欢迎提交 Issue 或 Pull Request！详情请参阅 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 开源协议

MIT 协议 — 详见 [LICENSE](LICENSE)。

---

<div align="center">

**[发布版本](https://github.com/huzibo-yyds/jolt/releases)** • **[反馈问题](https://github.com/huzibo-yyds/jolt/issues)** • **[上游项目](https://github.com/jordond/jolt)**

</div>

---

<sub>本项目在构建与维护过程中借助了 AI 工具辅助开发。</sub>
