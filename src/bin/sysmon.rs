//! sysmon：sysmon-core 的命令行前端。文本报告 / JSON / 持续刷新。

use std::collections::HashSet;
use std::fmt::Display;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use sysmon_core::util::{bps_to_mbps, fmt_bytes, fmt_rate};
use sysmon_core::{Snapshot, SysMon};

#[derive(Parser, Debug)]
#[command(
    name = "sysmon",
    version,
    about = "Windows 系统监控内核：CPU/内存/显存/GPU/硬盘/温度/网络/激活/开机/使用信息"
)]
struct Args {
    /// 输出 JSON（默认输出文本报告）
    #[arg(long)]
    json: bool,

    /// 持续刷新间隔（秒）；0 表示只采集一次
    #[arg(long, default_value_t = 0.0)]
    watch: f64,

    /// 进程 Top 榜单长度
    #[arg(long, default_value_t = 8)]
    top: usize,

    /// 只输出指定区块，逗号分隔：hardware,cpu,memory,gpu,disk,network,thermal,activation,boot,usage
    #[arg(long, value_delimiter = ',')]
    sections: Option<Vec<String>>,

    /// watch 模式下的采集次数上限；0 为不限
    #[arg(long, default_value_t = 0)]
    count: u32,

    /// 强制执行 slmgr /xpr 查询激活到期时间（较慢，约 5 秒）
    #[arg(long)]
    slmgr: bool,

    /// 静态区块（硬件/激活/服务/启动项/计划任务/开关机事件）的缓存有效期（秒）；0 表示每次刷新
    #[arg(long, default_value_t = 60)]
    static_ttl: u64,

    /// 将首次快照的 JSON 写入文件
    #[arg(long)]
    out: Option<String>,

    /// 只扫描“一键清理”风险分类，不结束任何进程；输出 JSON。
    #[arg(long)]
    cleanup_dry_run: bool,
}

fn opt<T: Display>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "-".to_string())
}

fn kv(key: &str, value: impl Display) {
    println!("  {key:<26}{value}");
}

fn section(title: &str) {
    println!("\n━━ {title} ━━");
}

fn want(filter: Option<&HashSet<String>>, name: &str) -> bool {
    match filter {
        None => true,
        Some(set) => set.contains(name),
    }
}

fn print_hardware(s: &Snapshot) {
    section("硬件");
    let h = &s.hardware;
    kv("厂商 / 型号", format!("{} / {}", opt(h.manufacturer.clone()), opt(h.model.clone())));
    kv("系列 / SKU / 版本", format!("{} / {} / {}", opt(h.family.clone()), opt(h.sku.clone()), opt(h.version.clone())));
    kv("序列号", opt(h.serial.clone()));
    kv("UUID", opt(h.uuid.clone()));
    kv("系统类型", opt(h.system_type.clone()));
    kv(
        "主板",
        format!(
            "{} {} (ver {})",
            opt(h.motherboard.manufacturer.clone()),
            opt(h.motherboard.product.clone()),
            opt(h.motherboard.version.clone())
        ),
    );
    kv("主板序列号 / 资产标签", format!("{} / {}", opt(h.motherboard.serial.clone()), opt(h.motherboard.asset_tag.clone())));
    kv(
        "BIOS",
        format!(
            "{} {} ({})",
            opt(h.bios.manufacturer.clone()),
            opt(h.bios.version.clone()),
            opt(h.bios.release_date.clone())
        ),
    );
    kv(
        "机箱",
        format!(
            "{} {} [{}]",
            opt(h.enclosure.manufacturer.clone()),
            opt(h.enclosure.model.clone()),
            opt(h.enclosure.chassis_type.clone())
        ),
    );
    if !h.monitors.is_empty() {
        for (i, m) in h.monitors.iter().enumerate() {
            kv(
                &format!("显示器 {}", i + 1),
                format!(
                    "{} {} {}",
                    opt(m.name.clone()),
                    opt(m.manufacturer.clone()),
                    opt(m.resolution.clone())
                ),
            );
        }
    }
}

