# Windows 系统监控面板

### ⬇️ [**点这里下载 Windows 成品（sysmon-panel.exe，3 MB，免安装，双击就能用）**](https://ghfast.top/https://github.com/2270598257w/windows-system-monitor/releases/download/v0.2.0/sysmon-panel.exe)

国内直连可下（镜像加速，内容和官方 Release 完全一致）；网络好时也可用 [官方原链](https://github.com/2270598257w/windows-system-monitor/releases/download/v0.2.0/sysmon-panel.exe)。

**[命令行版 sysmon.exe](https://ghfast.top/https://github.com/2270598257w/windows-system-monitor/releases/download/v0.2.0/sysmon.exe)** ｜ **[完整源码 zip](https://ghfast.top/https://github.com/2270598257w/windows-system-monitor/archive/refs/heads/main.zip)** ｜ **[Release 说明](https://github.com/2270598257w/windows-system-monitor/releases)**

**[安装包 sysmon-panel-installer-v0.2.0.zip](https://ghfast.top/https://github.com/2270598257w/windows-system-monitor/releases/download/v0.2.0/sysmon-panel-installer-v0.2.0.zip)**（含面板、Argus 资源管理器与安装/卸载脚本；解压后以管理员运行 `install.ps1`，自动设好开机启动）｜ [官方原链](https://github.com/2270598257w/windows-system-monitor/releases/download/v0.2.0/sysmon-panel-installer-v0.2.0.zip)

不用装 .NET、不用装 VC 运行库、不用装 Python，exe 拷到任何 Windows 10/11 上双击即可运行。

> 说明：镜像只负责把**文件**加速拉下来；GitHub 的网页界面本身没法被镜像，浏览仓库页面仍然需要能连上 github.com。

![Windows 系统监控面板界面](docs/img/panel.png)

---

## 它是什么

Windows 上的一块"贴桌面"实时监控面板：半透明浮在桌面右侧（或左侧），一屏看全 CPU、内存、显存、显卡、硬盘、温度、网络、进程，外加两块贴边的小条——**左侧的音量条**和**底部的电量条**。

纯 Rust 从零实现，两个可执行程序：

- **`sysmon-panel`**：桌面面板（半透明贴桌面 + 左侧 1px 音量条 + 底部 2px 电量条），内存占用低，不抢焦点、不挡图标
- **`sysmon`**：命令行采集内核，可一次性输出 JSON 快照，适合脚本、上报、二次开发

核心库 `sysmon-core` 独立可引用，采集逻辑与界面完全解耦。

---

## 两个自己会动的贴边小条

![音量条与电量条](docs/img/bars.png)

- **音量条**：贴在屏幕最左边缘，平时只有 **1 像素宽**，几乎看不见；高度就是当前音量，顶部那截亮绿会跟着声音实时跳动；鼠标移上去自动变粗，可以直接拖动调音量；音量 ≥ 85% 或静音时整条变红。
- **电量条**：贴在任务栏上沿，只有 **2 像素厚**，长度就是电量百分比，从右往左长；电量 ≤ 20% 整条变红；插拔电源立刻同步，不用开任何系统面板。

这两块是面板之外独立的小窗口，所以把面板挪走、隐藏面板，音量条和电量条照样工作。

---

## 功能特性

- **CPU**：型号、核心/线程拓扑、各级缓存、每核占用率、频率、总占用趋势
- **内存**：物理内存占用、可用量、内存条型号/频率/插槽、页面文件
- **GPU / 显存**：显卡型号、驱动版本、显存占用、GPU 利用率、温度与功耗（NVIDIA 走 NVML，其他走 Windows 性能计数器映射 DXGI LUID）
- **硬盘**：分区容量、读写速率、物理盘型号、SMART 健康与可靠性计数
- **温度与传感器**：CPU/主板温度、风扇转速（对接 LibreHardwareMonitor 的 WMI 命名空间）
- **网络**：上下行实时速率、累计流量、网卡信息、连通性探测
- **进程**：按 CPU/内存占用排序，点一下就能结束进程或打开任务管理器
- **音量条**：屏幕左边缘 1px 竖条，实时显示系统音量与音频电平，可直接拖动
- **电量条**：屏幕底部 2px 横条，实时显示电池百分比与充电状态，低电量变红
- **开机与固件**：启动设备、固件类型（UEFI/Legacy）、开机耗时、快速启动状态
- **系统与激活**：Windows 版本、安装时间、激活状态与许可证类型
- **使用信息**：开机时长、峰值记录、常用程序占用
- **清理**：磁盘垃圾扫描与清理对话框（可视化勾选，确认后才删）

设计上刻意避开了"每帧全量采集"：每个慢区块（WMI 查询）都有独立的刷新时钟，单帧最多刷新一个静态子块，所以面板不会因为 WMI 卡顿而整体停更 1~4 秒。

---

## 快速开始

### 直接用（推荐，不用编译）

1. 点最上面的 [下载链接](https://github.com/2270598257w/windows-system-monitor/releases/download/v0.2.0/sysmon-panel.exe)，拿到 `sysmon-panel.exe`
2. 双击运行，面板会贴在桌面右侧
3. 右键托盘图标可以改位置、透明度、字号、刷新间隔，或者退出

首次运行如果系统弹 UAC，是因为要读进程列表和硬件信息，允许即可；不想提权可以加 `--no-elevate`。

### 安装包（开机自动启动，附带 Argus 资源管理器）

1. 下载 [sysmon-panel-installer-v0.2.0.zip](https://github.com/2270598257w/windows-system-monitor/releases/download/v0.2.0/sysmon-panel-installer-v0.2.0.zip) 并解压
2. 右键 `install.ps1` → **以管理员身份运行**（会弹 UAC）
3. 脚本把面板与 Argus 装到 `C:\Program Files\SysMonPanel`，注册开机自启计划任务并立即启动面板
4. 不想用了就运行同目录的 `uninstall.ps1`

装好之后，面板里双击进程行会直接打开 Argus 并定位到该进程。

### 从源码构建

```powershell
git clone https://github.com/2270598257w/windows-system-monitor.git
cd windows-system-monitor
cargo build --release
```

产物：

| 文件 | 说明 |
| --- | --- |
| `target\release\sysmon-panel.exe` | 桌面面板 |
| `target\release\sysmon.exe` | 命令行采集 |

构建配置里已开启 `+crt-static`（静态链接 MSVC 运行库），生成的 exe 可以直接拷到别的电脑跑。需要 Rust 1.85+（edition 2024）。

---

## 命令行用法

```powershell
# 单次快照，输出 JSON
sysmon.exe --json

# 按间隔持续采样
sysmon.exe --interval 2

# 只采指定区块
sysmon.exe --only cpu,memory,gpu
```

完整参数：`sysmon.exe --help`。

面板参数（位置、透明度、刷新率、音量条宽度、电量条厚度、贴桌面层级等）见 `sysmon-panel.exe --help`，例如：

```powershell
# 面板贴在左侧、更透明、音量条加粗到 3px
sysmon-panel.exe --side left --opacity 0.7 --vol-width 3
```

---

## 系统要求

- Windows 10 / 11，64 位
- 显存与 GPU 利用率：NVIDIA 显卡需安装官方驱动；非 NVIDIA 显卡退回性能计数器
- 温度 / 风扇转速：需要本机运行 [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor)，否则相关字段为空
- 部分硬件信息（SMART、固件）需要管理员权限才能读到，普通权限下会自动降级

---

## 项目结构

```
src/
├── cpu.rs         CPU 拓扑、缓存、占用
├── memory.rs      内存与内存条
├── gpu.rs         显卡、显存、DXGI 映射
├── disk.rs        分区、SMART、读写速率
├── thermal.rs     温度传感器
├── lhm.rs         LibreHardwareMonitor 对接
├── network.rs     网卡与速率
├── boot.rs        启动设备与开机耗时
├── activation.rs  系统版本与激活
├── usage.rs       使用信息与峰值
├── cleanup.rs     垃圾扫描与清理
├── panel/         桌面面板：渲染、布局、音频、电量、配置
└── bin/           sysmon（CLI）与 sysmon-panel（GUI）
```

---

## 授权

代码以 **MIT** 协议开源，可自由使用、修改、商用。

如果你打算把它集成进商业产品、或需要定制开发与技术支持，欢迎通过 Issue 联系作者。

---

## 支持作者

这个项目是作者的第一款公开作品。如果它帮你省了时间：

- 给个 **Star** 就是最大的鼓励
- 发现问题请提 Issue，作者会持续维护
- 愿意赞助或商业合作，请在 Issue 留言，我会联系你

---

*Windows 系统监控 · Rust · 单文件 · 零依赖*
## 第三方组件

安装包内的 `Argus.exe`（资源管理器）是 **Ray-lea/Argus** 的修改版，按 **AGPL-3.0-or-later** 分发，与本项目自身的 MIT 许可无关。

- 上游源码：https://github.com/Ray-lea/Argus （本包基于 `dec6d37`，v0.8.0）
- 本项目对其所做的修改：`Argus-reveal-pid.patch`（新增 `--reveal-pid <pid>` 命令行参数，让面板双击进程行时能直接定位到该进程）

重新构建：先构建任务管理器辅助程序，再构建主程序

```bash
cargo build --profile quick -p argus-service --bin argus-taskmgr-launcher --bin argus-taskmgr-recover
cargo build --profile quick
```