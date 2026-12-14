# Windows 系统监控面板

> Windows 上的一块"贴桌面"实时监控面板 —— CPU / 内存 / 显存 / GPU / 硬盘 / 温度 / 网络 / 电池与音量，一屏看全。
> 纯 Rust 实现，单文件 exe，不装运行库、不联网、不驻留后台服务。

一个用 Rust 从零写的 Windows 系统监控工具，包含两个可执行程序：

- **`sysmon-panel`**：半透明贴桌面的可视化面板（左侧 1px 音量条、底部电池条），常驻内存占用低
- **`sysmon`**：命令行采集内核，可一次性输出 JSON 快照，适合脚本、上报、二次开发

核心库 `sysmon-core` 独立可引用，采集逻辑与界面完全解耦。

---

## 功能特性

- **CPU**：型号、核心/线程拓扑、各级缓存、每核占用率、频率、总占用趋势
- **内存**：物理内存占用、可用量、内存条型号/频率/插槽、页面文件
- **GPU / 显存**：显卡型号、驱动版本、显存占用、GPU 利用率、温度与功耗（NVIDIA 走 NVML，其他走 Windows 性能计数器映射 DXGI LUID）
- **硬盘**：分区容量、读写速率、物理盘型号、SMART 健康与可靠性计数
- **温度与传感器**：CPU/主板温度、风扇转速（对接 LibreHardwareMonitor 的 WMI 命名空间）
- **网络**：上下行实时速率、累计流量、网卡信息、连通性探测
- **开机与固件**：启动设备、固件类型（UEFI/Legacy）、开机耗时、快速启动状态
- **系统与激活**：Windows 版本、安装时间、激活状态与许可证类型
- **使用信息**：开机时长、峰值记录、常用程序占用
- **清理**：磁盘垃圾扫描与清理对话框（可视化勾选，确认后才删）

设计上刻意避开了"每帧全量采集"：每个慢区块（WMI 查询）都有独立的刷新时钟，单帧最多刷新一个静态子块，所以面板不会因为 WMI 卡顿而整体停更 1~4 秒。

---

## 快速开始

### 直接用（推荐给普通用户）

到 [Releases](../../releases) 下载 `sysmon-panel.exe`，双击运行即可。绿色单文件，不需要安装 .NET、VC 运行库或任何依赖。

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

面板参数（位置、透明度、刷新率、贴桌面层级等）见 `sysmon-panel.exe --help`。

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