fn print_cpu(s: &Snapshot) {
    section("CPU");
    let c = &s.cpu;
    kv("型号", opt(c.brand.clone()));
    kv("厂商 / 架构 / 插槽", format!("{} / {} / {}", opt(c.vendor.clone()), opt(c.architecture.clone()), opt(c.socket.clone())));
    kv("核心 / 线程", format!("{} / {}", opt(c.physical_cores), c.logical_cores));
    kv("总占用", format!("{:.1}%", c.usage_percent));
    let per: Vec<String> = c
        .per_core_usage_percent
        .iter()
        .map(|v| format!("{v:.0}"))
        .collect();
    kv("逐核占用(%)", per.join(" "));
    kv(
        "频率",
        format!(
            "当前 {} MHz / 基准 {} MHz / sysinfo {} MHz",
            opt(c.current_clock_speed_mhz),
            opt(c.max_clock_speed_mhz),
            c.frequency_mhz
        ),
    );
    kv(
        "缓存",
        format!(
            "L2 {} / L3 {} / 共 {} 项",
            c.l2_cache_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
            c.l3_cache_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
            c.caches.len()
        ),
    );
    kv("电源计划", opt(c.power_plan.clone()));
    kv(
        "队列长度 / 上下文切换",
        format!(
            "{} / {}/s",
            opt(c.processor_queue_length),
            c.context_switches_per_sec
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "-".into())
        ),
    );
    kv(
        "虚拟化",
        format!(
            "固件启用 {} / VMX-SVM {}",
            opt(c.virtualization_firmware_enabled),
            opt(c.vm_monitor_mode_extensions)
        ),
    );
}

fn print_memory(s: &Snapshot) {
    section("内存");
    let m = &s.memory;
    kv("物理内存", fmt_bytes(m.total_bytes));
    kv(
        "已用 / 可用",
        format!(
            "{} ({:.1}%) / {}",
            fmt_bytes(m.used_bytes),
            if m.total_bytes > 0 {
                m.used_bytes as f64 * 100.0 / m.total_bytes as f64
            } else {
                0.0
            },
            fmt_bytes(m.available_bytes)
        ),
    );
    kv("系统负载", format!("{}%", m.load_percent));
    kv(
        "提交 / 提交上限",
        format!(
            "{} / {}",
            m.commit_total_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
            m.commit_limit_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into())
        ),
    );
    kv(
        "页面文件",
        format!(
            "已用 {} / 共 {}",
            fmt_bytes(m.swap_used_bytes),
            fmt_bytes(m.swap_total_bytes)
        ),
    );
    kv(
        "缓存 / 分页池 / 非分页池",
        format!(
            "{} / {} / {}",
            m.cache_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
            m.paged_pool_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
            m.nonpaged_pool_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into())
        ),
    );
    kv(
        "缺页 / 换入 / 换出",
        format!(
            "{}/s / {}/s / {}/s",
            m.page_faults_per_sec
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "-".into()),
            m.pages_input_per_sec
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "-".into()),
            m.pages_output_per_sec
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "-".into())
        ),
    );
    for (i, d) in m.modules.iter().enumerate() {
        kv(
            &format!("内存条 {}", i + 1),
            format!(
                "{} {} @{} MT/s ({})",
                opt(d.manufacturer.clone()),
                d.capacity_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
                opt(d.configured_speed_mts.or(d.speed_mts)),
                opt(d.device_locator.clone())
            ),
        );
    }
    for pf in &m.pagefiles {
        kv(
            "页面文件项",
            format!(
                "{} 已分配 {} MB / 当前 {} MB / 峰值 {} MB",
                opt(pf.name.clone()),
                opt(pf.allocated_base_size_mb),
                opt(pf.current_usage_mb),
                opt(pf.peak_usage_mb)
            ),
        );
    }
}

