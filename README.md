# RcloneFlash

轻量级、便携的 Rclone 桌面端自动加密同步工具，基于 **Tauri v2（Rust 后端 + 零框架原生 HTML/CSS/JS 前端）** 与 `rclone` 内核构建，支持端到端加密同步、定时与变更防抖自动上传、主盘双向同步、云端加密快照还原与便携绿色数据隔离。

## 核心特性

- **本地明文编辑，云端端到端加密**：本地工作目录保持普通明文文件，可使用任意编辑器直接读写；同步时通过 `rclone crypt` 将文件名、目录名与文件内容加密后传输至远端。
- **变更防抖监听、定时周期与启动同步**：
  - 支持软件启动时自动执行一次增量同步。
  - 基于原生文件系统事件监听（Windows `ReadDirectoryChangesW` / Linux `inotify`）实现可配置秒数（3 ~ 600 秒）的滑动防抖倒计时。
  - 支持配置定时同步周期（分钟级，重启或开机联网后可自动补齐过期周期）。
  - 无默认文件过滤规则，完整同步选定目录内的全部文件。
- **多目标备份 + 可选单主盘双向同步**：
  - 支持同时维护多个云端或本地/移动硬盘存储目标，可独立开关、测速或单目标触发。
  - 支持指定至多 1 个主盘启用 `rclone bisync` 双向同步，状态文件隔离保存于数据目录内。
- **支持 Rclone 全生态协议与导入**：
  - 内置 WebDAV、S3 兼容对象存储（AWS / Cloudflare R2 / MinIO 等）、SFTP 及本地/移动盘快捷表单。
  - 支持通过 `rclone config providers` 动态加载全部官方存储协议参数、`rclone authorize` 浏览器 OAuth 授权及导入现有 `rclone.conf`。
- **三种同步策略与过期历史归档**：
  - **镜像同步（默认）**：云端与本地保持一致，不保留历史旧版。
  - **仅增改不删**：只上传新增与修改文件，本地删除不移除云端文件。
  - **镜像 + 历史归档**：旧版本移入云端加密 `history` 目录，支持自定义保留天数（默认 30 天，填 0 不清理）。
- **低开销静态单文件与托盘回收**：
  - Windows Release 构建静态链接 `WebView2LoaderStatic` 与 C 运行时（`staticVCRuntime`），主程序零外部 DLL 依赖；提供内嵌 `rclone.exe` 的便携完整版与自定义内核路径的纯净单文件版两种打包形态。
  - 开启「关闭窗口时缩进托盘挂后台」后，关闭窗口会彻底销毁界面 WebView2 子进程，仅保留轻量 Rust 守护进程负责托盘与后台监听；提供网页低内存模式开关（禁用 GPU 合成并启用 WebView2 低内存回收策略）。
  - 配置、密钥及 WebView2 运行数据均默认保存在程序同级 `rcloneflash-data/` 目录（Windows 下配置与密码经 DPAPI 加密存于 `config.vault`，Linux 下以 `0600` 权限存于 `config.json`）。

## 开发与构建

### Windows（x86_64 MSVC 静态链接）

需安装 MSVC 工具链（`stable-x86_64-pc-windows-msvc`）与系统 WebView2 运行时，并将同架构 `rclone.exe` 置于项目 `binaries/rclone-x86_64-pc-windows-gnu.exe` 或系统 `PATH` 以供测试运行：

```powershell
# 运行全部单元测试与多协议端到端集成测试
cargo test -- --nocapture

# 构建静态单文件 Release 程序（生成 target/release/rclone-flash.exe）
cargo build --release
```

### Linux

安装 WebKitGTK、系统对话框与文件监听开发库后执行 `cargo test` 与 `cargo build --release`，并将同版本 `rclone` 置于程序同级目录或系统 `PATH` 中。
