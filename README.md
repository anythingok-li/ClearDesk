# ClearDesk（澄格）

轻量级原生 Rust 桌面整理与悬浮 Dock 工具，基于 Win32、Direct2D 与 DirectComposition 构建（面向 Windows 10 / 11）。

> 注：本项目是本地桌面格子与悬浮 Dock 工具，与远程桌面开源项目 [rustdesk/rustdesk](https://github.com/rustdesk/rustdesk) 无关。`Cargo.toml` 中暂保留 `name = "rust-desk"` 以兼容既有配置/自启检测逻辑，编译产物为 `ClearDesk.exe`。

## 下载与使用

普通用户无需安装 Rust 环境，前往 [GitHub Releases](https://github.com/anythingok-li/ClearDesk/releases/latest) 下载最新版本的任一发布包即可：

- `ClearDesk.exe`：单文件绿色版，双击直接运行。
- `ClearDesk-<version>-x86_64-windows.zip`：包含 `ClearDesk.exe`、`README.md` 与 `LICENSE`。
- `SHA256SUMS.txt`：发布文件 SHA-256 校验值（可选）。

### 兼容性与说明

- **系统要求**：Windows 10 / 11（64 位 `x86-64`）。默认静态链接 MSVC CRT（`+crt-static`），通常无需额外安装 Visual C++ 运行库。
- **Win10 / Win11 适配**：若系统缺少 `Segoe UI Variable` / `Cascadia Mono` 等字体，会自动回退至 `Segoe UI` / `Consolas` / `Microsoft YaHei UI`；Windows 11 专属的 DWM 圆角与边框颜色属性在 Windows 10 上会自动降级忽略。
- **未签名提示**：Release 产物未进行代码签名，首次运行时 Windows SmartScreen 可能提示“未知发布者”。请核对来源为本仓库 Releases 页及 `SHA256SUMS.txt` 后再选择“更多信息 → 仍要运行”。
- **卸载与清理**：默认配置位于 `%APPDATA%\ClearDesk`（便携模式下沿用可执行文件同级目录）。如开启了开机自启，请先在系统托盘右键菜单中关闭，再删除 `ClearDesk.exe` 与配置目录。

## 主要功能

- **桌面格子（Desktop Boxes）**
  - **桌面虚拟分组（`DesktopGroup`）**：按分类整理桌面条目，真实文件保持在桌面原路径不移动。
  - **桌面未分类实时区（`DesktopInbox`）**：实时展示桌面中尚未归入任何虚拟分组或自由摆放区域的条目。
  - **目录映射（`Folder`）**：实时同步指定本地目录内容。
  - **快捷方式清单（`Shortcuts`）**：在配置中维护快捷入口集合，不移动磁盘文件。
  - 支持网格 / 列表视图、多种排序方式（手动、名称、修改时间、创建时间、类型、大小）、一键整理与清空整理结果、全部折叠 / 展开。
- **悬浮 Dock**
  - 应用固定、运行窗口状态匹配（支持 `.lnk` / 启动脚本 / 常见启动器解析匹配）、拖拽排序与移出。
  - 三种位置模式：跟随任务栏（`FollowTaskbar`）、固定底部（`FixedBottom`）、自由定位（`Custom`），支持置顶与位置锁定。
- **自由桌面图标与桌面时钟**
  - 支持桌面空白处独立图标摆放，并提供可选桌面时钟（多字体可选、支持日期与秒数开关；关闭秒数时按分钟边界对齐刷新）。
- **磁吸对齐辅助线**
  - 拖动格子、时钟或自由图标时按需显示水平/垂直双细条辅助线浮层。
- **系统托盘与布局快照**
  - 托盘菜单支持快速切换格子 / Dock / 时钟 / 原生桌面图标显示、保存与恢复布局快照、打开配置目录以及开关开机自启。
- **后台配置保存**
  - 通过独立后台线程写入 JSON 配置与 `.bak` 备份；配置目录优先沿用已包含应用数据的可执行文件同级目录，否则使用 `%APPDATA%\ClearDesk`（并兼容检测旧目录 `%APPDATA%\rust-desk`）。

## 构建环境

- Windows 10 / 11（`x86_64-pc-windows-msvc`）
- Rust 工具链（当前验证版本：`rustc 1.100.1` / `cargo 1.100.1`）
  - `.cargo/config.toml` 默认启用 `-C target-feature=+crt-static` 以静态链接 MSVC CRT。
- 可选：Windows 10/11 SDK 中的 `rc.exe`
  - 用于在编译时嵌入 `assets/app.ico` 和 `app.rc` 版本资源；若未检测到 `rc.exe`，`build.rs` 会给出警告并跳过资源嵌入。

## 构建与运行

```powershell
# 运行单元测试
cargo test

# 构建发布版本（产物位于 target\release\ClearDesk.exe）
cargo build --release
```

## 目录结构

```text
.
├── .cargo/config.toml     # MSVC 静态 CRT 构建配置
├── assets/app.ico         # 应用图标
├── app.manifest           # Win32 清单（PerMonitorV2 DPI 感知）
├── app.rc                 # Windows 图标与版本信息资源
├── build.rs               # 嵌入 manifest 与 rc.exe 编译脚本
├── Cargo.toml / Cargo.lock
└── src/
    ├── main.rs            # 应用入口、协调窗口、消息循环与全局编排
    ├── desktop_box/       # 桌面格子模型、文件操作、交互、菜单与渲染
    ├── dock/              # 悬浮 Dock 布局渲染、窗口匹配、菜单与消息处理
    ├── ui/                # 通用菜单、浮层、文本输入框与窗口拖动逻辑
    ├── win32/             # Shell、进程、拖放、Z 序与系统工具封装
    ├── clock.rs           # 桌面时钟窗口
    ├── config.rs          # 配置结构与异步原子落盘
    ├── d2d.rs             # Direct2D / Direct3D11 / DirectComposition 渲染封装
    ├── free_icon.rs       # 桌面自由图标与拖动残影浮层
    ├── guide.rs           # 磁吸对齐辅助线浮层
    ├── icon.rs            # 图标缓存池
    ├── organizer.rs       # 桌面虚拟分组整理逻辑
    ├── shell_ops.rs       # 剪贴板与 Shell 操作
    ├── tracker.rs         # 运行窗口追踪
    ├── tray.rs            # 系统托盘与右键菜单
    ├── util.rs            # 路径与显示名工具函数
    ├── watcher.rs         # 目录变更监听
    └── win32_raii.rs      # Win32 句柄与窗口类 RAII 封装
```

## 许可证

本项目基于 [MIT License](LICENSE) 开源。