fn print_gpu(s: &Snapshot) {
    section("GPU / 显存");
    let g = &s.gpus;
    kv("NVML", if g.nvml_available { "可用" } else { "不可用" });
    kv("NVIDIA 驱动 / CUDA", format!("{} / {}", opt(g.nvidia_driver_version.clone()), opt(g.cuda_driver_version.clone())));
    for d in &g.devices {
        println!(
            "  ── [{}] {} ({})",
            d.index.map(|i| i.to_string()).unwrap_or_else(|| "-".into()),
            d.name,
            d.source
        );
        kv("  驱动 / 状态", format!("{} / {}", opt(d.driver_version.clone()), opt(d.status.clone())));
        kv(
            "  显存",
            format!(
                "已用 {} / 共 {} / 空闲 {}",
                d.vram_used_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
                d.vram_total_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
                d.vram_free_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into())
            ),
        );
        kv(
            "  占用",
            format!(
                "核心 {} / 显存 {} / 编码 {} / 解码 {}",
                d.gpu_usage_percent.map(|v| format!("{v}%")).unwrap_or_else(|| "-".into()),
                d.memory_usage_percent.map(|v| format!("{v}%")).unwrap_or_else(|| "-".into()),
                d.encoder_usage_percent.map(|v| format!("{v}%")).unwrap_or_else(|| "-".into()),
                d.decoder_usage_percent.map(|v| format!("{v}%")).unwrap_or_else(|| "-".into())
            ),
        );
        kv(
            "  温度 / 降频 / 关机阈值",
            format!(
                "{}°C / {}°C / {}°C",
                opt(d.temperature_c),
                opt(d.slowdown_threshold_c),
                opt(d.shutdown_threshold_c)
            ),
        );
        kv(
            "  功耗",
            format!(
                "{} W / 上限 {} W / 默认上限 {} W",
                d.power_draw_watts.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into()),
                d.power_limit_watts.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into()),
                d.default_power_limit_watts.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into())
            ),
        );
        kv(
            "  频率",
            format!(
                "图形 {} / SM {} / 显存 {} MHz (最大 {} / {} / {})",
                opt(d.clocks.graphics_mhz),
                opt(d.clocks.sm_mhz),
                opt(d.clocks.memory_mhz),
                opt(d.clocks.max_graphics_mhz),
                opt(d.clocks.max_sm_mhz),
                opt(d.clocks.max_memory_mhz)
            ),
        );
        kv(
            "  风扇",
            format!(
                "{} 个 / {}% / {} RPM",
                opt(d.fan_count),
                opt(d.fan_speed_percent),
                opt(d.fan_rpm)
            ),
        );
        kv(
            "  PCIe",
            format!(
                "Gen{} x{} (最大 Gen{} x{})  {}",
                opt(d.pcie_gen_current),
                opt(d.pcie_width_current),
                opt(d.pcie_gen_max),
                opt(d.pcie_width_max),
                opt(d.pci_bus_id.clone())
            ),
        );
        kv(
            "  架构",
            format!(
                "{} / {} / 位宽 {} bit / CUDA 核心 {} / 计算能力 {}",
                opt(d.architecture.clone()),
                opt(d.bus_type.clone()),
                opt(d.memory_bus_width_bits),
                opt(d.cuda_cores),
                opt(d.compute_capability.clone())
            ),
        );
        kv(
            "  标识",
            format!(
                "UUID {} / SN {} / VBIOS {}",
                opt(d.uuid.clone()),
                opt(d.serial.clone()),
                opt(d.vbios_version.clone())
            ),
        );
        kv(
            "  状态",
            format!(
                "P-State {} / 节流 {} / 持久模式 {} / 显示输出 {}",
                opt(d.performance_state.clone()),
                opt(d.throttle_reasons.clone()),
                opt(d.persistence_mode),
                opt(d.display_active)
            ),
        );
        if !d.processes.is_empty() {
            for p in &d.processes {
                kv(
                    "  GPU 进程",
                    format!(
                        "{} (PID {}) [{}] 显存 {}",
                        opt(p.name.clone()),
                        p.pid,
                        p.kind,
                        p.used_memory_bytes.map(fmt_bytes).unwrap_or_else(|| "未知".into())
                    ),
                );
            }
        }
    }
    for n in &g.notes {
        kv("提示", n);
    }
}

