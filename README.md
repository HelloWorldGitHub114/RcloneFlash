<div align="center">

<img src="icons/128x128.png" alt="RcloneFlash Icon" width="84" height="84" />

# RcloneFlash

**免费开源 · 绿色免安装的加密网盘与多盘自动备份工具（Windows / Linux）**

[![Rust](https://img.shields.io/badge/Rust-1.80%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org/)
[![Tauri](https://img.shields.io/badge/Tauri-v2-24C8DB?style=flat-square&logo=tauri)](https://v2.tauri.app/)
[![Rclone](https://img.shields.io/badge/Core-Rclone_v1.67%2B-3B82F6?style=flat-square)](https://rclone.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux-6366F1?style=flat-square)](#从源码构建)
[![License](https://img.shields.io/badge/License-Apache--2.0-0F9F6E?style=flat-square)](LICENSE)

[项目官网（中文介绍与新手下载）](https://helloworldgithub114.github.io/RcloneFlash/) · [下载最新版 Release](https://github.com/HelloWorldGitHub114/RcloneFlash/releases/latest)

</div>

---

## 一句话看懂 RcloneFlash 是干嘛的

一个只有约 **4.9 MB**、绿色免安装的免费开源桌面工具，连接你自己已有的网盘（坚果云、123 云盘、OneDrive、Google Drive、NAS、OpenList 挂载盘或移动硬盘等）。**「自动同步」「多盘备份」与「加密存储」互不绑死，可以单独用，也可以自由组合**：

- **灵活同步与防丢**：支持按文件夹独立选择「单向备份 / 双向同步加副盘冷备 / 仅从云端拉取」，内置多层白名单与黑名单目录树勾选，改坏误删能从回收站一键找回旧版；
- **端到端本机加密与独立仓库**：开启加密后，电脑上照常明文打开编辑，上传前在本机把文件名和内容锁成密文；不想同步本地目录也能直接进「云盘 → 独立仓库」手动加密存取文件；
- **轻巧干净、支持 AI 接管**：绿色免安装不污染 C 盘，缩进托盘时直接销毁界面窗口释放网页渲染进程；同时内置轻量命令行（`RcloneFlash.exe cli`），支持脚本或本地 AI Agent 接管日常配置与排错。

> 直接去 [项目官网](https://helloworldgithub114.github.io/RcloneFlash/) 下载 **「完整版（Portable）」**，解压双击即可使用，或查看 [图文使用指南（含 5 大类网盘图鉴与 AI 接入教程）](https://helloworldgithub114.github.io/RcloneFlash/guide/)；下面是面向进阶用户与开发者的技术特性与安全细节。

---

## 为什么做 RcloneFlash？

很多开发者、个人用户都遇到过同样的尴尬：

- **直接用 `rclone` 命令行**：配置 `crypt` 加密层容易绕晕，明文凭据常驻系统盘 `rclone.conf`，缺少图形化防抖监听与同步日志，换电脑恢复还得翻命令文档；
- **Electron / 网页内核桌面客户端**：不少此类软件点关闭缩进托盘时仅隐藏窗口，渲染进程常驻后台占上百 MB 内存，缓存与日志也容易散落在系统盘；
- **网盘官方同步盘**：极少自带客户端零知识加密，云盘服务商和第三方能直接看到所有文件名与内容；想同时多盘冗余备份得装好几个客户端。

**RcloneFlash** 基于 **Tauri v2（Rust 后端 + 零框架原生 HTML/CSS/JS 前端）** 驱动标准 `rclone` 内核：本地目录照常明文读写，按需开启 `rclone crypt` 文件名、目录名与内容端到端加密后同步至多个网盘/移动硬盘，支持主盘双向同步、独立加密仓库与回收站原位还原。

---

## 与常见同步方案的对比

| 对比维度 | RcloneFlash | 直接写 `rclone` 脚本 | 传统网盘官方客户端 | 重型 Electron / WebGUI 桌面工具 |
| :--- | :--- | :--- | :--- | :--- |
| **端到端加密** | 原生集成 `rclone crypt`，文件名与内容全加密 | 需手动串联配置与掩码命令 | 多数仅传输加密，云端明文可见 | 视工具而定，不少仅作远程管理 |
| **本地编辑体验** | 本地目录保持普通明文，任意软件直接编辑 | 同左，但无可视化防抖反馈 | 本地明文，仅绑定单一平台 | 常需自行定时或手动点传输 |
| **多盘与同步方向** | 每个文件夹独立选择单向备份 / 双向主盘加副盘冷备 / 云端单向拉取 | 需自行维护多条命令与锁机制 | 不支持跨服务商多盘冗余 | 多数不支持跨盘编排与防抖联动 |
| **后台驻留开销** | 关窗缩进托盘时彻底销毁界面进程，仅留原生 Rust 守护进程 | 命令行无常驻调度需另挂后台 | 常驻多进程，内存普遍偏高 | 仅隐藏窗口进托盘时网页进程常驻内存 |
| **系统盘清洁度** | 全部配置、凭据与浏览器缓存收敛在同级 `rcloneflash-data/` | 默认写入 `%APPDATA%\rclone` | 写满 `AppData` 与注册表扩展 | 缓存普遍散落在用户目录 |
| **新手上手门槛** | 全中文整页指引 + 内置「指南」教程 + 连接测试 | 门槛高，需熟记参数与排错 | 简单但功能受限 | 功能偏专业运维，术语密集 |

---

## 核心特性与设计取舍

### 1. 极致轻量：单文件静态打包 + 关窗释放界面内存
- **零外挂运行库（Windows）**：Release 构建通过静态 MSVC 运行时（`staticVCRuntime`）与 `WebView2LoaderStatic` 静态链接，主程序仅单个约 **4.9 MB** 的 `RcloneFlash.exe`，无需附带 `WebView2Loader.dll` 或安装 VC++ 运行库。
- **按需长连接加速 + 精准单文件增量**：浏览云盘、新建目录、移入回收站、原位还原与彻底删除时按需唤醒纯内存 `rclone rcd` 复用长连接（空闲 2 分钟自动退出，Windows 下绑定 JobObject 防孤儿残留），单文件编辑改动直接走 `--files-from-raw --no-traverse` 精准增量上传，同时支持每目标独立并发参数与 429/503 限流退避。
- **真正释放 WebView2 进程**：开启「关闭窗口时缩进托盘挂后台」并点右上角关闭窗口时，后端会**直接销毁 Webview 窗口实例**，让所有 `msedgewebview2.exe` 子进程完全退出，内存中仅保留单个负责文件监听、定时调度与系统托盘的轻量 Rust 守护进程；从托盘或二次启动唤醒时再按需重建界面。
- **网页低内存模式开关**：在设置中提供「关闭 GPU 合成 + 启用 WebView2 低内存回收目标级别（`SetMemoryUsageTargetLevel`）」开关，内存吃紧设备可一键切换并重建窗口生效。

### 2. 真绿色便携：数据完全收敛在同级目录
- 默认在 `RcloneFlash.exe` 同级创建 `rcloneflash-data/` 目录存放全部内容（仅当程序放在只读安装目录如 `Program Files` 下无法写入时，才回退至系统用户配置目录）：
  - `config.vault`（Linux 下为 `config.json`）：软件设置与加密后的目标凭据；
  - `history.json`：最近同步记录与详细日志（条数可配）；
  - `bisync/`：主盘双向同步的快照账本与锁状态；
  - `webview2/`（或 `webview2-low/`）：完全隔离的界面运行时数据目录，不污染用户 `C:` 盘 `AppData`。
- 本机任意换盘符移动目录照常运行，删除目录即可彻底清理，不留任何隐蔽后台服务（仅开机自启开关按需读写当前用户 `Run` 注册表项，关闭开关即干净移除）；因 `config.vault` 绑定当前 Windows 账户 DPAPI 防跨机窃取，换新电脑或重装系统时，可在设置页导出独立口令加密的 `.rfcfg` 配置包跨机导入（支持逐个勾选目标与文件夹、就地重选本机路径与空目录保护），或凭「复制恢复指南」重建配置并一键还原云端数据。

### 3. 安全性核查：它到底有多安全？（诚实说明防护与边界）

安全设计不靠黑盒承诺，以下是 RcloneFlash **实际做了什么** 以及 **明确防不住什么** 的完整边界说明：

#### 软件为你做到的 4 层防护
1. **云端零明文（`rclone crypt`）**：开启加密后，同步命令固定注入标准文件名加密（`standard`）、目录名加密（`true`）与内容加密；网盘服务商即使发生脱库或人工审查，也只能看到加密后的随机目录结构与密文数据。
2. **本地凭据密文保存（Windows DPAPI）**：配置与密码经当前 Windows 登录账户的 `CryptProtectData` 加密存入 `config.vault`（[src/dpapi.rs](src/dpapi.rs)）。即使别人把整个目录从硬盘拷走或拿到另一台电脑上，也无法解出任何账号、S3 密钥或加密主密码。
3. **运行时零明文配置落盘与命令行隔离**：所有 `rclone` 调用均携带 `--config NUL`（或 `/dev/null`），存储凭据与加密主密码先经 `rclone obscure` 混淆后通过子进程环境变量传入（[src/rclone.rs](src/rclone.rs)）。硬盘上**从不生成明文 `rclone.conf`**，任务管理器/进程列表也看不到明文密码参数。
4. **严格 CSP 与独立恢复能力**：[tauri.conf.json](tauri.conf.json) 将网页策略锁定为 `'self'` 本地资源，且支持在设置里随时「复制恢复指南」，脱离本软件仍可用原生 `rclone` 独立恢复全部云端数据。

#### 诚实披露的 4 条安全边界
1. **本地同步文件夹是明文**：为了让你能像平时一样直接用 Word、VS Code 等软件打开文件编辑，本地同步目录保持正常明文；如需防物理丢失设备，建议配合系统 BitLocker 或全盘加密使用。
2. **不防同权限本机恶意软件**：Windows DPAPI 的设计目标是防跨机复制和离线窃取；如果恶意程序已经以当前登录用户的相同权限在你电脑上运行，它同样有权访问当前用户目录并调用系统 DPAPI。
3. **Linux 平台配置保护差异**：Linux / 类 Unix 平台当前将配置以 `0600` 文件权限存为 `config.json`（尚未接入系统密钥环），依赖系统账户隔离与磁盘加密保护。
4. **网络传输依赖底层协议与服务端 TLS**：WebDAV / S3 / SFTP 传输链路安全性由你所填服务端决定（请确保 WebDAV 与 S3 接入点使用 `https://`）；同时因为零云端备份密码，**忘记主密码且未保存恢复指南时，云端密文数据无法找回**。

### 4. 简单上手：内置大白话引导与全协议支持
- **整页导航**：主界面以「主页 / 云盘 / 设置 / 指南」整页切换呈现；添加或编辑文件夹、存储目标及配置迁移包均进入独立子页。
- **自动同步 + 独立加密仓库二合一**：
  - **自动同步（`sync/`）**：可分别添加笔记库、应用数据、共享素材等分散目录，支持按文件夹独立设置同步方向（单向上传、双向主盘加副盘冷备、仅从云端拉取）以及多层白名单/黑名单目录树浏览过滤，本地文件照常明文直改；
  - **独立仓库（`storage/`）**：无需绑定本地同步目录，在顶栏「云盘 → 独立仓库」即可像普通加密网盘一样拖拽或选择上传文件/文件夹、新建文件夹、按层懒加载浏览、勾选部分或整目录下载（支持绑定本机默认下载目录）及删除；各网盘仓库相互独立，互不同步；
  - **回收站（`history/`）**：在「云盘 → 回收站」中随时按时间浏览、下载、原位还原到网盘或手动彻底删除被覆盖与移除的旧文件。
- **内置指南与对照小窗**：待配置时主页自动弹出引导条，顶栏「指南」支持弹出独立的置顶对照小窗，按 5 大类网盘图鉴一步步对照填写。
- **内置命令行与 AI Agent 接入**：单文件直接支持 `RcloneFlash.exe cli` 子命令（状态查询、文件夹与多层黑白名单管理、目标测连、单向拉取与触发同步）。主程序在托盘运行时自动经本机回环令牌 IPC 实时联动界面刷新，未运行时独立执行后立即退出；严格脱敏，绝不输出明文凭据、不关闭加密、不执行云端删除。设置页支持一键复制 AI 接入指令。
- **全协议扩展与跨机迁移**：内置 WebDAV（含本机 OpenList / AList 快捷填入，方便接入百度/阿里/夸克网盘）、S3 兼容存储（阿里云 OSS / 腾讯云 COS / 华为云 OBS / 七牛云 / Cloudflare R2 / AWS S3 / MinIO 等）、SFTP 与本地/移动硬盘表单；支持通过 `rclone config providers` 加载数十种官方协议、调用 `rclone authorize` 浏览器一键完成 OAuth 授权、直接导入现有的 `rclone.conf`，并支持通过 **Argon2id + ChaCha20-Poly1305** 独立口令加密的 `.rfcfg` 配置包在 Windows / Linux 间选择性迁移加密密码、存储目标、同步文件夹与通用偏好。

### 5. 自动触发与灵活策略
- **三套触发协同**：
  - **实时变更防抖监听**（默认开启，等待 `20` 秒，支持 `3–600` 秒自定义）：倒计时结束后只同步发生改动的文件夹，**不依赖定时周期开关**；
  - **定时周期与到期补漏**（默认关闭，支持 `1–10080` 分钟）：用于双向主盘定期拉取远端新变动、关闭实时监听后按点备份、以及关机/断网错过周期后重开自动补齐；
  - **启动自动同步**（支持随 `--tray` 后台开机静默执行）。
- **每文件夹统一三向同步 + 每目标独立回收站**：
  - **单向备份（本地 → 云端）**：可备份到全部或指定多个目标；各目标独立控制「本地删除时同步移除云端」与「启用回收站（`history/`，支持按版本数与保留天数裁剪）」；
  - **双向同步（本地 ⇄ 云端）**：为该文件夹绑定唯一的双向主盘（`rclone bisync` 本地账本三方对账，冲突时较新保留原名、较旧附带 `conflict` 后缀并归档进回收站），同时支持勾选额外目标自动做单向冷备；
  - **仅从云端拉取（云端 → 本地）**：绑定唯一来源目标，不改动云端任何文件；默认安全只增改不删本地文件，也可按需勾选严格镜像。

---

## 两种发行包形态说明

发布时可按需要提供两种零安装绿色目录：

| 发行包版本 | 包含文件 | 特点与适用场景 |
| :--- | :--- | :--- |
| **完整版（Portable）** | `RcloneFlash.exe` + `rclone.exe` | 已打包 rclone 内核，解压双击即可使用，无需额外配置环境 |
| **纯净单文件版（Pure）** | 仅 `RcloneFlash.exe`（约 4.9 MB） | 仅含主程序，自动探测同目录或 `PATH` 中的 `rclone`，也可在设置中手动指定任意版本的 `rclone` 路径（建议 `v1.67+` 以完整支持双向同步） |

> 注：纯净版依赖用户自行准备 `rclone`（MIT 协议）二进制文件；若与 `rclone.exe` 一同打包分发，请一并遵守上游 `rclone` 的 MIT 许可证条款。

---

## 项目结构

```text
RcloneFlash/
├── src/
│   ├── main.rs            # 启动入口、CLI 快速分发及单元测试 / 多协议 E2E 集成测试
│   ├── lib.rs             # Tauri v2 窗口生命周期、IPC 命令、独立指南小窗、WebView2 低内存控制
│   ├── cli.rs             # 轻量命令行子命令（脱敏输出、状态/目录/过滤/同步/测连）
│   ├── ipc.rs             # 本机回环随机令牌 IPC 服务，驱动 GUI 实时联动刷新
│   ├── config.rs          # 便携路径解析、三向同步与多层过滤模型、原子持久化
│   ├── backup.rs          # .rfcfg 加密配置包（Argon2id + ChaCha20-Poly1305）导出、预览与安全导入
│   ├── dpapi.rs           # Windows DPAPI 加密与解密封装
│   ├── rclone.rs          # --config NUL 环境变量隔离、crypt/sync/bisync/pull/多层过滤/回收站还原与清理
│   ├── rcd.rs             # 按需纯内存 rclone rcd 长连接加速、120s 空闲回收与 JobObject 进程护栏
│   ├── sync_engine.rs     # 共享同步队列构建、互斥调度、启动与周期补漏定时器
│   ├── watcher.rs         # 原生文件系统变更监听、多层黑白名单匹配与可跳过防抖计时器
│   ├── tray.rs            # 系统托盘图标与菜单控制
│   └── single_instance.rs # 跨平台单实例互斥锁定与窗口唤醒管道
├── ui/
│   ├── index.html         # 主页 / 云盘管理 / 设置 / 使用指南整页视图
│   ├── styles.css         # 浅色 / 深色 / 跟随系统自适应样式
│   └── app.js             # 零框架原生交互逻辑与自动保存防竞态控制
├── docs/                  # GitHub Pages 项目官网与图文使用指南（docs/guide/）
├── icons/                 # 多尺寸窗口、PE 与系统托盘图标
├── capabilities/          # Tauri v2 最小权限声明
├── build.rs               # Windows 资源与清单编译脚本
├── tauri.conf.json        # Tauri 应用配置（staticVCRuntime 与 CSP）
└── Cargo.toml
```

---

## 从源码构建

### Windows（x86_64 MSVC 静态链接）

1. 安装 Rust `stable-x86_64-pc-windows-msvc` 工具链；
2. 准备测试/调试用的 `rclone.exe`（`>= v1.67`），放到系统 `PATH` 中，或放在 `binaries/rclone-x86_64-pc-windows-gnu.exe`（该目录已在 `.gitignore` 中排除）；
3. 执行测试与打包构建：

```powershell
# 运行全部单元测试与真实本地 WebDAV / S3 / SFTP / Local / Bisync 端到端测试
cargo test -- --nocapture

# 构建静态单文件 Release 程序（产物位于 target/release/rclone-flash.exe）
cargo build --release
```

### Linux

安装 WebKitGTK、系统文件对话框与 `libnotify` / X11 或 Wayland 开发依赖后运行 `cargo test` 与 `cargo build --release`，并将对应架构 `rclone` 置于可执行文件同目录或系统 `PATH` 中。

---

## 开源协议与致谢

- 本项目采用 **[Apache License 2.0](LICENSE)** 开源协议：允许自由使用、修改与分发，同时要求保留版权声明、在修改文件中注明更改记录，且不授予商标背书许可并包含明确专利授权与保护条款。
- 感谢 **[rclone](https://rclone.org/)**（MIT License）与 **[Tauri](https://v2.tauri.app/)**（MIT / Apache-2.0）提供的核心传输引擎与跨平台轻量运行时。
