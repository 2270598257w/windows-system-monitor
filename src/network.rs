//! 网络：网卡流量与速率、IP/DNS/网关、TCP 连接与监听端口、UDP 端点。
//!
//! 流量统计优先使用 IP Helper `GetIfTable2` 的 64 位逐接口计数；WMI 原始性能计数器和
//! sysinfo 仅作为降级/补充。内部以 InterfaceIndex（其次 InterfaceGuid、连接名）区分网卡，
//! 避免相同适配器描述的双网卡互相覆盖。JSON 保留全部逻辑接口，合计只统计物理通道。

use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sysinfo::{Networks, System};

use crate::util::{
    NS_CIMV2, NS_STDCIMV2, NS_WMI, Wmi, row_bool, row_f64, row_list, row_str, row_u64,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NetInterface {
    /// IP Helper 的稳定接口索引；同描述的多块网卡也可据此区分。
    pub if_index: Option<u32>,
    /// 网络接口 GUID（大写、带花括号）。
    pub interface_guid: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub mac: Option<String>,
    pub ips: Vec<String>,
    pub status: Option<String>,
    pub is_physical: Option<bool>,
    pub is_virtual: Option<bool>,
    /// IP Helper 接口类型（6=以太网、71=Wi‑Fi、24=环回、131=隧道等）。
    pub if_type: Option<u32>,
    /// NDIS 物理介质类型（9/1=无线、14=802.3 有线等）。
    pub physical_medium: Option<i32>,
    pub access_type: Option<i32>,
    pub tunnel_type: Option<i32>,
    pub media_type: Option<String>,
    pub link_speed_bps: Option<u64>,
    pub mtu: Option<u64>,
    pub received_bytes: u64,
    pub transmitted_bytes: u64,
    pub received_packets: u64,
    pub transmitted_packets: u64,
    pub errors_on_received: u64,
    pub errors_on_transmitted: u64,
    pub rx_bytes_per_sec: f64,
    pub tx_bytes_per_sec: f64,
    pub dns_servers: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TcpConnection {
    pub local_address: Option<String>,
    pub local_port: Option<u64>,
    pub remote_address: Option<String>,
    pub remote_port: Option<u64>,
    pub state: Option<String>,
    pub pid: Option<u64>,
    pub process_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UdpEndpoint {
    pub local_address: Option<String>,
    pub local_port: Option<u64>,
    pub pid: Option<u64>,
    pub process_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NetworkInfo {
    pub hostname: Option<String>,
    pub interfaces: Vec<NetInterface>,
    pub total_received_bytes: u64,
    pub total_transmitted_bytes: u64,
    pub total_rx_bytes_per_sec: f64,
    pub total_tx_bytes_per_sec: f64,
    pub default_gateways: Vec<String>,
    pub dns_servers: Vec<String>,
    pub tcp_connections: Vec<TcpConnection>,
    pub tcp_state_counts: HashMap<String, usize>,
    pub listening_ports: Vec<TcpConnection>,
    pub udp_endpoints: Vec<UdpEndpoint>,
}

fn mac_to_string(mac: &sysinfo::MacAddr) -> String {
    mac.0
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn tcp_state(code: u64) -> String {
    match code {
        1 => "Closed",
        2 => "Listen",
        3 => "SynSent",
        4 => "SynReceived",
        5 => "Established",
        6 => "FinWait1",
        7 => "FinWait2",
        8 => "CloseWait",
        9 => "Closing",
        10 => "LastAck",
        11 => "TimeWait",
        12 => "DeleteTCB",
        // 未建立连接但已绑定本地端口的套接字（Get-NetTCPConnection 中的 Bound 状态）
        13 | 100 => "Bound",
        other => return format!("未知({other})"),
    }
    .to_string()
}

/// sysinfo 侧拿到的网卡元信息与计数器。
#[derive(Clone, Default)]
struct SysIface {
    mac: Option<String>,
    ips: Vec<String>,
    mtu: Option<u64>,
    rx: u64,
    tx: u64,
    rx_packets: u64,
    tx_packets: u64,
    rx_errors: u64,
    tx_errors: u64,
}

/// WMI `MSFT_NetAdapter` 侧的网卡元信息。
#[derive(Clone, Default)]
struct AdapterMeta {
    if_index: Option<u32>,
    interface_guid: Option<String>,
    description: Option<String>,
    status: Option<String>,
    mac: Option<String>,
    is_physical: Option<bool>,
    is_virtual: Option<bool>,
    link_speed_bps: Option<u64>,
}

/// IP Helper 的一行接口快照；字段只在本次采集内使用。
#[derive(Clone, Default)]
struct IfRow {
    if_index: u32,
    guid: String,
    alias: String,
    description: String,
    mac: Option<String>,
    mtu: u64,
    if_type: u32,
    physical_medium: i32,
    access_type: i32,
    tunnel_type: i32,
    oper_status: i32,
    transmit_speed: u64,
    receive_speed: u64,
    rx: u64,
    tx: u64,
    rx_packets: u64,
    tx_packets: u64,
    rx_errors: u64,
    tx_errors: u64,
}

#[cfg(windows)]
fn wide_cstr(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

#[cfg(windows)]
fn guid_string(g: &windows_sys::core::GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7]
    )
}

#[cfg(windows)]
fn ip_helper_interfaces() -> Vec<IfRow> {
    use windows_sys::Win32::Foundation::{NO_ERROR, WIN32_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, MIB_IF_TABLE2,
    };


    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        let rc: WIN32_ERROR = GetIfTable2(&mut table);
        if table.is_null() {
            return Vec::new();
        }
        // 只要返回了表就释放，包括 GetIfTable2 返回非零状态的异常路径。
        struct TableGuard(*mut core::ffi::c_void);
        impl Drop for TableGuard {
            fn drop(&mut self) {
                unsafe { FreeMibTable(self.0) };
            }
        }
        let _guard = TableGuard(table as *mut core::ffi::c_void);
        if rc != NO_ERROR {
            return Vec::new();
        }
        let count = (*table).NumEntries as usize;
        let first = (*table).Table.as_ptr();
        let mut rows = Vec::with_capacity(count);
        for i in 0..count {
            let r = &*first.add(i);
            let alias = wide_cstr(&r.Alias);
            let description = wide_cstr(&r.Description);
            if alias.is_empty() && description.is_empty() {
                continue;
            }
            let mac = if r.PhysicalAddressLength > 0
                && r.PhysicalAddressLength as usize <= r.PhysicalAddress.len()
            {
                Some(
                    r.PhysicalAddress[..r.PhysicalAddressLength as usize]
                        .iter()
                        .map(|b| format!("{b:02X}"))
                        .collect::<Vec<_>>()
                        .join(":"),
                )
            } else {
                None
            };
            rows.push(IfRow {
                if_index: r.InterfaceIndex,
                guid: guid_string(&r.InterfaceGuid),
                alias,
                description,
                mac,
                mtu: r.Mtu as u64,
                if_type: r.Type,
                physical_medium: r.PhysicalMediumType,
                access_type: r.AccessType,
                tunnel_type: r.TunnelType,
                oper_status: r.OperStatus,
                transmit_speed: r.TransmitLinkSpeed,
                receive_speed: r.ReceiveLinkSpeed,
                rx: r.InOctets,
                tx: r.OutOctets,
                rx_packets: r.InUcastPkts.saturating_add(r.InNUcastPkts),
                tx_packets: r.OutUcastPkts.saturating_add(r.OutNUcastPkts),
                rx_errors: r.InErrors,
                tx_errors: r.OutErrors,
            });
        }
        rows
    }
}

#[cfg(not(windows))]
fn ip_helper_interfaces() -> Vec<IfRow> {
    Vec::new()
}

/// 内部合并键：if_index 最可靠；缺失时才退回 GUID / 连接名。
fn interface_key(if_index: Option<u32>, guid: Option<&str>, name: &str) -> String {
    if let Some(index) = if_index.filter(|i| *i != 0) {
        format!("if:{index}")
    } else if let Some(guid) = guid.map(normalize_guid).filter(|g| !g.is_empty()) {
        format!("guid:{guid}")
    } else {
        format!("name:{}", name.trim().to_ascii_lowercase())
    }
}

fn normalize_guid(guid: &str) -> String {
    guid.trim().trim_matches(['{', '}']).to_ascii_uppercase()
}

/// 速率差分键必须跟随接口身份，而不是会重名/改名的描述。
fn rate_key(n: &NetInterface) -> String {
    interface_key(
        n.if_index,
        n.interface_guid.as_deref(),
        &n.name,
    )
}

fn status_from_row(row: &IfRow) -> Option<String> {
    // 1=Up，2=Down；5=Dormant。保留常见可读状态，未知值不伪造。
    match row.oper_status {
        1 => Some("Up".to_string()),
        2 => Some("Disconnected".to_string()),
        3 => Some("Testing".to_string()),
        4 => Some("Unknown".to_string()),
        5 => Some("Dormant".to_string()),
        6 => Some("NotPresent".to_string()),
        7 => Some("LowerLayerDown".to_string()),
        _ => None,
    }
}

/// 是否把该接口计入面板物理网络通道与合计。
///
/// 公开给面板复用。明确的虚拟/隧道/蓝牙等阻断优先；其次接受 IP Helper/WMI 的物理线索，
/// 最后才用常见无线/有线名称提示。无法确认身份的接口保持排除，避免虚拟流量污染合计。
pub fn is_physical_channel(n: &NetInterface) -> bool {
    if n.is_virtual == Some(true) {
        return false;
    }
    // NotPresent 是系统保留但未插入的占位适配器（如未连接的 “WLAN”），
    // 显示成物理通道会多出一条 0 B/s 的空行。
    if n.status.as_deref() == Some("NotPresent") {
        return false;
    }
    // 没插网线 / 未连接的适配器（Disconnected、LowerLayerDown）同样是永远 0 B/s 的空行，
    // 只展示真正在用的通道（Up / Dormant）；拿不到状态的接口保持原样，避免误杀。
    if !matches!(
        n.status.as_deref(),
        None | Some("Up") | Some("Dormant") | Some("Testing") | Some("Unknown")
    ) {
        return false;
    }
    let text = format!(
        "{} {}",
        n.name,
        n.description.as_deref().unwrap_or_default()
    )
    .to_ascii_lowercase();
    const BLOCK: [&str; 41] = [
        "vmware",
        "virtualbox",
        "hyper-v",
        "vethernet",
        "wsl",
        "loopback",
        "bluetooth",
        "vpn",
        "tap-",
        "tun-",
        "tunnel",
        "teredo",
        "isatap",
        "6to4",
        "tailscale",
        "zerotier",
        "raylink",
        "remote",
        "pppoe",
        "pptp",
        "l2tp",
        "wireguard",
        "openvpn",
        "nekoray",
        "clash",
        "mihomo",
        // NDIS 轻量过滤/调度/虚拟交换扩展会复制同一物理网卡的字节计数，必须排除，
        // 否则 GetIfTable2 合计会按过滤器数量翻数倍。
        "filter driver",
        "lightweight filter",
        "packet scheduler",
        "virtual switch extension",
        "wfp native",
        "wfp 802.3",
        "qos packet",
        "native wifi filter",
        "virtual wifi filter",
        "wi-fi direct",
        "wifi direct",
        "hosted network",
        "本地连接*",
        "内核调试",
        "kernel debug",
    ];
    if BLOCK.iter().any(|k| text.contains(k)) {
        return false;
    }
    if n.if_type == Some(24) // SOFTWARE_LOOPBACK
        || n.if_type == Some(131) // TUNNEL
        || n.if_type == Some(23) // PPP
        || n.tunnel_type.unwrap_or(0) != 0
        || n.access_type == Some(1)
    // NET_IF_ACCESS_LOOPBACK
    {
        return false;
    }
    if n.is_physical == Some(true) {
        return true;
    }
    if n.physical_medium == Some(9)
        || n.physical_medium == Some(1)
        || n.physical_medium == Some(14)
    {
        return true;
    }
    const PHYS_HINT: [&str; 12] = [
        "wi-fi",
        "wifi",
        "wlan",
        "wireless",
        "ethernet",
        "以太网",
        "realtek pcie",
        "intel(r) ethernet",
        "killer",
        "qualcomm atheros",
        "broadcom netxtreme",
        "intel(r) wi-fi",
    ];
    PHYS_HINT.iter().any(|k| text.contains(k))
}

/// 对逐接口快照求物理通道累计值；返回 (累计下行, 累计上行, 速率下行, 速率上行)。
pub fn physical_totals(interfaces: &[NetInterface]) -> (u64, u64, f64, f64) {
    interfaces
        .iter()
        .filter(|n| is_physical_channel(n))
        .fold((0, 0, 0.0, 0.0), |(rx, tx, drx, dtx), n| {
            (
                rx.saturating_add(n.received_bytes),
                tx.saturating_add(n.transmitted_bytes),
                drx + n.rx_bytes_per_sec.max(0.0),
                dtx + n.tx_bytes_per_sec.max(0.0),
            )
        })
}

/// 网络质量：无线信号强度与到网关 / 公网的连接延迟。
///
/// 延迟探测要等 TCP 握手（最多几百毫秒），所以只在后台线程里跑；
/// 实时快照只读取后台线程最近一次发布的结果，主采集循环不会被它卡住。
#[derive(Debug, Clone, Default, Serialize)]
pub struct NetQuality {
    /// 无线网卡接收信号强度（dBm，负值；约 -50 极好、-70 可用、-80 以下很差）。
    pub wifi_signal_dbm: Option<f64>,
    /// 到默认网关的 TCP 连接耗时（毫秒）；不可达时为空。
    pub gateway_latency_ms: Option<f64>,
    /// 到公网参考地址的 TCP 连接耗时（毫秒）；不可达时为空。
    pub internet_latency_ms: Option<f64>,
    /// 本次探测的时刻。
    #[serde(skip)]
    pub sampled_at: Option<Instant>,
}

/// Wi-Fi 信号强度（dBm）。
///
/// 直接调用 `wlanapi.dll`：不启动任何外部进程、不需要管理员权限，单次查询在微秒级。
/// `MSNdis_80211_ReceivedSignalStrength` 这个 WMI 类在部分新驱动上不暴露，只作兜底。
mod wlan {
    use std::ffi::c_void;

    type Handle = *mut c_void;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct InterfaceInfo {
        guid: Guid,
        description: [u16; 256],
        state: u32,
    }

    #[repr(C)]
    struct InterfaceInfoList {
        count: u32,
        index: u32,
        /// 柔性数组：实际有 `count` 个元素。
        interfaces: [InterfaceInfo; 1],
    }

    /// `wlan_intf_opcode_rssi`：返回 4 字节的有符号 dBm 值。
    const OPCODE_RSSI: i32 = 0x1000_0102;

    #[link(name = "wlanapi")]
    unsafe extern "system" {
        fn WlanOpenHandle(
            version: u32,
            reserved: *const c_void,
            negotiated: *mut u32,
            handle: *mut Handle,
        ) -> u32;
        fn WlanEnumInterfaces(
            handle: Handle,
            reserved: *const c_void,
            list: *mut *mut InterfaceInfoList,
        ) -> u32;
        fn WlanQueryInterface(
            handle: Handle,
            guid: *const Guid,
            opcode: i32,
            reserved: *const c_void,
            size: *mut u32,
            data: *mut *mut c_void,
            value_type: *mut i32,
        ) -> u32;
        fn WlanFreeMemory(mem: *mut c_void);
        fn WlanCloseHandle(handle: Handle, reserved: *const c_void) -> u32;
    }

    /// 当前已连接无线网卡里信号最强的那一个（dBm）；没有无线网卡或未连接时为空。
    pub fn rssi_dbm() -> Option<f64> {
        // SAFETY: 全部参数与结构体都按 wlanapi.h 的布局声明；
        // 返回的内存由 WlanFreeMemory 释放，指针在释放前都已判空。
        unsafe {
            let mut negotiated = 0u32;
            let mut handle: Handle = std::ptr::null_mut();
            if WlanOpenHandle(2, std::ptr::null(), &mut negotiated, &mut handle) != 0 {
                return None;
            }
            let mut list: *mut InterfaceInfoList = std::ptr::null_mut();
            if WlanEnumInterfaces(handle, std::ptr::null(), &mut list) != 0 || list.is_null() {
                WlanCloseHandle(handle, std::ptr::null());
                return None;
            }
            let count = (*list).count as usize;
            let base = std::ptr::addr_of!((*list).interfaces) as *const InterfaceInfo;
            let mut best: Option<i32> = None;
            for i in 0..count {
                let info = &*base.add(i);
                let mut size = 0u32;
                let mut data: *mut c_void = std::ptr::null_mut();
                let mut value_type = 0i32;
                let ok = WlanQueryInterface(
                    handle,
                    &info.guid,
                    OPCODE_RSSI,
                    std::ptr::null(),
                    &mut size,
                    &mut data,
                    &mut value_type,
                ) == 0
                    && !data.is_null()
                    && size >= 4;
                if ok {
                    let v = *(data as *const i32);
                    WlanFreeMemory(data);
                    // 未连接的接口返回 0 或正数，只有负值才是真实的 dBm。
                    if v < 0 {
                        best = Some(best.map_or(v, |b| b.max(v)));
                    }
                }
            }
            WlanFreeMemory(list as *mut c_void);
            WlanCloseHandle(handle, std::ptr::null());
            best.map(|v| v as f64)
        }
    }
}

/// 单次探测的等待上限：超时即视为不可达，不会一直挂着。
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);

/// 采集网络质量。慢且会阻塞，只适合在后台线程调用。
pub fn collect_quality(wmi: &mut Wmi) -> NetQuality {
    let mut q = NetQuality::default();

    q.wifi_signal_dbm = wlan::rssi_dbm();
    if q.wifi_signal_dbm.is_none() {
        // 兜底：老驱动走 WMI 类。
        if let Some(row) = wmi.row(
            NS_WMI,
            "SELECT Ndis80211ReceivedSignalStrength FROM MSNdis_80211_ReceivedSignalStrength",
        ) {
            q.wifi_signal_dbm = row_f64(&row, "Ndis80211ReceivedSignalStrength");
        }
    }

    // 默认网关：路由表里目的 0.0.0.0 的下一跳可能有好几个（多网卡同时在线），
    // 逐个试 53 / 80 端口，取最快的那条。
    let mut gateways: Vec<String> = Vec::new();
    for row in wmi.rows(
        NS_CIMV2,
        "SELECT NextHop FROM Win32_IP4RouteTable WHERE Destination = '0.0.0.0'",
    ) {
        if let Some(hop) = row_str(&row, "NextHop") {
            if !hop.is_empty() && hop != "0.0.0.0" && !gateways.contains(&hop) {
                gateways.push(hop);
            }
        }
    }
    for hop in &gateways {
        for port in [53, 80] {
            if let Some(ms) = probe_latency_ms(&format!("{hop}:{port}")) {
                q.gateway_latency_ms = Some(q.gateway_latency_ms.map_or(ms, |cur| cur.min(ms)));
                break;
            }
        }
    }

    // 公网参考：不同网络下能通的外网地址不一样，依次试到通为止。
    for target in [
        "223.5.5.5:443",
        "119.29.29.29:443",
        "8.8.8.8:443",
        "1.1.1.1:443",
    ] {
        if let Some(ms) = probe_latency_ms(target) {
            q.internet_latency_ms = Some(ms);
            break;
        }
    }

    q.sampled_at = Some(Instant::now());
    q
}

/// 建立一次 TCP 连接并返回耗时（毫秒）；失败或超时返回空。
fn probe_latency_ms(addr: &str) -> Option<f64> {
    let sock: SocketAddr = addr.parse().ok()?;
    let start = Instant::now();
    match TcpStream::connect_timeout(&sock, PROBE_TIMEOUT) {
        Ok(_) => Some(start.elapsed().as_secs_f64() * 1000.0),
        Err(_) => None,
    }
}

pub fn collect(
    networks: &Networks,
    process_names: &HashMap<u32, String>,
    prev: &mut HashMap<String, (u64, u64)>,
    elapsed_secs: f64,
    wmi: &mut Wmi,
    fast: bool,
    // 是否刷新 TCP / UDP 连接表（和网卡元信息错开，避免一次撞上两组慢查询）。
    refresh_conns: bool,
    base: Option<&NetworkInfo>,
) -> NetworkInfo {
    let mut info = NetworkInfo {
        hostname: System::host_name().ok(),
        ..Default::default()
    };
    let elapsed = if elapsed_secs > 0.0 { elapsed_secs } else { 1.0 };

    // ---- sysinfo：元信息 + 计数器（仅作兜底） ----
    // Windows 上 sysinfo 的 key 是 Alias；保留连接名索引，供 IP Helper/WMI 按名补齐 IP。
    let mut sys_by_name: HashMap<String, SysIface> = HashMap::new();
    for (name_os, data) in networks.iter() {
        let name = name_os.to_string_lossy().to_string();
        sys_by_name.insert(
            name.to_ascii_lowercase(),
            SysIface {
                mac: Some(mac_to_string(&data.mac_address())),
                ips: data
                    .ip_networks()
                    .iter()
                    .map(|n| format!("{}/{}", n.addr, n.prefix))
                    .collect(),
                mtu: Some(data.mtu()),
                rx: data.total_received(),
                tx: data.total_transmitted(),
                rx_packets: data.total_packets_received(),
                tx_packets: data.total_packets_transmitted(),
                rx_errors: data.total_errors_on_received(),
                tx_errors: data.total_errors_on_transmitted(),
            },
        );
    }

    // ---- IP Helper：首选的逐接口枚举和 64 位计数 ----
    let ip_rows = ip_helper_interfaces();
    let mut order: Vec<String> = Vec::new();
    let mut display: HashMap<String, String> = HashMap::new();
    let mut ip_by_key: HashMap<String, IfRow> = HashMap::new();
    let mut ip_key_by_alias: HashMap<String, String> = HashMap::new();
    for row in ip_rows {
        let key = interface_key(Some(row.if_index), Some(&row.guid), &row.alias);
        if row.if_index != 0 {
            ip_key_by_alias.insert(row.alias.to_ascii_lowercase(), key.clone());
        }
        if !display.contains_key(&key) {
            order.push(key.clone());
            display.insert(key.clone(), row.alias.clone());
        }
        ip_by_key.insert(key, row);
    }

    // ---- WMI MSFT_NetAdapter：按 InterfaceIndex/GUID/Name 补充元信息 ----
    // 描述只在全机唯一时用于 PerfRawData 映射；空字符串表示同描述有多个接口。
    let mut desc_to_key: HashMap<String, String> = HashMap::new();
    let mut meta: HashMap<String, AdapterMeta> = HashMap::new();
    let mut meta_by_name: HashMap<String, AdapterMeta> = HashMap::new();
    let reuse = fast && base.is_some();
    let mut remember_desc = |desc: &Option<String>, key: &str| {
        if let Some(d) = desc {
            let d = d.to_ascii_lowercase();
            match desc_to_key.get(&d) {
                Some(old) if old != key => {
                    desc_to_key.insert(d, String::new());
                }
                None => {
                    desc_to_key.insert(d, key.to_string());
                }
                _ => {}
            }
        }
    };
    if let (true, Some(b)) = (reuse, base) {
        // 快速刷新只复用慢变元信息，计数器仍每帧重新读取。
        for i in &b.interfaces {
            let m = AdapterMeta {
                if_index: i.if_index,
                interface_guid: i.interface_guid.clone(),
                description: i.description.clone(),
                status: i.status.clone(),
                mac: i.mac.clone(),
                is_physical: i.is_physical,
                is_virtual: i.is_virtual,
                link_speed_bps: i.link_speed_bps,
            };
            let key = interface_key(i.if_index, i.interface_guid.as_deref(), &i.name);
            if !display.contains_key(&key) {
                order.push(key.clone());
                display.insert(key.clone(), i.name.clone());
            }
            remember_desc(&m.description, &key);
            meta.insert(key, m.clone());
            meta_by_name.insert(i.name.to_ascii_lowercase(), m.clone());
        }
    } else {
        for row in wmi.rows(
            NS_STDCIMV2,
            "SELECT Name, InterfaceName, InterfaceDescription, InterfaceIndex, InterfaceGuid, \
             Status, State, ConnectorPresent, Virtual, NetworkAddresses, Speed, ReceiveLinkSpeed \
             FROM MSFT_NetAdapter",
        ) {
            let name = row_str(&row, "Name");
            let iface_name = row_str(&row, "InterfaceName");
            let desc = row_str(&row, "InterfaceDescription");
            let if_index = row_u64(&row, "InterfaceIndex")
                .and_then(|i| u32::try_from(i).ok())
                .filter(|i| *i != 0);
            let guid = row_str(&row, "InterfaceGuid");
            let alias = name.clone().or_else(|| iface_name.clone());
            let m = AdapterMeta {
                if_index,
                interface_guid: guid.clone(),
                description: desc.clone(),
                status: row_str(&row, "State").or_else(|| row_str(&row, "Status")),
                mac: row_str(&row, "NetworkAddresses"),
                is_physical: row_bool(&row, "ConnectorPresent"),
                is_virtual: row_bool(&row, "Virtual"),
                link_speed_bps: row_u64(&row, "Speed")
                    .or_else(|| row_u64(&row, "ReceiveLinkSpeed")),
            };
            let alias_lower = alias.as_deref().unwrap_or("").to_ascii_lowercase();
            let key = if let Some(key) = if_index.map(|i| format!("if:{i}")) {
                key
            } else if let Some(g) = guid.as_deref().map(normalize_guid).filter(|g| !g.is_empty()) {
                format!("guid:{g}")
            } else if let Some(key) = ip_key_by_alias.get(&alias_lower) {
                key.clone()
            } else {
                format!("name:{alias_lower}")
            };
            if let Some(alias_name) = &alias {
                if !display.values().any(|n| n.eq_ignore_ascii_case(alias_name)) {
                    order.push(key.clone());
                    display.insert(key.clone(), alias_name.clone());
                }
            }
            remember_desc(&desc, &key);
            meta.entry(key).or_insert_with(|| m.clone());
            for alias_name in [name, iface_name].into_iter().flatten() {
                meta_by_name.insert(alias_name.to_ascii_lowercase(), m.clone());
            }
        }
    }
    drop(remember_desc);

    // ---- WMI PerfRawData 降级：描述不唯一时不猜测分配，避免双同描述网卡串数据 ----
    let mut wmi_counters: HashMap<String, (u64, u64)> = HashMap::new();
    for row in wmi.rows(
        NS_CIMV2,
        "SELECT Name, BytesReceivedPersec, BytesSentPersec \
         FROM Win32_PerfRawData_Tcpip_NetworkInterface",
    ) {
        let Some(raw_name) = row_str(&row, "Name") else {
            continue;
        };
        let desc_key = raw_name.to_ascii_lowercase();
        let rx = row_u64(&row, "BytesReceivedPersec").unwrap_or(0);
        let tx = row_u64(&row, "BytesSentPersec").unwrap_or(0);
        let mapped_key = desc_to_key.get(&desc_key).filter(|key| !key.is_empty());
        if let Some(key) = mapped_key {
            // IP Helper 已提供该接口的 64 位计数，绝不混用/重复选择。
            if !ip_by_key.contains_key(key) {
                wmi_counters.insert(key.clone(), (rx, tx));
            }
        } else if !desc_to_key.contains_key(&desc_key) {
            // IP Helper 枚举成功时，未识别的 PerfRawData 实例不再新增一个可能重复的接口。
            if !ip_by_key.is_empty() {
                continue;
            }
            // IP Helper 整体不可用时才保留旧行为，以原始实例名作为独立降级接口。
            let name = raw_name.clone();
            let name_key = name.to_ascii_lowercase();
            if ip_key_by_alias.contains_key(&name_key) {
                continue;
            }
            let key = format!("name:{name_key}");
            wmi_counters.insert(key.clone(), (rx, tx));
            if !display.contains_key(&key) {
                order.push(key.clone());
                display.insert(key, name);
            }
        }
    }

    // 无 IP Helper 行时，sysinfo 中未被 WMI 覆盖的接口仍需进入列表。
    for (name, _) in &sys_by_name {
        let already = ip_key_by_alias.contains_key(name)
            || meta_by_name.contains_key(name)
            || order.iter().any(|k| {
                display
                    .get(k)
                    .map(|n| n.to_ascii_lowercase() == *name)
                    .unwrap_or(false)
            });
        if !already {
            let key = format!("name:{name}");
            if !display.contains_key(&key) {
                order.push(key.clone());
                display.insert(key, name.clone());
            }
        }
    }

    // ---- WMI IPv4 地址（覆盖 sysinfo 看不到的网卡） ----
    let mut wmi_ips: HashMap<String, Vec<String>> = HashMap::new();
    if reuse {
        if let Some(b) = base {
            for i in &b.interfaces {
                wmi_ips.insert(i.name.to_ascii_lowercase(), i.ips.clone());
            }
        }
    } else {
        for row in wmi.rows(
            NS_STDCIMV2,
            "SELECT InterfaceAlias, IPAddress, PrefixLength FROM MSFT_NetIPAddress \
             WHERE AddressFamily = 2",
        ) {
            let (Some(alias), Some(ip)) =
                (row_str(&row, "InterfaceAlias"), row_str(&row, "IPAddress"))
            else {
                continue;
            };
            let prefix = row_u64(&row, "PrefixLength").unwrap_or(0);
            wmi_ips
                .entry(alias.to_ascii_lowercase())
                .or_default()
                .push(format!("{ip}/{prefix}"));
        }
    }

    // ---- 合并：每个网卡只取一个计数来源，避免重复累加 ----
    let mut interfaces: Vec<NetInterface> = Vec::new();
    for key in &order {
        let ip = ip_by_key.get(key);
        let fallback_name = display.get(key).cloned().unwrap_or_else(|| key.clone());
        let name = ip
            .filter(|r| !r.alias.is_empty())
            .map(|r| r.alias.clone())
            .unwrap_or(fallback_name);
        let name_lower = name.to_ascii_lowercase();
        let sys = sys_by_name.get(&name_lower);
        let m = meta
            .get(key)
            .or_else(|| meta_by_name.get(&name_lower));

        // 优先级：IP Helper > 唯一描述映射的 PerfRawData > sysinfo。
        // 没有计数但确由 WMI/IP 枚举出的接口仍以 0 保留，保证 JSON 逐接口完整。
        let (rx, tx) = if let Some(ip) = ip {
            (ip.rx, ip.tx)
        } else if let Some((rx, tx)) = wmi_counters.get(key) {
            (*rx, *tx)
        } else if let Some(sys) = sys {
            (sys.rx, sys.tx)
        } else {
            (0, 0)
        };

        let if_index = ip
            .map(|r| r.if_index)
            .filter(|i| *i != 0)
            .or_else(|| m.and_then(|m| m.if_index));
        let interface_guid = ip
            .map(|r| r.guid.clone())
            .filter(|g| !g.trim_matches(['{', '}']).trim().is_empty())
            .or_else(|| m.and_then(|m| m.interface_guid.clone()));
        let mut iface = NetInterface {
            if_index,
            interface_guid,
            name,
            description: m
                .and_then(|m| m.description.clone())
                .or_else(|| ip.map(|r| r.description.clone()).filter(|d| !d.is_empty())),
            mac: sys
                .and_then(|s| s.mac.clone())
                .or_else(|| ip.and_then(|r| r.mac.clone()))
                .or_else(|| m.and_then(|m| m.mac.clone())),
            ips: sys.map(|s| s.ips.clone()).unwrap_or_default(),
            // 状态优先用 IP Helper 的 OperStatus（干净的 Up / Disconnected）；
            // WMI 的 State 在部分驱动上是数字字符串（"2"），不能直接当状态用。
            status: ip
                .and_then(status_from_row)
                .or_else(|| m.and_then(|m| m.status.clone())),
            is_physical: m.and_then(|m| m.is_physical),
            is_virtual: m.and_then(|m| m.is_virtual),
            if_type: ip.map(|r| r.if_type),
            physical_medium: ip.map(|r| r.physical_medium),
            access_type: ip.map(|r| r.access_type),
            tunnel_type: ip.map(|r| r.tunnel_type),
            link_speed_bps: m
                .and_then(|m| m.link_speed_bps)
                .or_else(|| {
                    ip.map(|r| r.receive_speed.max(r.transmit_speed))
                        .filter(|speed| *speed > 0)
                }),
            mtu: ip.map(|r| r.mtu).filter(|mtu| *mtu > 0)
                .or_else(|| sys.and_then(|s| s.mtu)),
            received_bytes: rx,
            transmitted_bytes: tx,
            received_packets: ip
                .map(|r| r.rx_packets)
                .or_else(|| sys.map(|s| s.rx_packets))
                .unwrap_or(0),
            transmitted_packets: ip
                .map(|r| r.tx_packets)
                .or_else(|| sys.map(|s| s.tx_packets))
                .unwrap_or(0),
            errors_on_received: ip
                .map(|r| r.rx_errors)
                .or_else(|| sys.map(|s| s.rx_errors))
                .unwrap_or(0),
            errors_on_transmitted: ip
                .map(|r| r.tx_errors)
                .or_else(|| sys.map(|s| s.tx_errors))
                .unwrap_or(0),
            ..Default::default()
        };
        if let Some(extra) = wmi_ips.get(&name_lower) {
            for ip in extra {
                if !iface.ips.contains(ip) {
                    iface.ips.push(ip.clone());
                }
            }
        }

        let stable_rate_key = rate_key(&iface);
        let (prev_rx, prev_tx) = prev
            .insert(stable_rate_key, (rx, tx))
            .unwrap_or((rx, tx));
        iface.rx_bytes_per_sec = rx.saturating_sub(prev_rx) as f64 / elapsed;
        iface.tx_bytes_per_sec = tx.saturating_sub(prev_tx) as f64 / elapsed;
        interfaces.push(iface);
    }

    // 清理已消失接口的旧差分记录，避免 prev 随重启/插拔无限增长。
    let active_rate_keys: std::collections::HashSet<String> =
        interfaces.iter().map(rate_key).collect();
    prev.retain(|key, _| active_rate_keys.contains(key));

    info.interfaces = interfaces;

    // ---- 网卡元信息 / DNS / 网关：快速刷新时复用上一次完整采集 ----
    if reuse {
        if let Some(b) = base {
            info.dns_servers = b.dns_servers.clone();
            info.default_gateways = b.default_gateways.clone();
            let dns_by_name: HashMap<String, Vec<String>> = b
                .interfaces
                .iter()
                .map(|i| (i.name.to_ascii_lowercase(), i.dns_servers.clone()))
                .collect();
            for i in info.interfaces.iter_mut() {
                if let Some(servers) = dns_by_name.get(&i.name.to_ascii_lowercase()) {
                    i.dns_servers = servers.clone();
                }
            }
        }
    } else {
        // Win32_NetworkAdapter 补充链路速率、媒体类型（按连接名对齐）
        for row in wmi.rows(
            NS_CIMV2,
            "SELECT NetConnectionID, Name, MACAddress, Speed, AdapterType, PhysicalAdapter \
             FROM Win32_NetworkAdapter WHERE NetEnabled = True",
        ) {
            let Some(conn_id) = row_str(&row, "NetConnectionID") else {
                continue;
            };
            let Some(iface) = info.interfaces.iter_mut().find(|i| i.name == conn_id) else {
                continue;
            };
            if iface.description.is_none() {
                iface.description = row_str(&row, "Name");
            }
            if iface.link_speed_bps.is_none() {
                iface.link_speed_bps = row_u64(&row, "Speed");
            }
            if iface.media_type.is_none() {
                iface.media_type = row_str(&row, "AdapterType");
            }
            if iface.is_physical.is_none() {
                iface.is_physical = row_bool(&row, "PhysicalAdapter");
            }
        }

        for row in wmi.rows(
            NS_STDCIMV2,
            "SELECT InterfaceAlias, ServerAddresses FROM MSFT_DNSClientServerAddress",
        ) {
            let alias = row_str(&row, "InterfaceAlias");
            let servers = row_list(&row, "ServerAddresses");
            for s in &servers {
                if !info.dns_servers.contains(s) {
                    info.dns_servers.push(s.clone());
                }
            }
            if let Some(alias) = alias {
                if let Some(iface) = info.interfaces.iter_mut().find(|i| i.name == alias) {
                    iface.dns_servers = servers;
                }
            }
        }

        for row in wmi.rows(
            NS_STDCIMV2,
            "SELECT NextHop, InterfaceAlias FROM MSFT_NetRoute WHERE DestinationPrefix = '0.0.0.0/0'",
        ) {
            if let Some(gw) = row_str(&row, "NextHop") {
                if !info.default_gateways.contains(&gw) {
                    info.default_gateways.push(gw);
                }
            }
        }
    }

    // 元信息补齐后再统一计算，确保 PhysicalAdapter 等补充字段也参与判定。
    let (total_rx, total_tx, total_rx_rate, total_tx_rate) =
        physical_totals(&info.interfaces);
    info.total_received_bytes = total_rx;
    info.total_transmitted_bytes = total_tx;
    info.total_rx_bytes_per_sec = total_rx_rate;
    info.total_tx_bytes_per_sec = total_tx_rate;

    // ---- TCP / UDP 连接：和元信息错开刷新，没轮到时复用上一次的结果 ----
    if !refresh_conns && base.is_some() {
        if let Some(b) = base {
            info.tcp_connections = b.tcp_connections.clone();
            info.tcp_state_counts = b.tcp_state_counts.clone();
            info.listening_ports = b.listening_ports.clone();
            info.udp_endpoints = b.udp_endpoints.clone();
        }
        return info;
    }

    // ---- TCP 连接 ----
    for row in wmi.rows(
        NS_STDCIMV2,
        "SELECT LocalAddress, LocalPort, RemoteAddress, RemotePort, State, OwningProcess \
         FROM MSFT_NetTCPConnection",
    ) {
        let pid = row_u64(&row, "OwningProcess");
        let conn = TcpConnection {
            local_address: row_str(&row, "LocalAddress"),
            local_port: row_u64(&row, "LocalPort"),
            remote_address: row_str(&row, "RemoteAddress"),
            remote_port: row_u64(&row, "RemotePort"),
            state: row_u64(&row, "State").map(tcp_state),
            pid,
            process_name: pid.and_then(|p| process_names.get(&(p as u32)).cloned()),
        };
        if let Some(state) = &conn.state {
            *info.tcp_state_counts.entry(state.clone()).or_insert(0) += 1;
        }
        if conn.state.as_deref() == Some("Listen") {
            info.listening_ports.push(conn.clone());
        }
        info.tcp_connections.push(conn);
    }
    info.listening_ports
        .sort_by_key(|c| c.local_port.unwrap_or(0));

    // ---- UDP 端点 ----
    for row in wmi.rows(
        NS_STDCIMV2,
        "SELECT LocalAddress, LocalPort, OwningProcess FROM MSFT_NetUDPEndpoint",
    ) {
        let pid = row_u64(&row, "OwningProcess");
        info.udp_endpoints.push(UdpEndpoint {
            local_address: row_str(&row, "LocalAddress"),
            local_port: row_u64(&row, "LocalPort"),
            pid,
            process_name: pid.and_then(|p| process_names.get(&(p as u32)).cloned()),
        });
    }

    info
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(name: &str, description: &str) -> NetInterface {
        NetInterface {
            name: name.to_string(),
            description: Some(description.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn physical_totals_exclude_virtual_vpn_and_tunnel() {
        let mut wifi = adapter("WLAN", "RZ616 Wi-Fi 6E");
        wifi.if_index = Some(8);
        wifi.received_bytes = 100;
        wifi.transmitted_bytes = 20;
        wifi.rx_bytes_per_sec = 10.0;
        wifi.tx_bytes_per_sec = 2.0;

        let mut ethernet = adapter("以太网", "Realtek PCIe 2.5GbE");
        ethernet.if_index = Some(10);
        ethernet.received_bytes = 200;
        ethernet.transmitted_bytes = 30;
        ethernet.rx_bytes_per_sec = 20.0;
        ethernet.tx_bytes_per_sec = 3.0;

        let mut wsl = adapter("vEthernet (WSL)", "Hyper-V Virtual Ethernet Adapter");
        wsl.is_virtual = Some(true);
        wsl.received_bytes = 9_000;
        wsl.rx_bytes_per_sec = 900.0;

        let mut vpn = adapter("VPN", "Example VPN Tunnel");
        vpn.received_bytes = 8_000;
        vpn.rx_bytes_per_sec = 800.0;

        let mut tunnel = adapter("isatap.local", "Microsoft ISATAP Adapter");
        tunnel.if_type = Some(131);
        tunnel.received_bytes = 7_000;

        let interfaces = vec![wifi, ethernet, wsl, vpn, tunnel];
        assert!(is_physical_channel(&interfaces[0]));
        assert!(is_physical_channel(&interfaces[1]));
        assert!(!is_physical_channel(&interfaces[2]));
        assert!(!is_physical_channel(&interfaces[3]));
        assert!(!is_physical_channel(&interfaces[4]));
        assert_eq!(physical_totals(&interfaces), (300, 50, 30.0, 5.0));
    }

    #[test]
    fn legacy_json_deserializes_with_identity_defaults() {
        let old = r#"{"name":"WLAN","received_bytes":42}"#;
        let parsed: NetInterface = serde_json::from_str(old).expect("legacy interface JSON");
        assert_eq!(parsed.if_index, None);
        assert_eq!(parsed.interface_guid, None);
        assert_eq!(parsed.received_bytes, 42);
        assert_eq!(parsed.transmitted_bytes, 0);
    }
}