fn print_disk(s: &Snapshot) {
    section("硬盘");
    let d = &s.disks;
    kv("累计读取 / 写入", format!("{} / {}", fmt_bytes(d.total_read_bytes), fmt_bytes(d.total_written_bytes)));
    for p in &d.physical {
        println!(
            "  ── 物理盘 {} {}",
            opt(p.device_id.clone()),
            opt(p.model.clone())
        );
        kv(
            "  容量 / 接口",
            format!(
                "{} / {} / {}",
                p.size_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
                opt(p.bus_type.clone().or_else(|| p.interface_type.clone())),
                opt(p.media_type.clone())
            ),
        );
        kv("  健康 / 状态", format!("{} / {}", opt(p.health_status.clone()), opt(p.status.clone())));
        kv(
            "  温度 / 磨损",
            format!(
                "{} / {}",
                p.temperature_c.map(|v| format!("{v:.0}°C")).unwrap_or_else(|| "-".into()),
                p.wear_percent.map(|v| format!("{v:.0}%")).unwrap_or_else(|| "-".into())
            ),
        );
        kv(
            "  通电时长 / 启停次数",
            format!("{} 小时 / {}", opt(p.power_on_hours), opt(p.start_stop_cycles)),
        );
        kv(
            "  读写速率",
            format!(
                "读 {} / 写 {}",
                p.io.read_bytes_per_sec.map(fmt_rate).unwrap_or_else(|| "-".into()),
                p.io.write_bytes_per_sec.map(fmt_rate).unwrap_or_else(|| "-".into())
            ),
        );
        kv(
            "  IOPS / 队列 / 繁忙",
            format!(
                "{} / {} / {}%",
                p.io.read_iops.map(|v| format!("{v:.0}")).unwrap_or_else(|| "-".into()),
                p.io.avg_queue_length.map(|v| format!("{v:.2}")).unwrap_or_else(|| "-".into()),
                p.io.percent_busy.map(|v| format!("{v:.0}")).unwrap_or_else(|| "-".into())
            ),
        );
    }
    for v in &d.volumes {
        kv(
            &format!("卷 {}", v.mount_point),
            format!(
                "{} / {} ({:.1}%) 可用 {} [{}]",
                fmt_bytes(v.used_bytes),
                fmt_bytes(v.total_bytes),
                v.usage_percent,
                fmt_bytes(v.available_bytes),
                opt(v.file_system.clone())
            ),
        );
        kv(
            "  读写速率",
            format!(
                "读 {} / 写 {}",
                v.io.read_bytes_per_sec.map(fmt_rate).unwrap_or_else(|| "-".into()),
                v.io.write_bytes_per_sec.map(fmt_rate).unwrap_or_else(|| "-".into())
            ),
        );
    }
    for sm in &d.smart_devices {
        println!("  ── SMART {}", opt(sm.instance.clone()));
        kv(
            "  故障预测 / 温度 / 通电时长",
            format!(
                "{} / {} / {} 小时",
                opt(sm.predict_failure),
                sm.temperature_c
                    .map(|v| format!("{v:.0}°C"))
                    .unwrap_or_else(|| "-".into()),
                opt(sm.power_on_hours)
            ),
        );
        kv(
            "  磨损 / 重映射 / 待映射 / 不可修正",
            format!(
                "{} / {} / {} / {}",
                sm.wear_percent
                    .map(|v| format!("{v:.0}%"))
                    .unwrap_or_else(|| "-".into()),
                opt(sm.reallocated_sectors),
                opt(sm.pending_sectors),
                opt(sm.uncorrectable_sectors)
            ),
        );
        let attrs: Vec<String> = sm
            .attributes
            .iter()
            .map(|a| format!("{}#{}={}({}→{})", a.name, a.id, a.raw32, a.value, a.worst))
            .collect();
        kv("  属性", attrs.join("  "));
    }
    for note in &d.notes {
        kv("提示", note);
    }
}

