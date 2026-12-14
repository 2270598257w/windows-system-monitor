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
    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Name, ProcessorFrequency, PercentofMaximumFrequency \
         FROM Win32_PerfRawData_Counters_ProcessorInformation WHERE Name = '_Total'",
    ) {
        perf.cpu_frequency_mhz = row_u64(&row, "ProcessorFrequency").filter(|v| *v > 0);
        perf.cpu_percent_of_max_frequency =
            row_u64(&row, "PercentofMaximumFrequency").filter(|v| *v > 0);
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
    }

    perf
}
