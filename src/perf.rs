//! 系统性能计数器（原始值 + 由相邻快照计算的速率）。
//!
//! 使用 `Win32_PerfRawData_*` 而不是 `PerfFormattedData`：后者每次查询都要采样约 1 秒，
//! 原始计数器则是一次性读取，速率由采集器用相邻两次快照的差值计算。

use serde::Serialize;

use crate::util::{NS_CIMV2, Wmi, row_u64};

#[derive(Debug, Clone, Default, Serialize)]
pub struct PerfCounters {
    pub processor_queue_length: Option<u64>,
    pub processes: Option<u64>,
    pub threads: Option<u64>,
    pub system_up_time_seconds: Option<u64>,
    pub context_switches_total: Option<u64>,
    pub system_calls_total: Option<u64>,
    pub context_switches_per_sec: Option<f64>,
    pub system_calls_per_sec: Option<f64>,
    /// 处理器基准频率（MHz），来自 `ProcessorFrequency`。
    pub cpu_frequency_mhz: Option<u64>,
    /// 当前频率占最大频率的百分比（100 = 满频，超频 / 加速时会大于 100）。
    pub cpu_percent_of_max_frequency: Option<u64>,
    /// 处理器花在 DPC（延迟过程调用）上的时间占比。
    /// 驱动处理慢的直接证据：鼠标键盘发涩、音频爆音多数来自这里，而 CPU 总占用可能并不高。
    pub dpc_time_percent: Option<f64>,
    /// 处理器花在硬件中断上的时间占比；持续偏高说明中断风暴（网卡 / 存储驱动常见）。
    pub interrupt_time_percent: Option<f64>,
    /// TCPv4 每秒重传报文段数。
    pub tcp_retransmits_per_sec: Option<f64>,
    /// TCPv4 重传率（重传 / 已发送，0~1）；网络"慢"的核心指标，带宽占满时也可能很低。
    pub tcp_retransmit_ratio: Option<f64>,

    /// 上一次的原始累计值（不输出），用来和本次快照做差分。
    #[serde(skip)]
    pub raw: PerfRaw,
}

/// 需要做差分的原始累计计数器（单位由各计数器自述，时间戳为 100ns）。
#[derive(Debug, Clone, Default)]
pub struct PerfRaw {
    dpc_time: Option<u64>,
    interrupt_time: Option<u64>,
    /// 采样时间戳（100ns），与 dpc / interrupt 同一时钟。
    timestamp: Option<u64>,
    tcp_retransmitted: Option<u64>,
    tcp_segments_sent: Option<u64>,
}

pub fn collect(wmi: &mut Wmi, prev: Option<&PerfCounters>, elapsed_secs: f64) -> PerfCounters {
    let mut perf = PerfCounters::default();
    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT ProcessorQueueLength, ContextSwitchesPersec, SystemCallsPersec, Processes, \
         Threads, SystemUpTime FROM Win32_PerfRawData_PerfOS_System",
    ) {
        perf.processor_queue_length = row_u64(&row, "ProcessorQueueLength");
        perf.processes = row_u64(&row, "Processes");
        perf.threads = row_u64(&row, "Threads");
        perf.system_up_time_seconds = row_u64(&row, "SystemUpTime");
        perf.context_switches_total = row_u64(&row, "ContextSwitchesPersec");
        perf.system_calls_total = row_u64(&row, "SystemCallsPersec");
    }

    // 实时频率：WMI 的 Win32_Processor.CurrentClockSpeed 只给基准频率，
    // 性能计数器里的"占最大频率百分比"才能反映当前的加速 / 降频状态。
    // DPC / 中断时间与它同属一个类，顺带取回，不额外发查询。
    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Name, ProcessorFrequency, PercentofMaximumFrequency, PercentDPCTime, \
         PercentInterruptTime, Timestamp_PerfTime \
         FROM Win32_PerfRawData_Counters_ProcessorInformation WHERE Name = '_Total'",
    ) {
        perf.cpu_frequency_mhz = row_u64(&row, "ProcessorFrequency").filter(|v| *v > 0);
        perf.cpu_percent_of_max_frequency =
            row_u64(&row, "PercentofMaximumFrequency").filter(|v| *v > 0);
        perf.raw.dpc_time = row_u64(&row, "PercentDPCTime");
        perf.raw.interrupt_time = row_u64(&row, "PercentInterruptTime");
        perf.raw.timestamp = row_u64(&row, "Timestamp_PerfTime");
    }

    // TCP 重传：网络"慢"和"卡"的核心指标（带宽没占满也可能慢）。
    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT SegmentsRetransmittedPerSec, SegmentsSentPersec \
         FROM Win32_PerfRawData_Tcpip_TCPv4",
    ) {
        perf.raw.tcp_retransmitted = row_u64(&row, "SegmentsRetransmittedPerSec");
        perf.raw.tcp_segments_sent = row_u64(&row, "SegmentsSentPersec");
    }

    if let Some(p) = prev {
        let elapsed = if elapsed_secs > 0.0 { elapsed_secs } else { 1.0 };
        if let (Some(now), Some(old)) = (perf.context_switches_total, p.context_switches_total) {
            if now >= old {
                perf.context_switches_per_sec = Some((now - old) as f64 / elapsed);
            }
        }
        if let (Some(now), Some(old)) = (perf.system_calls_total, p.system_calls_total) {
            if now >= old {
                perf.system_calls_per_sec = Some((now - old) as f64 / elapsed);
            }
        }
        // 占比类计数器：两次采样之间的时间差作分母，与真实间隔无关（避免定时器抖动放大误差）。
        let span = match (perf.raw.timestamp, p.raw.timestamp) {
            (Some(now), Some(old)) if now > old => Some(now - old),
            _ => None,
        };
        if let Some(span) = span {
            let share = |now: Option<u64>, old: Option<u64>| -> Option<f64> {
                match (now, old) {
                    (Some(now), Some(old)) if now >= old => {
                        Some((now - old) as f64 * 100.0 / span as f64)
                    }
                    _ => None,
                }
            };
            perf.dpc_time_percent = share(perf.raw.dpc_time, p.raw.dpc_time);
            perf.interrupt_time_percent = share(perf.raw.interrupt_time, p.raw.interrupt_time);
        }
        let delta = |now: Option<u64>, old: Option<u64>| -> Option<u64> {
            match (now, old) {
                (Some(now), Some(old)) if now >= old => Some(now - old),
                _ => None,
            }
        };
        if let Some(retrans) = delta(perf.raw.tcp_retransmitted, p.raw.tcp_retransmitted) {
            perf.tcp_retransmits_per_sec = Some(retrans as f64 / elapsed);
            if let Some(sent) = delta(perf.raw.tcp_segments_sent, p.raw.tcp_segments_sent) {
                if sent > 0 {
                    perf.tcp_retransmit_ratio = Some(retrans as f64 / sent as f64);
                }
            }
        }
    }

    perf
}