fn print_network(s: &Snapshot) {
    section("网络");
    let n = &s.network;
    kv("主机名", opt(n.hostname.clone()));
    kv(
        "总下行 / 总上行",
        format!(
            "{} / {} (累计 {} / {})",
            fmt_rate(n.total_rx_bytes_per_sec),
            fmt_rate(n.total_tx_bytes_per_sec),
            fmt_bytes(n.total_received_bytes),
            fmt_bytes(n.total_transmitted_bytes)
        ),
    );
    kv("默认网关", if n.default_gateways.is_empty() { "-".to_string() } else { n.default_gateways.join(", ") });
    kv("DNS", if n.dns_servers.is_empty() { "-".to_string() } else { n.dns_servers.join(", ") });
    for i in &n.interfaces {
        println!("  ── 网卡 {}", i.name);
        kv("  描述 / MAC", format!("{} / {}", opt(i.description.clone()), opt(i.mac.clone())));
        kv("  IP", if i.ips.is_empty() { "-".to_string() } else { i.ips.join(", ") });
        kv(
            "  链路",
            format!(
                "{} / 状态 {} / MTU {}",
                i.link_speed_bps
                    .map(|b| format!("{:.0} Mbps", bps_to_mbps(b as f64)))
                    .unwrap_or_else(|| "-".into()),
                opt(i.status.clone()),
                opt(i.mtu)
            ),
        );
        kv(
            "  流量",
            format!(
                "↓ {} ↑ {} (累计 ↓{} ↑{})",
                fmt_rate(i.rx_bytes_per_sec),
                fmt_rate(i.tx_bytes_per_sec),
                fmt_bytes(i.received_bytes),
                fmt_bytes(i.transmitted_bytes)
            ),
        );
        kv(
            "  包 / 错误",
            format!(
                "收 {} 发 {} / 错 {} {}",
                i.received_packets,
                i.transmitted_packets,
                i.errors_on_received,
                i.errors_on_transmitted
            ),
        );
    }
    kv("TCP 连接数", format!("{}", n.tcp_connections.len()));
    if !n.tcp_state_counts.is_empty() {
        let mut states: Vec<String> = n
            .tcp_state_counts
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        states.sort();
        kv("TCP 状态分布", states.join("  "));
    }
    kv("监听端口数", format!("{}", n.listening_ports.len()));
    for c in n.listening_ports.iter().take(15) {
        kv(
            "  监听",
            format!(
                "{}:{} <- {} (PID {})",
                opt(c.local_address.clone()),
                opt(c.local_port),
                opt(c.process_name.clone()),
                opt(c.pid)
            ),
        );
    }
    kv("UDP 端点数", format!("{}", n.udp_endpoints.len()));
}

fn print_thermal(s: &Snapshot) {
    section("温度与传感器");
    let t = &s.thermal;
    kv(
        "CPU 温度",
        format!(
            "{} (来源 {})",
            t.cpu_temperature_c.map(|v| format!("{v:.1}°C")).unwrap_or_else(|| "-".into()),
            opt(t.cpu_temperature_source.clone())
        ),
    );
    kv(
        "最高温度",
        t.max_temperature_c.map(|v| format!("{v:.1}°C")).unwrap_or_else(|| "-".into()),
    );
    for x in &t.sensors {
        kv(
            &format!("传感器 [{}]", x.source),
            format!(
                "{} {}°C (最高 {} / 临界 {})",
                x.label,
                format!("{:.1}", x.temperature_c),
                x.max_c.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into()),
                x.critical_c.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into())
            ),
        );
    }
    for f in &t.fans {
        kv(
            &format!("风扇 [{}]", f.source),
            format!(
                "{} {} RPM / {}%",
                f.label,
                f.rpm.map(|v| format!("{v:.0}")).unwrap_or_else(|| "-".into()),
                f.percent.map(|v| format!("{v:.0}")).unwrap_or_else(|| "-".into())
            ),
        );
    }
    for v in &t.voltages {
        kv(&format!("电压 [{}]", v.source), format!("{} {:.3} V", v.label, v.volts));
    }
    for p in &t.powers {
        kv(&format!("功耗 [{}]", p.source), format!("{} {:.1} W", p.label, p.watts));
    }
    for note in &t.notes {
        kv("提示", note);
    }
}

fn print_activation(s: &Snapshot) {
    section("系统激活");
    let a = &s.activation;
    kv(
        "产品",
        format!(
            "{} ({})",
            opt(a.product_name.clone()),
            opt(a.edition_id.clone())
        ),
    );
    kv(
        "版本",
        format!(
            "{} Build {}.{} ({})",
            opt(a.display_version.clone()),
            opt(a.build.clone()),
            opt(a.update_build_revision),
            opt(a.architecture.clone())
        ),
    );
    kv("安装日期", opt(a.install_date.clone()));
    kv(
        "注册用户 / 组织",
        format!("{} / {}", opt(a.registered_owner.clone()), opt(a.registered_organization.clone())),
    );
    kv("产品 ID", opt(a.product_id.clone()));
    kv("系统序列号", opt(a.os_serial_number.clone()));
    kv(
        "授权状态",
        format!(
            "{} (代码 {})",
            opt(a.license_status.clone()),
            opt(a.license_status_code)
        ),
    );
    kv(
        "授权通道",
        format!(
            "{} / {} / {}",
            opt(a.license_description.clone()),
            opt(a.product_key_channel.clone()),
            opt(a.licensing_channel.clone())
        ),
    );
    kv("部分产品密钥", opt(a.partial_product_key.clone()));
    kv("宽限期剩余(分钟)", opt(a.grace_period_remaining_minutes));
    kv("评估到期日", opt(a.evaluation_end_date.clone()));
    kv(
        "OA3 密钥",
        format!(
            "存在={} {}",
            opt(a.oa3_key_present),
            opt(a.oa3_key_description.clone())
        ),
    );
    kv(
        "KMS / 批量激活",
        format!(
            "{} / 启用={} / {}",
            opt(a.kms_machine.clone()),
            opt(a.kms_enabled),
            opt(a.volume_activation_mode.clone())
        ),
    );
    kv("剩余重置次数", opt(a.rearms_remaining));
    kv("备份密钥", opt(a.backup_product_key.clone()));
    kv("slmgr 到期信息", opt(a.slmgr_expiry.clone()));
    kv("安全启动", opt(a.secure_boot_enabled));
    kv(
        "TPM",
        if a.tpm.present {
            format!(
                "规格 {} / 已激活 {} / 已启用 {} / 厂商 {}",
                opt(a.tpm.spec_version.clone()),
                opt(a.tpm.activated),
                opt(a.tpm.enabled),
                opt(a.tpm.manufacturer.clone())
            )
        } else {
            "未检测到".to_string()
        },
    );
}

fn print_boot(s: &Snapshot) {
    section("开机信息");
    let b = &s.boot;
    kv("开机时间", opt(b.boot_time.clone()));
    kv("运行时长", format!("{} ({} 秒)", b.uptime_human, b.uptime_seconds));
    kv("固件类型", opt(b.firmware_type.clone()));
    kv("启动设备 / 系统设备", format!("{} / {}", opt(b.boot_device.clone()), opt(b.system_device.clone())));
    kv("系统盘 / 启动分区", format!("{} / {}", opt(b.system_drive.clone()), opt(b.boot_partition.clone())));
    kv("Windows 目录", opt(b.windows_directory.clone()));
    kv("启动状态", format!("{} / {}", opt(b.startup_state.clone()), opt(b.system_startup_options.clone())));
    kv(
        "快速启动 / 休眠",
        format!("{} / {}", opt(b.fast_startup_enabled), opt(b.hibernation_enabled)),
    );
    kv(
        "自动登录",
        format!(
            "启用={} 用户={} 域={}",
            opt(b.auto_admin_logon),
            opt(b.auto_logon_user.clone()),
            opt(b.auto_logon_domain.clone())
        ),
    );
    kv("免密设备模式值", opt(b.password_less_device_mode));
    if !b.last_power_events.is_empty() {
        println!("  最近开关机事件：");
        for e in &b.last_power_events {
            println!(
                "    {} [{}] {} - {}",
                opt(e.time.clone()),
                opt(e.event_code.clone()),
                opt(e.source.clone()),
                e.message.clone().unwrap_or_default()
            );
        }
    }
}

fn print_usage(s: &Snapshot) {
    section("使用信息");
    let st = &s.usage.static_info;
    let dy = &s.usage.dynamic;
    kv(
        "主机 / 当前用户",
        format!("{} / {}", opt(st.hostname.clone()), opt(st.current_user.clone())),
    );
    kv(
        "控制台用户 / 域",
        format!(
            "{} / {}",
            opt(st.console_user.clone()),
            opt(st.domain_or_workgroup.clone())
        ),
    );
    kv(
        "时区 / 区域",
        format!(
            "{} (偏差 {} 分钟) / {} / 语言 {}",
            opt(st.timezone.clone()),
            opt(st.timezone_bias_minutes),
            opt(st.locale.clone()),
            opt(st.os_language.clone())
        ),
    );
    for user in &st.users {
        kv("本机用户", format!("{} [{}]", user.name, user.groups.join(", ")));
    }
    for ses in &st.sessions {
        kv(
            "会话",
            format!(
                "{} {} 登录于 {}",
                opt(ses.logon_type.clone()),
                opt(ses.logon_id.clone()),
                opt(ses.start_time.clone())
            ),
        );
    }
    kv(
        "进程 / 线程 / 系统调用",
        format!(
            "{} / {} / {}/s",
            dy.process_count,
            opt(dy.thread_count),
            dy.system_calls_per_sec
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "-".into())
        ),
    );
    println!("  CPU 占用 Top：");
    for p in &dy.top_cpu_processes {
        kv(
            "    ",
            format!(
                "{} (PID {}) CPU {:.1}% 内存 {} GPU {}",
                p.name,
                p.pid,
                p.cpu_percent,
                fmt_bytes(p.memory_bytes),
                p.gpu_memory_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into())
            ),
        );
    }
    println!("  内存占用 Top：");
    for p in &dy.top_memory_processes {
        kv(
            "    ",
            format!(
                "{} (PID {}) 内存 {} 虚拟 {}",
                p.name,
                p.pid,
                fmt_bytes(p.memory_bytes),
                fmt_bytes(p.virtual_memory_bytes)
            ),
        );
    }
    if !dy.gpu_processes.is_empty() {
        println!("  GPU 显存占用 Top：");
        for p in &dy.gpu_processes {
            kv(
                "    ",
                format!(
                    "{} (PID {}) GPU {} 内存 {}",
                    p.name,
                    p.pid,
                    p.gpu_memory_bytes.map(fmt_bytes).unwrap_or_else(|| "-".into()),
                    fmt_bytes(p.memory_bytes)
                ),
            );
        }
    }
    kv(
        "服务",
        format!(
            "共 {} / 运行 {} / 停止 {} / 自动 {} / 手动 {} / 禁用 {}",
            st.services.total,
            st.services.running,
            st.services.stopped,
            st.services.auto_start,
            st.services.manual_start,
            st.services.disabled
        ),
    );
    kv(
        "计划任务",
        format!(
            "共 {} / 启用 {} / 运行中 {} / 禁用 {}",
            st.scheduled_tasks.total,
            st.scheduled_tasks.enabled,
            st.scheduled_tasks.running,
            st.scheduled_tasks.disabled
        ),
    );
    kv("启动项", format!("{} 个", st.startup_items.len()));
    for item in &st.startup_items {
        kv(
            "    ",
            format!(
                "{} = {} ({})",
                opt(item.name.clone()),
                opt(item.command.clone()),
                opt(item.location.clone())
            ),
        );
    }
    kv(
        "电源",
        format!(
            "{} / 电池 {} / 剩余 {}%",
            opt(st.power.ac_line_status.clone()),
            opt(st.power.battery_present),
            opt(st.power.battery_percent)
        ),
    );
    for d in &st.displays {
        kv(
            "显示",
            format!(
                "{} {} @{}Hz ({})",
                opt(d.name.clone()),
                opt(d.resolution.clone()),
                opt(d.refresh_rate_hz),
                opt(d.mode.clone())
            ),
        );
    }
    for a in &st.audio_devices {
        kv("音频设备", a);
    }
}

fn print_report(s: &Snapshot, filter: Option<&HashSet<String>>) {
    println!("══ 系统监控快照 ══");
    kv("采集时间", format!("{} (耗时 {:.1} ms)", s.collected_at, s.collect_duration_ms));
    kv(
        "系统",
        format!(
            "{} {} Build {} · 运行时长 {}",
            opt(s.activation.product_name.clone()),
            opt(s.activation.display_version.clone()),
            opt(s.activation.build.clone()),
            s.boot.uptime_human
        ),
    );
    let timings: Vec<String> = s
        .section_ms
        .iter()
        .map(|t| format!("{} {:.0}ms", t.name, t.ms))
        .collect();
    kv("各区块耗时", timings.join("  "));
    kv("静态区块", if s.static_refreshed { "本次已刷新" } else { "使用缓存" });
    kv(
        "权限",
        if s.elevated {
            "管理员（已提权）"
        } else {
            "普通用户（磁盘温度/磨损/SMART、TPM 等需管理员权限）"
        },
    );

    if want(filter, "hardware") {
        print_hardware(s);
    }
    if want(filter, "cpu") {
        print_cpu(s);
    }
    if want(filter, "memory") {
        print_memory(s);
    }
    if want(filter, "gpu") {
        print_gpu(s);
    }
    if want(filter, "disk") {
        print_disk(s);
    }
    if want(filter, "network") {
        print_network(s);
    }
    if want(filter, "thermal") {
        print_thermal(s);
    }
    if want(filter, "activation") {
        print_activation(s);
    }
    if want(filter, "boot") {
        print_boot(s);
    }
    if want(filter, "usage") {
        print_usage(s);
    }

    if !s.warnings.is_empty() {
        section("采集告警");
        for w in &s.warnings {
            println!("  · {w}");
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut mon = SysMon::new()?
        .with_top_n(args.top)
        .with_force_slmgr(args.slmgr)
        .with_static_ttl(args.static_ttl);
    let filter: Option<HashSet<String>> = args.sections.map(|v| {
        v.into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    });

    // 让 CPU 使用率有采样间隔（sysinfo 需要两次采样）
    std::thread::sleep(Duration::from_millis(300));

    let mut n: u32 = 0;
    loop {
        n += 1;
        let snap = mon.snapshot();
        if args.cleanup_dry_run {
            let plan = sysmon_core::panel::cleanup_scan_for_cli(
                &snap.usage.dynamic.all_processes,
                std::process::id(),
            );
            println!("{}", serde_json::to_string_pretty(&plan)?);
            break;
        }
        if args.json {
            println!("{}", serde_json::to_string_pretty(&snap)?);
        } else {
            print_report(&snap, filter.as_ref());
        }
        if n == 1 {
            if let Some(path) = &args.out {
                std::fs::write(path, serde_json::to_string_pretty(&snap)?)?;
            }
        }
        if args.watch <= 0.0 {
            break;
        }
        if args.count > 0 && n >= args.count {
            break;
        }
        std::thread::sleep(Duration::from_secs_f64(args.watch));
    }
    Ok(())
}
