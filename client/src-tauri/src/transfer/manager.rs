//! 传输连接管理器
//!
//! 负责把整条同步链路接通：
//! - 在 `listen_port` 上监听入站 WebSocket（作为 SPAKE2 应答方）
//! - 发现对端后，**仅当对端已配对**才自动重连（作为 SPAKE2 发起方，用缓存的
//!   link secret 静默握手）。未配对对端不会自动连接，需用户在前端手动发起「配对」。
//! - 配对口令统一取自设置中的「预留配对码」（两端必须相同，不再每次随机生成）：
//!   局域网发现设备点「配对」、手动地址点「配对」、以及手动地址监控的兜底直连，
//!   都以此静态码作为 SPAKE2 口令完成首配对。
//! - 配对流程：一方在「局域网发现的设备」或「手动连接地址」中点击「配对」，
//!   本端作为发起方用静态码连接对端；对端作为应答方也以同一静态码回应。双方先
//!   交换 Hello（含身份/公钥），再跑 SPAKE2 握手派生会话密钥，并以 HMAC 校验确认
//!   两端使用同一口令；校验通过后把对端登记为「已配对」。
//! - 配对成功后双方各自派生同一个高熵 **link secret**（由会话密钥派生，不复用
//!   用户设置的配对码），持久化到系统密钥链。此后重连一律用它当 SPAKE2 口令，
//!   **重启也不需要再配对**。
//! - 一个后台监控任务周期性巡检：凡是「已配对 + 已被发现 + 未连接」的对端，
//!   立即发起重连。不依赖 mDNS 事件时序，因此进程重启、对端重启、网络抖动后
//!   都能自愈。
//! - 用 AES-GCM 加密通道传输剪贴板同步包（`SyncEnvelope`）。

use parking_lot::Mutex;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// 本机作为发送方最多留存多少条「待对端拉取」的传输（每条含全部原文件绝对路径）。
/// 超出即按插入顺序淘汰最早的一条——这些登记项只在内存，留多了没必要，
/// 且原文件随时可能已被删除/移动，过老的登记基本不会被拉取。
const MAX_ACTIVE_OFFERS: usize = 3;
/// 本机作为接收方最多留存多少条「待拉取」清单。超出即淘汰最早的一条，
/// 避免长期不拉取时清单无限增长、界面堆满过期条目。
const MAX_PENDING_OFFERS: usize = 3;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};

/// 当前 unix 毫秒时间戳（前端按它做「最新在上」排序）。
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Listener, Manager};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::clipboard::types::{ClipboardContent, DeviceId, FileMeta, SyncMark};
use crate::clipboard::ClipboardProvider;
use crate::config::settings::ManualAddress;
use crate::crypto::aead::{decrypt, encrypt};
use crate::crypto::kdf::{derive_session_keys, split_keys};
use crate::crypto::pake::{start_initiator, start_responder};
use crate::device::identity::DeviceIdentity;
use crate::device::registry::{PairedDevice, TrustLevel};
use crate::discovery::DiscoveredPeer;
use crate::sync::engine::{SyncEngine, SyncEvent};
use crate::transfer::websocket::{
    ConfigFrame, FileChunkResponsePayload, FileFrame, MessageFrame, MessageType,
};
use crate::AppState;
use std::path::PathBuf;

/// 手动配对（发起方）的最大尝试次数，每次间隔 5 秒。
const MAX_PAIRING_ATTEMPTS: u32 = 24;

/// 口令确认标签的域分隔串，避免该 HMAC 与其它用途的 MAC 混淆。
const VERIFY_CONTEXT: &[u8] = b"clipsync-verify-v1";

/// 应答方配对握手的失败限速阈值与封禁时长（指数退避）。
///
/// 应答方使用**常驻**配对码。SPAKE2 只保证「每次协议运行只暴露一次可验证信息」
/// 这一层——前提是实现本身不给攻击者离线 oracle（见握手处「有序确认」注释）。
/// 即便如此，攻击者仍可反复建连做**在线**试探，因此这里按来源限速：
/// 连续失败达阈值即封禁，时长逐次翻倍（30s→…→900s 封顶），成功即清零。
const PAIRING_MAX_FAILS: u32 = 5;
const PAIRING_BASE_LOCK: Duration = Duration::from_secs(30);
const PAIRING_MAX_LOCK: Duration = Duration::from_secs(900);

/// 入站连接并发上限。每个连接会独立 spawn 一个任务并可能阻塞到 5s 嗅探超时，
/// 无上限时同网段任意主机刷连接就能耗尽任务与内存。
const MAX_CONCURRENT_CONNS: usize = 64;

/// 落盘任务的空闲超时：超过该时长没有任何分片到达即中止（对端已消失）。
/// 正常传输的分片间隔是毫秒级，60s 足够宽松，不会误杀慢速大文件。
const PULL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// 每条连接出站队列容量（有界）。
///
/// 早先用 unbounded：发送端读盘通常快于网络写入，队列会按文件大小堆积，
/// 大文件传输时内存暴涨。现在改为有界——文件分片走 `send().await` 施压背压，
/// 信令类走 `try_send`（满则丢弃，通知类消息过时即失效，不必排队）。
pub(crate) const OUT_QUEUE_CAPACITY: usize = 64;

/// 记录一次出站消息被丢弃的原因。
///
/// `try_send` 失败有两种语义完全不同的情况，排查时必须能区分：
/// - `Full`：队列满 → 对端消费不过来，**本条消息被丢弃**（内容确实没送达）；
/// - `Closed`：接收端已关闭 → 连接断了。
///
/// 早期文案一律写「通道已关闭」，队列满时会把排查引向错误方向。
/// 载荷类消息（剪贴板内容 / 可拉取清单 / 拉取请求）入队。
///
/// **不能 try_send 静默丢弃**：这些是实际载荷，丢了剪贴板内容就同步丢失、
/// 丢了清单/拉取请求会出现「成功完成但 0 个文件」的假完成。队列满时等待
/// 对端消费（背压），最多 10s——仍满视为对端卡死，放弃并记日志。
///
/// 实现已抽到 `crate::outbox`（与跨 LAN 中继的投递共用一份，避免两处漂移）。
async fn send_payload(
    tx: &tokio::sync::mpsc::Sender<Outgoing>,
    what: &str,
    peer: &str,
    msg: Outgoing,
) {
    crate::outbox::send_payload(tx, what, peer, msg, crate::outbox::PAYLOAD_SEND_TIMEOUT).await;
}

/// 向多个对端**并发**投递同一条广播载荷。
///
/// 绝不要写回 `for (id, p) in peers { send_payload(...).await }`：那是串行等待，
/// 单个假死对端就会让整批广播多花一个超时，N 个卡死对端即 N 倍——期间广播器
/// 不消费事件流，积压溢出 broadcast（容量 64）后被 `Lagged` 整批丢弃，
/// 表现为「一个坏对端让所有对端的剪贴板同步间歇性失灵」。
///
/// 并发（`join_all`）后总耗时≈单个超时，且**每个对端每批只投递一次**，
/// 对端内部的消息顺序仍然由各自的出站队列保证，不会乱序。
///
/// `timeout`：由调用方给出——**同一循环里不同事件的价值不同**，
/// 剪贴板变化频繁且要求低延迟（短超时），文件清单稀疏但丢了就是功能性丢失
/// （长超时），两者不该共用同一个值。
/// `exclude`：网格中继场景要跳过消息来源对端（不能把内容回发给发送者）。
async fn broadcast_payload<F>(
    peers: &HashMap<String, Peer>,
    exclude: Option<&str>,
    what: &str,
    timeout: std::time::Duration,
    build: F,
) where
    F: Fn() -> Outgoing,
{
    let futs = peers
        .iter()
        .filter(|(id, _)| Some(id.as_str()) != exclude)
        .map(|(id, p)| crate::outbox::send_payload(&p.tx, what, id, build(), timeout));
    futures_util::future::join_all(futs).await;
}

/// 单个来源的配对限速状态。
struct PairingThrottle {
    fails: u32,
    locked_until: Option<std::time::Instant>,
    /// 本次封禁时长（每次触发翻倍，直到上限）
    lock_len: Duration,
}

/// 配对失败计数表：来源 **IP** → 限速状态。仅内存态，进程重启即清零。
///
/// 键必须是**纯 IP**，不能是 `IP:port`：每次 TCP 连接的源端口都不同，
/// 用 `IP:port` 作键等于每次都是新条目、永不累积失败——5 次封禁形同虚设
/// （历史实现正是如此，同网段攻击者换一条连接即可无限试探）。
static PAIRING_FAILS: std::sync::LazyLock<Mutex<HashMap<std::net::IpAddr, PairingThrottle>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// 从 `IP:port` / `[v6]:port` / 裸 IP 串里取 IP；解析不出来时归入同一个兜底桶
/// （宁可让异常来源互相限速，也不能因解析失败而完全不限速）。
fn throttle_key(addr: &str) -> std::net::IpAddr {
    if let Ok(sa) = addr.parse::<std::net::SocketAddr>() {
        return sa.ip();
    }
    addr.parse::<std::net::IpAddr>()
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
}

/// 该来源是否处于配对封禁期；在期内返回剩余秒数。
fn pairing_blocked(ip: std::net::IpAddr) -> Option<u64> {
    let tbl = PAIRING_FAILS.lock();
    let th = tbl.get(&ip)?;
    let until = th.locked_until?;
    let now = std::time::Instant::now();
    (now < until).then(|| (until - now).as_secs() + 1)
}

/// 记录一次配对握手结果（成功清零；失败累加，到阈值即按指数退避封禁），
/// 并顺带清理过期条目防表膨胀。
fn note_pairing_result(ip: std::net::IpAddr, ok: bool) {
    let mut tbl = PAIRING_FAILS.lock();
    tbl.retain(|_, th| {
        th.locked_until
            .map(|u| std::time::Instant::now() < u)
            .unwrap_or(true)
    });
    if ok {
        tbl.remove(&ip);
        return;
    }
    let th = tbl.entry(ip).or_insert_with(|| PairingThrottle {
        fails: 0,
        locked_until: None,
        lock_len: PAIRING_BASE_LOCK,
    });
    th.fails = th.fails.saturating_add(1);
    if th.fails >= PAIRING_MAX_FAILS {
        let now = std::time::Instant::now();
        th.locked_until = Some(now + th.lock_len);
        tracing::warn!(
            "配对连续失败 {} 次，封禁来源 {ip} {:?}（下次失败将翻倍）",
            th.fails,
            th.lock_len
        );
        th.lock_len = (th.lock_len * 2).min(PAIRING_MAX_LOCK);
        th.fails = 0;
    }
}

/// 重连失败的**日志节流**状态（按目标 `addr:port` 计）。
///
/// 对端离线时监控任务每 5s 重试一次。若每次都记一行，一个已失效的「手动/已知地址」
/// 就能把日志刷满（实测每 5s 一条 `os error 10061` 持续数小时），真正有用的记录被
/// 淹没。因此只节流**日志**、不动重试节奏（5s 轮询是断线快速恢复的基础）。
struct ReconnectLog {
    /// 连续失败次数
    fails: u32,
    /// 上次输出日志时的错误文本：错误内容变化说明不是同一个问题，必须立刻可见
    last_err: String,
}

/// 重连失败日志节流表（目标数=对端数，量级极小）。
static RECONNECT_LOGS: std::sync::LazyLock<Mutex<HashMap<String, ReconnectLog>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// 本次失败是否应当输出日志（纯函数，便于单测）。
///
/// 首次与 2 的幂次（1/2/4/8/16…）输出，其余静默累积；错误内容变化时无条件输出
/// ——换了错误说明不是同一个问题（如从「连接被拒」变成「握手失败」），必须立刻可见。
fn should_log_reconnect(fails: u32, err_changed: bool) -> bool {
    fails.is_power_of_two() || err_changed
}

/// 记录一次重连失败。输出时机见 `should_log_reconnect`；
/// 静默次数会在下次输出时以累计次数与持续时长体现。
fn log_reconnect_failure(key: &str, name: &str, err: &str) {
    let mut tbl = RECONNECT_LOGS.lock();
    // 兜底防表膨胀：正常只有个位数条目，异常时整体重置（下一次失败会重建）
    if tbl.len() > 64 && !tbl.contains_key(key) {
        tbl.clear();
    }
    let entry = tbl.entry(key.to_string()).or_insert_with(|| ReconnectLog {
        fails: 0,
        last_err: String::new(),
    });
    entry.fails = entry.fails.saturating_add(1);
    let err_changed = entry.last_err != err;
    if should_log_reconnect(entry.fails, err_changed) {
        if entry.fails == 1 {
            tracing::debug!("与 {name} 的连接结束：{err}");
        } else {
            // 持续时长按量级选单位：早期次数只有几十秒，写成「0 分钟」读着别扭
            let secs = entry.fails as u64 * RECONNECT_INTERVAL.as_secs();
            let dur = if secs < 60 {
                format!("{secs} 秒")
            } else if secs < 3600 {
                format!("{} 分钟", secs / 60)
            } else {
                format!("{} 小时", secs / 3600)
            };
            tracing::debug!(
                "与 {name} 的连接仍失败（已连续 {} 次、累计 {dur}）：{err}",
                entry.fails
            );
        }
        entry.last_err = err.to_string();
    }
}

/// 重连成功：清空连续失败计数；此前若一直在失败，补一条恢复日志（便于确认自愈）。
fn clear_reconnect_failure(key: &str, name: &str) {
    let removed = RECONNECT_LOGS.lock().remove(key);
    if let Some(prev) = removed {
        if prev.fails > 0 {
            tracing::info!("与 {name} 的连接已恢复（此前连续失败 {} 次）", prev.fails);
        }
    }
}

/// 长期重连口令（link secret）的派生域分隔串。
const LINK_CONTEXT: &[u8] = b"clipsync-link-v1";

/// 连接监控巡检间隔：每轮检查所有「已配对但未连接」的对端并尝试重连。
const RECONNECT_INTERVAL: Duration = Duration::from_secs(5);
/// 被对端 Reject（本机对其已无配对关系）后，自动重连的冷却期。
const REJECT_COOLDOWN: Duration = Duration::from_secs(600);
/// 同一对端「配对码不一致」类前端提示的最小间隔。
const PAIRING_FAIL_EMIT_INTERVAL: Duration = Duration::from_secs(60);

/// 握手阶段可区分的失败原因，供上层决定是否重试。
#[derive(Debug)]
enum HandshakeError {
    /// 两端配对码不一致。相同的码重试多少次都不会成功，必须立即终止。
    CodeMismatch,
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CodeMismatch => write!(f, "配对码不一致"),
        }
    }
}

impl std::error::Error for HandshakeError {}

/// 跨连接传输的剪贴板信封（加密前 / 解密后）
#[derive(Clone, Serialize, Deserialize)]
pub struct SyncEnvelope {
    pub mark: SyncMark,
    pub content: ClipboardContent,
    /// 网格中继消息 id：本机每次剪贴板变化生成一次，跨连接转发时保持不变，用于去重防回环。
    pub msg_id: String,
    /// 剩余跳数：每中继一次 -1，减到 0 停止转发。
    pub ttl: u8,
}

#[derive(Clone, Copy)]
enum Role {
    Initiator,
    Responder,
}

/// 连接序号发生器，用于区分同一对端的新旧连接。
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// 经由本连接出站的消息。Sync / File / Config 三类帧统一在此用会话密钥 AES-GCM 加密后发出：
/// - `Sync`：剪贴板内容信封（文本/图片）
/// - `File`：文件传输帧（清单/拉取请求/分片），见 `FileFrame`
/// - `Config`：配置查询/应答（见 `ConfigFrame`），由「从局域网其他已配对设备获取服务端配置」使用
pub(crate) enum Outgoing {
    Sync(SyncEnvelope),
    File(FileFrame),
    /// 已组装好的 `MessageFrame`（含 `MessageType::Config` 标签），由 `send_to_peer`
    /// 经加密通道直发。不在枚举里直接放 `ConfigFrame`，避免混淆「明文 vs 帧」语义。
    Config(crate::transfer::websocket::MessageFrame),
}

/// 单个已连接对端（用于把本地剪贴板变化 / 文件帧转发给它）
#[derive(Clone)]
struct Peer {
    /// 本条连接的唯一序号。清理时据此判断表中登记的是否仍是自己，
    /// 避免**已过期的旧连接把刚建立的新连接从表里删掉**（那会导致本机只收不发）。
    conn_id: u64,
    tx: mpsc::Sender<Outgoing>,
    /// 主动断连信号（取消配对 / 被新连接取代）。
    ///
    /// 不能用 `tx.try_send(Outgoing::Close)` 代替：出站队列是有界队列，满时
    /// try_send 直接失败，而调用方（unpair）是同步上下文、无法 await 重试——
    /// 于是「取消配对」会在队列恰好满时**静默失效**，旧会话继续存活。
    /// `Notify` 只在有等待者时唤醒、不会因「队列满」丢信号。
    close: Arc<Notify>,
}

/// 本端作为「发送方」（拷贝者）时保存的一次传输：仅本端持有本地绝对路径，绝不外传。
#[derive(Clone)]
#[allow(dead_code)]
struct OfferState {
    device_name: String,
    files: Vec<FileMeta>,
    local_paths: Vec<PathBuf>,
}

/// 本端作为「接收方」收到的待拉取清单（由对端 `Offer` 填入，不含本地路径）。
#[derive(Clone)]
struct PendingOffer {
    transfer_id: String,
    device_id: String,
    device_name: String,
    files: Vec<FileMeta>,
    /// 顶层条目名（文件夹名或文件名），用于前端折叠显示
    top_names: Vec<String>,
    /// 顶层是否含目录（文件夹传输），用于前端折叠/隐藏大小
    has_folder: bool,
    /// 是否走自动拉取（总大小低于阈值，无需手动点击）
    auto_pull: bool,
    /// 到达时间（unix 毫秒）。前端「最新在上」排序用：`pending_offers` 是 HashMap，
    /// 迭代顺序不确定，只能靠这个字段排序（2026-09-17 用户反馈列表倒序错乱）。
    received_at: u64,
}

/// 本端正在拉取的传输：写入任务通过 `chunk_tx` 接收分片，最终自动写本机剪贴板。
#[allow(dead_code)]
struct PullState {
    chunk_tx: tokio::sync::mpsc::Sender<Option<FileChunkResponsePayload>>,
    target_dir: PathBuf,
    files: Vec<FileMeta>,
    device_id: String,
    total_bytes: u64,
    /// 用户取消标记：置位后写盘任务跳过「写剪贴板 + 发完成事件」收尾，
    /// 只按取消路径收口（清临时半截文件由 complete 处理照常 emit 100% 的问题
    /// 通过此标记短路）。
    cancelled: Arc<AtomicBool>,
}

/// Hello 握手帧：在 SPAKE2 之前交换身份，用于应答方在已知对端身份的前提下选择口令
/// （已配对 → 用缓存口令静默重连；未配对 → 必须处于武装状态且使用武装的配对码）。
#[derive(Clone, Serialize, Deserialize)]
struct HelloPayload {
    device_id: String,
    device_name: String,
    /// 身份公钥（base64），用于生成指纹供用户核对
    public_key: String,
    /// 本端 WebSocket 监听端口。对端据此拼出可拨号地址（对端 IP + 此端口），
    /// 使应答方在 mDNS 失效时也能记录 last_addr 兜底重连——应答方从 TCP 连接里
    /// 只能拿到对端的临时源端口，无法直接回拨。
    listen_port: u16,
    /// 发起方连接意图：`Some(true)` = 静默重连（按 device_id 双方配对表互有对方，
    /// 直接用 link secret 建连）；`Some(false)` = 用户配对（走配对码 + SPAKE2）。
    /// 应答方收到后结合本机配对表回应：对端要重连而本机按 ID 查无其配对信息 →
    /// 回 Reject 帧。`None`（字段缺失）= 旧版客户端，本协议不做任何兼容，直接拒绝。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reconnect: Option<bool>,
}

/// 网格中继最大跳数：一条剪贴板变化最多经多少台中间设备中转。
/// 仅兜底切断异常网络下的无限转发，正常网格（数十节点内）远不会触及。
const RELAY_MAX_TTL: u8 = 32;

/// 网格中继去重表：记录最近处理过的剪贴板消息 id，防止连通图中消息无限回环。
/// 有界：环形缓冲 + 集合，最多保留 `CAP` 条，超出后最旧者被挤出（旧 id 无害，仅占位）。
struct RelaySeen {
    ring: std::collections::VecDeque<String>,
    set: std::collections::HashSet<String>,
}
impl RelaySeen {
    fn new() -> Self {
        Self {
            ring: std::collections::VecDeque::with_capacity(256),
            set: std::collections::HashSet::new(),
        }
    }
    /// 返回 true 表示 `id` 已处理过（应丢弃）；false 表示首次见到并已记录。
    fn note(&mut self, id: &str) -> bool {
        const CAP: usize = 8192;
        if self.set.contains(id) {
            return true;
        }
        if self.ring.len() >= CAP {
            if let Some(old) = self.ring.pop_front() {
                self.set.remove(&old);
            }
        }
        self.ring.push_back(id.to_string());
        self.set.insert(id.to_string());
        false
    }
}

/// 连接中枢：持有监听端口、已配对口令缓存、本机配对码，并协调本地/远端剪贴板流转。
pub struct ConnectionHub {
    identity: Arc<DeviceIdentity>,
    engine: Arc<SyncEngine>,
    /// 已配对对端的 **link secret**（key = device_id）：配对成功时由会话密钥派生，
    /// 同时写入密钥链持久化。断线/重启后都用它当 SPAKE2 口令静默重连，无需再次交互。
    paired_codes: Mutex<HashMap<String, String>>,
    /// 本机「配对码」（来自设置，应答方常驻口令）。首配对时由应答方用它当 SPAKE2 口令，
    /// 发起方则使用对方显示的码；两端各自独立、无需预先相同。配置加载/保存时由
    /// `set_pairing_code` 同步。
    pairing_code: Mutex<String>,
    /// 文件夹文件数上限：本机复制文件夹时递归文件数超过此值则拦截推送、仅本地提示。
    /// 0 表示不限制。配置加载/保存时由 `set_max_folder_files` 同步。
    max_folder_files: Mutex<usize>,
    /// 是否跳过 **0 字节**文件（默认开）：本机复制的文件/目录里大小为 0 的条目
    /// 不进清单、不广播。配置加载/保存时由 `set_skip_empty_files` 同步。
    skip_empty_files: Mutex<bool>,
    /// 已建立加密通道的对端（key 为 device_id）
    peers: Mutex<HashMap<String, Peer>>,
    /// 当前已连地址集合（key = remote `host:port`），用于 mDNS 失效时按手动/已知地址
    /// 兜底重连的去重：避免对已连地址反复发起连接尝试。
    connected_addrs: Mutex<HashSet<String>>,
    /// 正在发起连接的对端地址集合，避免重复连接（key = addr:port）
    connecting: Mutex<HashSet<String>>,
    /// 握手被对端 Reject 的对端（key = device_id，value = 拒绝时间）：冷却期内监控
    /// 巡检跳过该对端，避免对「已无配对关系」的对端每 5s 空锤。重新配对 / 取消
    /// 配对 / 冷却到期后恢复尝试（冷却到期后再被拒会重新计冷却并再提示一次）。
    rejected: Mutex<HashMap<String, std::time::Instant>>,
    /// 被对端 Reject 的**地址**（key = host:port）：手动地址/最后已知地址重连时
    /// 对端 id 未知，只能按地址冷却，避免收到 Reject 后仍每 5s 空锤。
    rejected_addrs: Mutex<HashMap<String, std::time::Instant>>,
    /// 「配对码不一致」类前端提示的最近发出时间（key = device_id）：同一对端
    /// 60s 内只提示一次，防止对端的重连循环把提示刷屏。
    pairing_fail_emitted: Mutex<HashMap<String, std::time::Instant>>,
    /// 本端作为发送方的活动传输（transfer_id -> 本地文件清单 + 绝对路径）
    active_offers: Mutex<HashMap<String, OfferState>>,
    /// `active_offers` 的插入顺序（FIFO 淘汰用）。HashMap 无序，靠它判断「最早是谁」。
    active_offer_order: Mutex<VecDeque<String>>,
    /// 本端作为接收方收到的待拉取清单（transfer_id -> 对端 offer）
    pending_offers: Mutex<HashMap<String, PendingOffer>>,
    /// `pending_offers` 的插入顺序（FIFO 淘汰用）
    pending_offer_order: Mutex<VecDeque<String>>,
    /// 本端正在拉取的传输（transfer_id -> 写入通道 + 落盘目录 + 进度）
    active_pulls: Mutex<HashMap<String, PullState>>,
    /// 文件分片大小（字节）
    chunk_size: usize,
    /// 本端 WebSocket 监听端口，通过 Hello 告知对端，使应答方也能拼出对端可拨号地址。
    listen_port: std::sync::atomic::AtomicU16,
    /// 应用句柄（用于广播连接状态事件 / 写注册表 / 解析下载目录）
    app: Mutex<Option<AppHandle>>,
    /// 网格中继去重表（key = 剪贴板消息 id），防止连通图中消息无限回环。
    seen: Mutex<RelaySeen>,
    /// 配置查询请求池（key = request_id，value = oneshot sender）。
    /// 「从局域网其他已配对设备获取服务端配置」功能：询问方为每次询问生成
    /// request_id 并在此注册，收到对端 Reply 后通过 sender 把结果投递给等待方。
    /// 超时未回由调用方兜底（不依赖此处的清理），sender 关闭后下一次插入即覆盖。
    config_queries: Mutex<HashMap<String, tokio::sync::oneshot::Sender<ConfigReply>>>,
    /// 「局域网配置扫描」的完整结果缓存：`(group_id, 完整配置(含明文 Token), 扫描时刻)`。
    ///
    /// 明文 Token **只在这里驻留**（不返回渲染器）：前端只拿 group_id + 掩码，
    /// 选中时回传 group_id，由 `take_lan_config` 取出并一次性消费。每次扫描整体覆盖。
    lan_config_cache: Mutex<Vec<(String, LanServerConfigGroup, std::time::Instant)>>,
}

impl ConnectionHub {
    pub fn new(identity: Arc<DeviceIdentity>, engine: Arc<SyncEngine>) -> Arc<Self> {
        Arc::new(Self {
            identity,
            engine,
            paired_codes: Mutex::new(HashMap::new()),
            pairing_code: Mutex::new(String::new()),
            max_folder_files: Mutex::new(100),
            skip_empty_files: Mutex::new(true),
            peers: Mutex::new(HashMap::new()),
            connected_addrs: Mutex::new(HashSet::new()),
            connecting: Mutex::new(HashSet::new()),
            rejected: Mutex::new(HashMap::new()),
            rejected_addrs: Mutex::new(HashMap::new()),
            pairing_fail_emitted: Mutex::new(HashMap::new()),
            active_offers: Mutex::new(HashMap::new()),
            active_offer_order: Mutex::new(VecDeque::new()),
            pending_offers: Mutex::new(HashMap::new()),
            pending_offer_order: Mutex::new(VecDeque::new()),
            active_pulls: Mutex::new(HashMap::new()),
            chunk_size: 256 * 1024, // 256 KiB/片
            listen_port: std::sync::atomic::AtomicU16::new(0),
            app: Mutex::new(None),
            seen: Mutex::new(RelaySeen::new()),
            config_queries: Mutex::new(HashMap::new()),
            lan_config_cache: Mutex::new(Vec::new()),
        })
    }

    /// 同步设置中的「配对码」到内存（配置加载/保存时调用）。
    pub fn set_pairing_code(&self, code: String) {
        *self.pairing_code.lock() = code;
    }

    /// 同步设置中的「文件夹文件数上限」到内存（配置加载/保存时调用）。
    pub fn set_max_folder_files(&self, n: usize) {
        *self.max_folder_files.lock() = n;
    }

    /// 同步设置中的「跳过 0 字节文件」到内存（配置加载/保存时调用）。
    pub fn set_skip_empty_files(&self, on: bool) {
        *self.skip_empty_files.lock() = on;
    }

    /// 成对剔除 0 字节条目。
    ///
    /// `files` 与 `local_paths` **下标一一对应**（前者进网络清单，后者只在本地用于读盘），
    /// 所以必须成对过滤 —— 只保留一侧会让清单与实际文件错位，对端收到的内容就串了。
    /// 返回 `(保留的元数据, 保留的路径, 被跳过的文件名)`。
    fn drop_empty_entries(
        files: Vec<FileMeta>,
        local_paths: Vec<PathBuf>,
    ) -> (Vec<FileMeta>, Vec<PathBuf>, Vec<String>) {
        // 两组一旦不等长，zip 会静默截断 —— 那等于悄悄丢文件。构造方保证等长，这里盯住它。
        debug_assert_eq!(
            files.len(),
            local_paths.len(),
            "清单与路径必须一一对应，否则过滤后会错位"
        );
        let mut kept_files = Vec::with_capacity(files.len());
        let mut kept_paths = Vec::with_capacity(local_paths.len());
        let mut skipped = Vec::new();
        for (meta, path) in files.into_iter().zip(local_paths) {
            if meta.file_size == 0 {
                skipped.push(meta.file_name);
            } else {
                kept_files.push(meta);
                kept_paths.push(path);
            }
        }
        (kept_files, kept_paths, skipped)
    }

    /// 读取当前静态配对口令（供首配对握手使用）。
    pub fn pairing_code(&self) -> String {
        self.pairing_code.lock().clone()
    }

    /// 网格中继去重：标记/查询某剪贴板消息是否已处理过。true = 已见过（应丢弃）。
    fn note_seen(&self, id: &str) -> bool {
        self.seen.lock().note(id)
    }

    pub fn is_paired(&self, device_id: &str) -> bool {
        self.paired_codes.lock().contains_key(device_id)
    }

    /// 标记对端拒绝了本机握手（本机对其已无配对关系）。返回是否为冷却期外的
    /// 「新拒绝」——调用方据此决定是否向前端发一次提示（冷却期内重复被拒不刷屏）。
    fn mark_rejected(&self, device_id: &str) -> bool {
        let mut g = self.rejected.lock();
        if let Some(t) = g.get(device_id) {
            if t.elapsed() < REJECT_COOLDOWN {
                return false; // 冷却期内，重复拒绝不再提示
            }
        }
        g.insert(device_id.to_string(), std::time::Instant::now());
        true
    }

    /// 是否处于被对端拒绝的冷却期内（监控巡检据此跳过）。
    fn is_rejected(&self, device_id: &str) -> bool {
        self.rejected
            .lock()
            .get(device_id)
            .is_some_and(|t| t.elapsed() < REJECT_COOLDOWN)
    }

    /// 清除对端的拒绝冷却标记（重新配对 / 取消配对时调用）。
    fn clear_rejected(&self, device_id: &str) {
        self.rejected.lock().remove(device_id);
    }

    /// 按地址标记/查询拒绝冷却（对端 id 未知的连接，如手动地址兜底重连）。
    fn mark_rejected_addr(&self, addr: &str) {
        self.rejected_addrs
            .lock()
            .insert(addr.to_string(), std::time::Instant::now());
    }

    fn is_rejected_addr(&self, addr: &str) -> bool {
        self.rejected_addrs
            .lock()
            .get(addr)
            .is_some_and(|t| t.elapsed() < REJECT_COOLDOWN)
    }

    /// 「配对码不一致」类前端提示是否应该发出（同一对端 60s 内至多一次）。
    fn should_emit_pairing_fail(&self, device_id: &str) -> bool {
        let mut g = self.pairing_fail_emitted.lock();
        match g.get(device_id) {
            Some(t) if t.elapsed() < PAIRING_FAIL_EMIT_INTERVAL => false,
            _ => {
                g.insert(device_id.to_string(), std::time::Instant::now());
                true
            }
        }
    }

    /// 对端身份迁移：对端从同一 `ip:port` 出现但换了 device_id（重建身份）时，
    /// 把 link secret 从旧 id 挪到新 id。link secret 是双方共享口令，与 device_id
    /// 无关，迁移后用新 id 即可静默重连，无需重新配对。同时把密钥链里的持久化口令
    /// 改存到新 id，保证重启后仍能恢复。返回是否确实发生了迁移。
    pub fn migrate_pairing(&self, app: &AppHandle, old_id: &str, new_id: &str) -> bool {
        if old_id == new_id {
            return false;
        }
        let secret = {
            let mut g = self.paired_codes.lock();
            match g.remove(old_id) {
                Some(s) => {
                    g.insert(new_id.to_string(), s.clone());
                    Some(s)
                }
                None => None,
            }
        };
        if let Some(secret) = secret {
            // 持久化层：新 id 下写入口令，再删旧 id，保证重启后恢复得到
            crate::device::store::store_secret(app, new_id, &secret);
            crate::device::store::delete_secret(app, old_id);
            tracing::info!("对端身份已迁移：{old_id} -> {new_id}");
            true
        } else {
            false
        }
    }

    /// 启动时把磁盘上恢复出来的 link secret 装回内存，使已配对设备无需再次交互即可重连。
    pub fn restore_paired(&self, secrets: HashMap<String, String>) {
        if secrets.is_empty() {
            return;
        }
        tracing::info!("已恢复 {} 台设备的配对状态", secrets.len());
        self.paired_codes.lock().extend(secrets);
    }

    /// 取消与某设备的配对：清掉 link secret 与持久化记录，并断开当前连接。
    ///
    /// 断连走 `Peer.close`（`Notify`）而**不是** `tx.try_send(Outgoing::Close)`：
    /// 有界队列满时 try_send 会失败，而这里是同步上下文、无法 await 重试，
    /// 于是「取消配对」静默失效——旧会话继续存活，且对端毫无察觉（本机
    /// 稳态收帧路径也不再校验配对关系，被解绑的对端仍能推送并被本机应用）。
    pub fn unpair(&self, device_id: &str) {
        self.paired_codes.lock().remove(device_id);
        // 主动断开与该对端的现存连接：仅从表里移除 sender 并不会关闭 socket
        //（连接任务自身持有通道另一端），取消配对后旧会话必须立即终止，
        // 对端下次重连才能走到 Reject 流程。
        if let Some(p) = self.peers.lock().remove(device_id) {
            p.close.notify_one();
        }
        self.clear_rejected(device_id);
        self.pairing_fail_emitted.lock().remove(device_id);
        if let Some(app) = self.app.lock().clone() {
            crate::device::store::delete_secret(&app, device_id);
            let state = app.state::<AppState>();
            // 先取出设备信息（含最后可拨号地址）再删注册表——取消配对后要把它
            // 补回「局域网发现的设备」列表，必须用到地址。
            let dev = state
                .registry
                .lock()
                .get(&DeviceId(device_id.to_string()))
                .cloned();
            state
                .registry
                .lock()
                .remove(&DeviceId(device_id.to_string()));
            let devices = state.registry.lock().list();
            crate::device::store::save_devices(&app, &devices);

            // 取消配对后该设备必须回到「局域网待连接」列表，否则用户无法再次配对。
            // 不能指望 `discovered` 表里恰好还留着它：mDNS 的 `ServiceResolved` 对
            // **已配对**设备走 is_paired 分支，根本不写入 `discovered`（只发
            // `peer-info-updated`），且该服务在 mdns-sd 缓存里长期处于「已解析」态、
            // 不会再触发 ServiceResolved。于是客户端一重启（discovered 是内存表），
            // 取消配对后表里就是空的，前端重查只会拿到空列表（`pair_with` 也会报
            // 「未发现设备」）。这里用注册表保存的名称 + 最后地址主动补一条。
            if let Some(dev) = &dev {
                if let Some((host, port)) = dev
                    .last_addr
                    .as_deref()
                    .and_then(|a| a.rsplit_once(':'))
                    .and_then(|(h, p)| p.parse::<u16>().ok().map(|p| (h.to_string(), p)))
                {
                    let peer = DiscoveredPeer {
                        device_id: dev.device_id.0.clone(),
                        device_name: dev.device_name.clone(),
                        addr: host,
                        port,
                    };
                    state
                        .discovered
                        .lock()
                        .insert(peer.device_id.clone(), peer.clone());
                    let _ = app.emit("peer-discovered", &peer);
                    tracing::info!(
                        "取消配对：已把 {} 补回局域网发现表（{}:{}）",
                        dev.device_name,
                        peer.addr,
                        peer.port
                    );
                }
            }
            let _ = app.emit("peer-unpaired", device_id);
            // 再强制 mDNS 重新浏览一次：让对端广告重新解析（此时它已不在配对表，
            // 走「未配对」分支重新写入 discovered），补正地址/端口并覆盖上面可能
            // 过期的 last_addr；本端作为应答方配对（无 last_addr）时也靠它恢复列表。
            let port = state.config.lock().listen_port;
            if let Err(e) = state.discovery.reconfigure(&app, &state.identity, port) {
                tracing::warn!("取消配对后 mDNS 重查失败: {e}");
            }
        }
        tracing::info!("已取消与 {device_id} 的配对");
    }

    /// 返回当前已建立加密通道的对端 device_id 集合（供前端挂载时主动查询一次）。
    pub fn connected_peer_ids(&self) -> Vec<String> {
        self.peers.lock().keys().cloned().collect()
    }

    /// 清空全部待拉取清单（用户显式操作）。返回被清掉的条目数。
    ///
    /// 只动 `pending_offers`（清单本身），**不碰 active_pulls**：已在拉取中的传输
    /// 继续正常完成（用户点过「拉取」的数据不该被误杀）；清单里对应的条目虽然
    /// 移除了，pull 完成事件按 transfer_id 过滤、不会把死条目加回来。
    pub fn clear_pending_offers(&self) -> usize {
        let mut g = self.pending_offers.lock();
        let n = g.len();
        g.clear();
        // FIFO 顺序队列同步清空，避免残留的 transfer_id 让后续上限淘汰逻辑误判
        // （offer_order 里多出的死 id 只会让「最老淘汰」找错对象）。
        self.pending_offer_order.lock().clear();
        n
    }

    /// 运行期 AppHandle（未 start 时为 None）。供上层做「全局上限」裁剪时推快照用。
    pub fn app_handle(&self) -> Option<tauri::AppHandle> {
        self.app.lock().clone()
    }

    /// 待拉取条目的 (transfer_id, 到达时间)：供 `AppState::enforce_received_cap`
    /// 把两份清单合并排序后统一裁剪（全局上限只看时间，不看来源）。
    pub fn pending_offer_ages(&self) -> Vec<(String, u64)> {
        self.pending_offers
            .lock()
            .values()
            .map(|o| (o.transfer_id.clone(), o.received_at))
            .collect()
    }

    /// 按 id 丢弃若干待拉取条目（全局上限淘汰用），返回实际丢弃数。
    /// 同步清理 `pending_offer_order`，避免 FIFO 队列里留下死 id。
    pub fn drop_pending_offers(&self, ids: &[String]) -> usize {
        let mut g = self.pending_offers.lock();
        let mut n = 0;
        for id in ids {
            if g.remove(id).is_some() {
                n += 1;
            }
        }
        drop(g);
        self.pending_offer_order
            .lock()
            .retain(|k| !ids.iter().any(|id| id == k));
        n
    }

    /// 插入完成后触发一次全局上限裁剪（判定逻辑在 `AppState::enforce_received_cap`）。
    ///
    /// ⚠️ **绝不能用 `if let Some(app) = self.app.lock().clone()` 的写法**：`if let` 会把
    /// 临时 `MutexGuard` 的生命周期延长到整个分支体结束，而下面 `enforce_received_cap`
    /// 会经 `emit_received_snapshot → app_handle()` **再锁一次同一把锁**——`parking_lot`
    /// 的 Mutex **不可重入** → 当场死锁：hub 线程永久卡住，表现为「对端一复制文件，
    /// 本机 P2P/文件链路就整体停摆」（无日志、无 panic，最难排查的一类）。
    /// 因此这里用 `app_handle()`（守卫在函数内部即刻释放）再走裁剪。
    pub fn enforce_global_cap(&self) {
        let Some(app) = self.app_handle() else {
            return; // 运行期之前（未 start）没有 AppHandle，无需推快照
        };
        app.state::<AppState>().enforce_received_cap();
    }

    /// 当前接收到的「待拉取」文件清单快照（前端挂载时查询一次，兜底事件丢失）。
    pub fn pending_offers_snapshot(&self) -> Vec<serde_json::Value> {
        self.pending_offers
            .lock()
            .values()
            .map(|o| {
                serde_json::json!({
                    "transfer_id": o.transfer_id,
                    "device_id": o.device_id,
                    "device_name": o.device_name,
                    "top_names": o.top_names,
                    "has_folder": o.has_folder,
                    "received_at": o.received_at,
                    "files": o.files.iter().map(|f| serde_json::json!({
                        "file_name": f.file_name,
                        "file_size": f.file_size,
                        "is_dir": f.is_dir,
                        "relative_path": f.relative_path,
                    })).collect::<Vec<_>>(),
                    "total_size": o.files.iter().map(|f| f.file_size).sum::<u64>(),
                    "auto_pull": o.auto_pull,
                })
            })
            .collect()
    }

    /// 解析文件同步落盘目录（薄封装，实际规则见 `transfer::paths::resolve_sync_dir`，
    /// 与跨 LAN 路径共用同一套：配置优先 → 系统下载目录）。
    fn resolve_sync_dir(&self, app: Option<&AppHandle>) -> PathBuf {
        let configured = app.and_then(|a| a.state::<AppState>().config.lock().sync_dir.clone());
        crate::transfer::paths::resolve_sync_dir(app, configured)
    }

    /// 是否应自动拉取：配置总开关 `auto_pull_enabled` 开启、且对端传来的总大小严格小于
    /// 阈值 `auto_pull_threshold_mb`。拷贝端自身由调用方另行排除。
    /// 无 app handle 时保守返回 false（不自动拉取）。
    fn should_auto_pull(&self, total: u64) -> bool {
        self.app
            .lock()
            .as_ref()
            .map(|a| a.state::<AppState>().config.lock().should_auto_pull(total))
            .unwrap_or(false)
    }

    /// 记录一条新插入的 key，并把 map 的总量裁剪到 `max` 条以内（FIFO 淘汰最早）。
    ///
    /// HashMap 本身无序，靠 `order` 这个插入顺序队列判断「谁最早」。淘汰时打 warn
    /// 日志——这是有代价的行为（被淘汰的条目将无法再被对端拉取 / 无法再手动拉取），
    /// 必须留痕，不能静默丢。
    fn track_and_trim<T>(
        map: &Mutex<HashMap<String, T>>,
        order: &Mutex<VecDeque<String>>,
        key: &str,
        max: usize,
        label: &str,
    ) {
        // 锁中毒（持锁线程 panic 过）时取回守卫继续用，而不是跟着 panic：
        // 这里登记的都是内存态，数据本身不会因中毒而损坏，整条链路中断反而更糟。
        let mut m = map.lock();
        let mut o = order.lock();
        o.push_back(key.to_string());
        while o.len() > max {
            let Some(oldest) = o.pop_front() else { break };
            if m.remove(&oldest).is_some() {
                tracing::warn!("{label} 超过 {max} 条上限，已淘汰最早的一条 {oldest}");
            }
        }
        // 顺带清掉 order 里已被其它路径（拉取/取消/完成）移除的陈旧 key，
        // 避免队列无限增长、也让后续淘汰判断始终基于真实在册的条目。
        o.retain(|k| m.contains_key(k));
        drop(o);
        drop(m);
    }

    /// 从 map 与插入顺序队列中同时移除某条记录（拉取完成 / 取消 / 传输结束）。
    fn forget_key<T>(map: &Mutex<HashMap<String, T>>, order: &Mutex<VecDeque<String>>, key: &str) {
        map.lock().remove(key);
        order.lock().retain(|k| k != key);
    }

    /// 本地拷贝了文件/目录：生成传输 ID，展开为文件清单，向所有已连接对端广播「可拉取」。
    ///
    /// 绝对路径**只留在本端** `active_offers`，从不进网络；对端仅收到 `FileMeta` 元数据。
    pub async fn offer_local_files(&self, paths: Vec<PathBuf>) {
        let existing: Vec<PathBuf> = paths.into_iter().filter(|p| p.exists()).collect();
        if existing.is_empty() {
            return;
        }
        let root = Self::common_root(&existing);
        let has_folder = existing.iter().any(|p| p.is_dir());
        let top_names: Vec<String> = existing
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .collect();
        // 文件夹文件数超过上限：递归计数，一旦超过上限立即返回（不展开清单、不广播、
        // 不写入 active_offers），仅在本地弹提示请用户压缩。无需算出精确总数。
        // 上限来自设置（max_folder_files），0 表示不限制。
        let max_folder_files = *self.max_folder_files.lock();
        if max_folder_files > 0
            && has_folder
            && existing
                .iter()
                .any(|p| Self::exceeds_file_limit(p, max_folder_files))
        {
            let folder_name = if top_names.is_empty() {
                "该".to_string()
            } else {
                top_names.join("、")
            };
            tracing::warn!(
                "文件夹 {folder_name} 文件数量超过 {max_folder_files}，已取消广播，请压缩后复制"
            );
            if let Some(app) = self.app.lock().clone() {
                let _ = app.emit(
                    "file-count-exceeded",
                    serde_json::json!({ "folder_name": folder_name }),
                );
            }
            return;
        }
        let mut files: Vec<FileMeta> = Vec::new();
        let mut local_paths: Vec<PathBuf> = Vec::new();
        for p in &existing {
            if p.is_dir() {
                // 目录：递归展开为其中的所有文件（保留相对结构，含子文件夹）
                Self::collect_files_recursive(p, &root, &mut files, &mut local_paths);
            } else if p.is_file() {
                if let Some(meta) = Self::build_file_meta(p, &root) {
                    local_paths.push(p.clone());
                    files.push(meta);
                }
            }
        }
        // 「跳过 0 字节文件」：0B 多半是占位符/下载残渣/锁文件，推过去只会让对方拿到
        // 一个空文件。注意 `files` 与 `local_paths` 是**下标一一对应**的两组，
        // 过滤必须成对进行 —— 只留一组会让对端清单与实际文件错位（发错内容）。
        if *self.skip_empty_files.lock() {
            let (kept_files, kept_paths, skipped_names) =
                Self::drop_empty_entries(files, local_paths);
            if !skipped_names.is_empty() {
                let count = skipped_names.len();
                // 名字只留给本地日志与提示，不进网络元数据
                let preview: Vec<String> = skipped_names.iter().take(3).cloned().collect();
                tracing::info!(
                    "已跳过 {count} 个 0 字节文件（可在设置里关闭「跳过空文件」）：{}",
                    preview.join("、")
                );
                if let Some(app) = self.app.lock().clone() {
                    let _ = app.emit(
                        "empty-file-skipped",
                        serde_json::json!({
                            "count": count,
                            "names": preview,
                            "total": skipped_names.len(),
                        }),
                    );
                }
            }
            files = kept_files;
            local_paths = kept_paths;
        }
        if files.is_empty() {
            return;
        }
        let transfer_id = Uuid::new_v4().to_string();
        let my_id = self.identity.id.0.clone();
        let my_name = self.identity.name.clone();
        self.active_offers.lock().insert(
            transfer_id.clone(),
            OfferState {
                device_name: my_name.clone(),
                files: files.clone(),
                local_paths,
            },
        );
        Self::track_and_trim(
            &self.active_offers,
            &self.active_offer_order,
            &transfer_id,
            MAX_ACTIVE_OFFERS,
            "待拉取文件登记（active_offers）",
        );
        let peers = self.peers.lock().clone();
        if peers.is_empty() {
            tracing::warn!("本地拷贝了文件，但当前没有已连接对端，未广播可拉取清单");
            return;
        }
        let frame = FileFrame::Offer {
            transfer_id: transfer_id.clone(),
            device_id: my_id,
            device_name: my_name,
            files,
            top_names: top_names.clone(),
            has_folder,
        };
        // 并发广播：单个卡死对端不得拖慢其它对端（见 broadcast_payload 注释）
        broadcast_payload(
            &peers,
            None,
            "可拉取清单",
            crate::outbox::PAYLOAD_SEND_TIMEOUT,
            || Outgoing::File(frame.clone()),
        )
        .await;
        tracing::info!(
            "已广播文件可拉取清单 {transfer_id} 给 {} 个对端",
            peers.len()
        );
    }

    /// 入站文件大小上限（字节）：取自配置 `max_file_size_mb`（0 = 不限制）。
    /// 拿不到 AppState 时返回 None（只在窗口/状态极早期可能，此时不限制）。
    ///
    /// 语义：**只约束对端发来的内容**——本机自己复制大文件是用户主动行为，不受限；
    /// 单文件与单次 Offer 总量都不得超过该值。
    fn incoming_size_cap_bytes(&self) -> Option<u64> {
        let app = self.app.lock().clone()?;
        let state = app.state::<AppState>();
        let mb = state.config.lock().max_file_size_mb;
        if mb == 0 {
            return None;
        }
        Some(mb.saturating_mul(1024 * 1024))
    }

    /// 处理对端发来的文件帧（按角色路由：发送方流式发片，接收方落盘）。
    pub(crate) async fn handle_file_frame(
        self: Arc<Self>,
        ff: FileFrame,
        tx: &mpsc::Sender<Outgoing>,
        _peer_id: &str,
    ) {
        match ff {
            FileFrame::Offer {
                transfer_id,
                device_id,
                device_name,
                files,
                top_names,
                has_folder,
            } => {
                if device_id == self.identity.id.0 {
                    return; // 忽略自己（拷贝端不会收到自己的 Offer，这里双保险）
                }
                // 对端自报的名称可能含控制字符（bincode 不做字符集过滤）：净化后再进
                // 日志与前端事件，避免日志注入与被后续日志复用的污染（device_id 是
                // 身份键，**不做**净化）。
                let device_name = crate::obs::logging::log_safe(&device_name);
                // 防御回环：若本 Offer 的文件集合指纹与本机正在 offer 的某份相同，
                // 说明这是「本机刚复制出去、被对端（可能运行旧版、未抑制自身回声）又
                // 广播回来」的回声。直接丢弃——不进待拉取清单、也不 emit 给前端，
                // 避免「本机复制的文件又出现在本机待拉取列表」的表现。
                // 用「文件名 + 大小」指纹（忽略 relative_path）：对端把本机文件落盘后再
                // offer 时根目录不同，relative_path 必然不一致，而 file_name + file_size
                // 足以在绝大多数场景下稳定标识「同一份复制的文件」。
                let incoming_fp = Self::offer_fingerprint(&files);
                let is_local_echo = self
                    .active_offers
                    .lock()
                    .values()
                    .any(|o| Self::offer_fingerprint(&o.files) == incoming_fp);
                if is_local_echo {
                    tracing::debug!(
                        "忽略本机文件回环 Offer {transfer_id}（指纹命中 active_offers）"
                    );
                    return;
                }
                let total: u64 = files.iter().map(|f| f.file_size).sum();
                // 大小上限校验：`max_file_size_mb`（设置页「最大文件大小」）此前是
                // **纯展示字段**——全仓没有任何代码读取它，于是对端声明的尺寸不受任何
                // 约束：接收方会按其声明的偏移一路 seek+write，把磁盘写到任意大小
                // （稀疏文件同样占空间）。这里在**接收入口**拦截：单文件超限或本次
                // 总量超限一律拒绝（不入待拉取清单、不通知前端、不弹小窗）。
                // 0 表示不限制（与其它「0=关闭」配置项语义一致）。
                if let Some(cap) = self.incoming_size_cap_bytes() {
                    if let Some(f) = files.iter().find(|f| !f.is_dir && f.file_size > cap) {
                        tracing::warn!(
                            "拒绝来自 {device_name} 的文件 Offer {transfer_id}：单文件 {} MiB 超过上限 {} MiB（name={}）",
                            f.file_size / (1024 * 1024),
                            cap / (1024 * 1024),
                            f.file_name
                        );
                        return;
                    }
                    if total > cap {
                        tracing::warn!(
                            "拒绝来自 {device_name} 的文件 Offer {transfer_id}：本次总量 {} MiB 超过上限 {} MiB",
                            total / (1024 * 1024),
                            cap / (1024 * 1024)
                        );
                        return;
                    }
                }
                // 自动拉取需同时满足：总开关 auto_pull_enabled 开启 且 总大小严格小于阈值。
                // 拷贝端自身已被上面的 device_id 守卫排除，所以这里一定是「其它端」。
                let auto_pull = self.should_auto_pull(total);
                let offer_received_at = now_ms();
                self.pending_offers.lock().insert(
                    transfer_id.clone(),
                    PendingOffer {
                        transfer_id: transfer_id.clone(),
                        device_id: device_id.clone(),
                        device_name: device_name.clone(),
                        files: files.clone(),
                        top_names: top_names.clone(),
                        has_folder,
                        auto_pull,
                        received_at: offer_received_at,
                    },
                );
                Self::track_and_trim(
                    &self.pending_offers,
                    &self.pending_offer_order,
                    &transfer_id,
                    MAX_PENDING_OFFERS,
                    "待拉取清单（pending_offers）",
                );
                // 全局上限（两份清单合计 ≤ MAX_RECEIVED_OFFERS）：插入后统一裁剪，
                // 超出的按到达时间丢弃最旧的一条。
                self.enforce_global_cap();
                if let Some(app) = self.app.lock().clone() {
                    let _ = app.emit(
                        "file-offer",
                        serde_json::json!({
                            "transfer_id": transfer_id,
                            "device_id": device_id,
                            "device_name": device_name,
                            "top_names": top_names,
                            "has_folder": has_folder,
                            "received_at": offer_received_at,
                            "files": files.iter().map(|f| serde_json::json!({
                                "file_name": f.file_name,
                                "file_size": f.file_size,
                                "is_dir": f.is_dir,
                                "relative_path": f.relative_path,
                            })).collect::<Vec<_>>(),
                            "total_size": total,
                            "auto_pull": auto_pull,
                        }),
                    );
                }
                // 收到任何远端文件 Offer 都弹出托盘小窗（不抢焦点、置顶），
                // 无论自动拉取还是手动拉取都给出「有文件到达」的可见反馈。
                tracing::info!(
                    "收到来自 {} 的文件 Offer: {} 项, 总大小 {} B, auto_pull={}",
                    device_name,
                    files.len(),
                    total,
                    auto_pull
                );
                if let Some(app) = self.app.lock().clone() {
                    Self::show_pull_toast(&app);
                }
                // 小于阈值的传输自动拉取：直接走与手动拉取相同的链路（写盘 + 写本机剪贴板）。
                if auto_pull {
                    let hub = self.clone();
                    let tid = transfer_id.clone();
                    tauri::async_runtime::spawn(async move {
                        hub.pull_files(tid).await;
                    });
                }
            }
            FileFrame::PullRequest {
                transfer_id,
                file_indices,
            } => {
                // 本端是发送方：流式读取本地文件并发片
                let offer = self.active_offers.lock().get(&transfer_id).cloned();
                let Some(offer) = offer else {
                    tracing::warn!("收到拉取请求但本端没有该传输 {transfer_id}");
                    return;
                };
                let tx = tx.clone();
                let chunk_size = self.chunk_size;
                // 传输结束后要从 active_offers 摘掉，需持有 hub 的 Arc 副本
                // （handle_file_frame 的 self 就是 Arc<Self>）。
                let hub = self.clone();
                tauri::async_runtime::spawn(async move {
                    // 失败清单：(下标, 原因)。用于末尾发 Error 帧告知接收方，
                    // 避免「静默跳过 + 照发 Complete」让对端误以为全部成功。
                    let mut failed: Vec<(usize, String)> = Vec::new();
                    for &idx in &file_indices {
                        if idx >= offer.local_paths.len() {
                            continue;
                        }
                        let path = &offer.local_paths[idx];
                        let expect = offer.files.get(idx);
                        // 拉取前二次校验：原文件在「复制 → 拉取」之间可能已被删除、
                        // 移动或改写。大小/修改时间任一不符即中止该文件，不发送可能
                        // 已经漂移的内容（否则对端拿到的是与元数据不匹配的文件）。
                        if let Ok(md) = std::fs::metadata(path) {
                            if let Some(e) = expect {
                                // 取不到修改时间（极罕见）时**跳过** mtime 这项校验：
                                // 不能因为读不到 mtime（此时若兜底成 0）就把文件误判成
                                // 「已被修改」而拒发——宁可放行，也不误伤正常文件。
                                let mtime = md
                                    .modified()
                                    .ok()
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                    .map(|d| d.as_secs());
                                if md.len() != e.file_size {
                                    failed.push((
                                        idx,
                                        format!(
                                            "大小不符（清单 {} 字节，现为 {} 字节）",
                                            e.file_size,
                                            md.len()
                                        ),
                                    ));
                                    continue;
                                }
                                if let Some(mtime) = mtime {
                                    if e.modified_at > 0 && mtime != e.modified_at {
                                        failed.push((
                                            idx,
                                            "文件在复制后被修改，已拒绝发送".to_string(),
                                        ));
                                        continue;
                                    }
                                }
                            }
                        } else {
                            failed.push((idx, "原文件已不存在（可能被删除或移动）".to_string()));
                            continue;
                        }
                        match tokio::fs::File::open(path).await {
                            Ok(mut file) => {
                                use tokio::io::AsyncReadExt;
                                let mut offset: u64 = 0;
                                let mut buf = vec![0u8; chunk_size];
                                // 读取本身失败时已记入 failed，避免下文「发出字节 < 声明」
                                // 再补报一条重复原因
                                let mut read_failed = false;
                                loop {
                                    match file.read(&mut buf).await {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let data = buf[..n].to_vec();
                                            // 文件分片必须走 `send().await`（背压）：
                                            // 队列满时等对端消费，而**绝不能** try_send 丢弃——
                                            // 丢一片就等于传输损坏。信令类消息才允许丢。
                                            if tx
                                                .send(Outgoing::File(FileFrame::Chunk(
                                                    FileChunkResponsePayload {
                                                        transfer_id: transfer_id.clone(),
                                                        file_index: idx,
                                                        offset,
                                                        data,
                                                    },
                                                )))
                                                .await
                                                .is_err()
                                            {
                                                // 出站队列关闭 = 对端连接已断。此处无法再发
                                                // Error / Complete，只能留痕：否则发送任务
                                                // 静默退出，接收方只剩 60s 空闲超时可用。
                                                tracing::warn!(
                                                    "传输 {transfer_id} 分片发送中止：出站队列已关闭，第 {idx} 个文件停在 {offset} 字节"
                                                );
                                                return;
                                            }
                                            offset += n as u64;
                                        }
                                        Err(e) => {
                                            read_failed = true;
                                            tracing::warn!("读文件失败 {}: {e}", path.display());
                                            failed.push((idx, format!("读取中断: {e}")));
                                            break;
                                        }
                                    }
                                }
                                // 读到 EOF 后核对「实际发出的字节」与清单声明值。
                                // `metadata().len()` 报的是文件系统登记大小，可能大于实际可读
                                // 内容：文件正被更新程序写入、或位于云同步目录的按需下载占位符
                                // 时，`read` 会在中途返回 0，分片序列提前结束。若不在此拦下，
                                // 发送端会照常发 Complete，接收端只能报「大小与声明不符
                                // （可能被截断）」，把源头问题误算到传输链路上。
                                if let Some(e) = expect {
                                    if !read_failed && offset != e.file_size {
                                        tracing::warn!(
                                            "文件 {} 只发出 {offset} 字节（清单声明 {} 字节）：源文件可能正在被写入或尚未完整下载",
                                            path.display(),
                                            e.file_size
                                        );
                                        failed.push((
                                            idx,
                                            format!(
                                                "源文件只能读到 {offset} 字节（声明 {}），可能正在被写入或尚未完整下载",
                                                e.file_size
                                            ),
                                        ));
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!("打开文件失败 {}: {e}", path.display());
                                failed.push((idx, format!("无法读取: {e}")));
                            }
                        }
                    }
                    // 有失败项：先发 Error 让接收方知情，再发 Complete 结束落盘任务
                    // （Complete 必须发，否则接收方的写盘任务会一直挂等）。
                    if !failed.is_empty() {
                        let names: Vec<String> = failed
                            .iter()
                            .map(|(i, why)| {
                                let n = offer
                                    .files
                                    .get(*i)
                                    .map(|f| f.file_name.clone())
                                    .unwrap_or_else(|| format!("#{i}"));
                                format!("{n}：{why}")
                            })
                            .collect();
                        let msg = format!("{} 个文件未能传输：{}", failed.len(), names.join("；"));
                        tracing::error!("传输 {transfer_id} {msg}");
                        send_payload(
                            &tx,
                            "传输失败通知",
                            &transfer_id,
                            Outgoing::File(FileFrame::Error {
                                transfer_id: transfer_id.clone(),
                                message: msg,
                                failed_indices: failed.iter().map(|(i, _)| *i).collect(),
                            }),
                        )
                        .await;
                    }
                    // 完成通知必须可见地记录失败：丢弃会让接收方只能靠空闲超时收场
                    send_payload(
                        &tx,
                        "传输完成通知",
                        &transfer_id,
                        Outgoing::File(FileFrame::Complete {
                            transfer_id: transfer_id.clone(),
                        }),
                    )
                    .await;
                    // 传输结束即清理：此前只在 PullCancel 时移除，成功传输后会一直
                    // 留着原文件路径，进程不重启就持续累积。
                    hub.active_offers.lock().remove(&transfer_id);
                    hub.active_offer_order.lock().retain(|k| k != &transfer_id);
                    tracing::info!("传输 {transfer_id} 分片发送完毕");
                });
            }
            FileFrame::PullCancel { transfer_id } => {
                Self::forget_key(&self.active_offers, &self.active_offer_order, &transfer_id);
                self.active_pulls.lock().remove(&transfer_id);
            }
            FileFrame::Error {
                transfer_id,
                message,
                failed_indices,
            } => {
                // 发送方明确告知「有文件没传成」。此前协议无此帧，接收方只能看到
                // Complete，误以为全部成功。这里补日志 + 前端事件，让失败可见。
                tracing::warn!("对端传输 {transfer_id} 报错：{message}");
                let failed_files: Vec<String> = failed_indices
                    .iter()
                    .filter_map(|i| {
                        self.active_pulls
                            .lock()
                            .get(&transfer_id)
                            .and_then(|s| s.files.get(*i))
                            .map(|f| f.file_name.clone())
                    })
                    .collect();
                if let Some(app) = self.app.lock().clone() {
                    let _ = app.emit(
                        "file-pull-error",
                        serde_json::json!({
                            "transfer_id": transfer_id,
                            "message": message,
                            "failed_files": failed_files,
                        }),
                    );
                }
            }
            FileFrame::Complete { transfer_id } => {
                // 完成即摘除条目：写盘任务收到 None 后收尾。不摘除会导致
                // active_pulls 随成功拉取逐次泄漏，且陈旧条目会被 cancel_pull
                // 命中——误删已经成功收到、可能已写入剪贴板的文件。
                let ctx_opt = self
                    .active_pulls
                    .lock()
                    .remove(&transfer_id)
                    .map(|s| s.chunk_tx);
                if let Some(ctx) = ctx_opt {
                    let _ = ctx.send(None).await;
                }
            }
            FileFrame::Chunk(payload) => {
                let tx_opt = self
                    .active_pulls
                    .lock()
                    .get(&payload.transfer_id)
                    .map(|s| s.chunk_tx.clone());
                if let Some(ctx) = tx_opt {
                    if ctx.send(Some(payload)).await.is_err() {
                        tracing::warn!("写盘任务已退出，丢弃分片");
                    }
                } else {
                    tracing::warn!("收到未知传输的分片 {}", payload.transfer_id);
                }
            }
        }
    }

    /// 接收方点击「拉取」：建立落盘任务、发拉取请求，分片到位后写入 `sync_dir`，
    /// 收到需手动拉取的 Offer 时，把预声明的 pull-toast 小窗口定位到屏幕右下角并弹出。
    /// Windows 上直接用 Win32 ShowWindow 强制显示：Tauri 的 show()/set_focus() 在 RDP
    /// 会话下不可靠（前台权限被系统拒绝）。用 SW_SHOWNOACTIVATE + TOPMOST 既弹出置顶、
    /// 又不抢输入焦点（不打断打字）。非 Windows 回退到 Tauri 原生 show。
    #[cfg(windows)]
    pub fn show_pull_toast(app: &AppHandle) {
        use windows::Win32::Foundation::{HWND, RECT};
        use windows::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowRect, IsIconic, IsWindowVisible, SetWindowPos, ShowWindow, HWND_TOPMOST,
            SWP_NOACTIVATE, SWP_NOSIZE, SW_SHOWNOACTIVATE,
        };
        const MARGIN: i32 = 16;
        let Some(w) = app.get_webview_window("pull-toast") else {
            tracing::warn!("pull-toast 窗口未找到，无法弹出待拉取小窗");
            return;
        };
        let Ok(h) = w.hwnd() else {
            tracing::warn!("show_pull_toast: 取不到 pull-toast 的 HWND");
            return;
        };
        // Tauri hwnd() 返回的 HWND 与 windows 0.58 的 HWND 未必是同一 crate 别名，
        // 统一转成 *mut c_void 再包成 windows 0.58 的 HWND，确保 ShowWindow 类型匹配。
        let hwnd = HWND(h.0);
        unsafe {
            // 先显示再定位：从未显示过的窗口 GetWindowRect 可能返回无效矩形。
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            // 窗口实际尺寸（物理像素）。绝不硬编码 tauri.conf.json 里的 340x200 逻辑尺寸：
            // 高 DPI 下逻辑尺寸会被放大（实测 1.5625 倍 → 532x311），写死会把窗口推出屏幕外
            // （历史 bug：右边越界 176px、底部越界 47px，导致页脚倒计时和右上角 × 都被切掉）。
            let mut rc: RECT = std::mem::zeroed();
            let _ = GetWindowRect(hwnd, &mut rc);
            let ww = (rc.right - rc.left).max(1);
            let wh = (rc.bottom - rc.top).max(1);

            // 取「窗口所在显示器」的工作区：rcWork 已排除任务栏（不管任务栏在上下左右），
            // 且天然支持多显示器与负坐标；与主屏尺寸无关。与 SetWindowPos 同为物理坐标系。
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                let work = mi.rcWork;
                let mut x = work.right - ww - MARGIN;
                let mut y = work.bottom - wh - MARGIN;
                // 兜底夹紧：窗口比工作区还大时，至少保证左上角可见
                if x < work.left {
                    x = work.left;
                }
                if y < work.top {
                    y = work.top;
                }
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);

                let mut after: RECT = std::mem::zeroed();
                let _ = GetWindowRect(hwnd, &mut after);
                let vis = IsWindowVisible(hwnd).as_bool();
                let ico = IsIconic(hwnd).as_bool();
                let inside = after.right <= work.right
                    && after.bottom <= work.bottom
                    && after.left >= work.left
                    && after.top >= work.top;
                tracing::info!(
                    "show_pull_toast: 窗口 {}x{} 定位=({}, {}) 实际rect=({},{})-({},{}) work=({},{})-({},{}) 完全可见={inside} visible={vis} iconic={ico}",
                    ww, wh, x, y,
                    after.left, after.top, after.right, after.bottom,
                    work.left, work.top, work.right, work.bottom
                );
            } else {
                tracing::warn!("show_pull_toast: GetMonitorInfoW 失败，跳过定位（窗口已显示）");
            }
        }
    }

    /// macOS：把待拉取小窗提升到「所有桌面(Space)都可见 + 浮于全屏应用之上」。
    ///
    /// 关键背景：Tauri 的 `alwaysOnTop` 只是普通 floating level，**默认不会加入所有 Space**。
    /// macOS 上全屏 App 独占一个 Space，其他 Space 的窗口不会显示——于是窗口
    /// `is_visible()==true`，用户却**完全看不到**（这正是反复"不弹"的元凶之一）。
    /// 这里用原生 API 补上 `CanJoinAllSpaces` + `FullScreenAuxiliary`，并提到
    /// `NSStatusWindowLevel`，确保任何桌面/全屏场景下都能看见。
    #[cfg(target_os = "macos")]
    unsafe fn raise_ns_window(w: &tauri::WebviewWindow) {
        use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior};

        let Ok(raw) = w.ns_window() else {
            tracing::warn!("show_pull_toast(macos): 取不到 NSWindow，跳过原生提升");
            return;
        };
        let ptr = raw as *mut NSWindow;
        if ptr.is_null() {
            tracing::warn!("show_pull_toast(macos): NSWindow 指针为空，跳过原生提升");
            return;
        }
        let win = &*ptr;
        win.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary,
        );
        win.setLevel(objc2_app_kit::NSStatusWindowLevel);
        win.orderFrontRegardless();
        tracing::info!("show_pull_toast(macos): 已原生提升（全 Space + NSStatusWindowLevel）");
    }

    #[cfg(not(windows))]
    pub fn show_pull_toast(app: &AppHandle) {
        let Some(w) = app.get_webview_window("pull-toast") else {
            tracing::warn!("pull-toast 窗口未找到，无法弹出待拉取小窗");
            return;
        };
        // macOS 菜单栏在屏幕顶部、托盘菜单在右上角：小窗定位到「屏幕右上角」并跟随托盘，
        // 而非右下角。show() 之后必须 set_focus() 才能把窗口真正提到最前（历史可用版本
        // 8de16b1 即 show()+set_focus()，去掉后 macOS 上小窗落不到前台）。
        const WIN_W: i32 = 340;
        const MARGIN: i32 = 16;
        const TOP: i32 = 28; // 顶栏高度 + 间距，避免被菜单栏遮挡
        if let Ok(Some(mon)) = app.primary_monitor() {
            // 关键：Monitor::size() 返回「物理像素」，而窗口尺寸/坐标用的是「逻辑像素」。
            // 必须用 scale_factor 换算，否则在 Retina 等高 DPI 屏上窗口会被推出屏幕外
            // （此前一直不弹的根因：物理宽 3840 减去逻辑宽 340 得到的坐标远超逻辑屏宽 1920）。
            let scale = mon.scale_factor();
            let screen_w = ((mon.size().width as f64) / scale) as i32; // 逻辑屏宽
            let x = screen_w - WIN_W - MARGIN; // 屏幕右侧
            let y = TOP; // 顶部（逻辑坐标）
            let _ = w.set_position(tauri::Position::Logical(tauri::LogicalPosition {
                x: x as f64,
                y: y as f64,
            }));
            tracing::info!(
                "show_pull_toast(macos): 定位 x={x} y={y}（逻辑屏宽 {screen_w}, scale {scale}）"
            );
        } else {
            tracing::warn!("show_pull_toast(macos): 取不到主显示器，使用默认位置");
        }
        tracing::info!("show_pull_toast: 弹出待拉取小窗 (macos, 右上角)");
        let _ = w.show();
        // 原生提升：加入所有 Space + 浮于全屏应用之上，解决「is_visible()==true 却看不到」。
        //
        // 必须派发到主线程执行！AppKit 严禁在非主线程操作 NSWindow，而本函数是从 tokio
        // 工作线程（handle_file_frame）调用的 —— 之前直接在子线程调用会让**整个进程崩溃**
        // （实测现象：日志打到 "弹出待拉取小窗" 后进程直接消失，无任何 panic 信息）。
        #[cfg(target_os = "macos")]
        {
            let w2 = w.clone();
            let app2 = app.clone();
            let _ = app2.run_on_main_thread(move || unsafe {
                Self::raise_ns_window(&w2);
            });
        }
        // set_focus() 对可见性是**必需**的：实测去掉后小窗虽然 is_visible()==true，
        // 但屏幕上根本看不到（截图近白占比 0.004 vs 正常 0.549）。
        // 副作用是 App 会被激活，小窗 hide 后 macOS 会把主窗口顶上来 ——
        // 该副作用由 `hide_pull_toast` 命令做补偿（必要时重新隐藏主窗口）。
        let _ = w.set_focus();
        if let Ok(vis) = w.is_visible() {
            let foc = w.is_focused().unwrap_or(false);
            tracing::info!("show_pull_toast(macos): 弹出后 visible={vis} focused={foc}");
        }
    }

    pub async fn pull_files(self: Arc<Self>, transfer_id: String) {
        let app = self.app.lock().clone();
        let offer = {
            let mut g = self.pending_offers.lock();
            match g.remove(&transfer_id) {
                Some(o) => o,
                None => {
                    tracing::warn!("拉取失败：找不到传输 {transfer_id}");
                    // 传输已不在待拉取清单（被留存上限淘汰、或已被拉取过）。必须显式
                    // 告知前端——否则用户点「拉取」后毫无反应，完全无从判断原因。
                    if let Some(a) = &app {
                        let _ = a.emit(
                            "file-pull-error",
                            serde_json::json!({
                                "transfer_id": transfer_id,
                                "message": "该传输已失效（可能已被清理或已拉取过），请让对端重新复制",
                                "failed_files": [],
                                // fatal：不会有 complete 跟随；stale：条目在后端已不存在，
                                // 前端应把它从待拉取列表移除，避免留下点不动的死条目
                                "fatal": true,
                                "stale": true,
                            }),
                        );
                    }
                    return;
                }
            }
        };
        self.pending_offer_order
            .lock()
            .retain(|k| k != &transfer_id);
        let peer_tx = {
            let g = self.peers.lock();
            match g.get(&offer.device_id) {
                Some(p) => p.tx.clone(),
                None => {
                    tracing::warn!("拉取失败：对端 {} 未连接", offer.device_id);
                    // 同样要让用户看见：条目仍在待拉取列表里，等对端重连后可直接重试，
                    // 但静默返回会让「点了没反应」看起来像程序坏了。
                    if let Some(a) = &app {
                        let _ = a.emit(
                            "file-pull-error",
                            serde_json::json!({
                                "transfer_id": transfer_id,
                                "message": format!(
                                    "对端「{}」当前未连接，已从待拉取列表移除；请让对方重新复制一次",
                                    offer.device_name
                                ),
                                "failed_files": [],
                                "fatal": true,
                            }),
                        );
                    }
                    // 失败即终结（用户要求 2026-09-23）：**不放回**待拉取清单。
                    // 此前放回是为了「对端重连后可再试」，但那会让列表里留下点不动的条目、
                    // 多条时用户也分不清是哪条失败。现在与跨 LAN 侧一致：想再要就重新复制。
                    tracing::info!("拉取失败（对端未连接）：条目已从待拉取清单移除 {transfer_id}");
                    return;
                }
            }
        };
        // app 句柄已在函数开头取过（失败路径也要用），此处不再重复绑定
        let sync_dir = self.resolve_sync_dir(app.as_ref());
        // 落盘目录：`sync_dir/<设备名>/` —— 文件平铺、同名覆盖。
        // 对端提供的 `relative_path` / `transfer_id` **一律不参与路径构造**：
        // 它们不受信，直接 join 会造成路径穿越 / 绝对路径替换（`PathBuf::join`
        // 遇到绝对路径会整体丢弃前缀）。详见 `transfer::paths` 模块说明。
        let root = sync_dir.join(crate::transfer::paths::safe_segment(&offer.device_name));
        if let Err(e) = std::fs::create_dir_all(&root) {
            tracing::warn!("创建接收目录失败（后续落盘可能失败）: {e}");
        }
        let total: u64 = offer.files.iter().map(|f| f.file_size).sum();
        let (chunk_tx, mut chunk_rx) =
            tokio::sync::mpsc::channel::<Option<FileChunkResponsePayload>>(32);
        let cancelled_flag = Arc::new(AtomicBool::new(false));
        self.active_pulls.lock().insert(
            transfer_id.clone(),
            PullState {
                chunk_tx: chunk_tx.clone(),
                target_dir: root.clone(),
                files: offer.files.clone(),
                device_id: offer.device_id.clone(),
                total_bytes: total,
                cancelled: cancelled_flag.clone(),
            },
        );
        send_payload(
            &peer_tx,
            "拉取请求",
            &offer.device_id,
            Outgoing::File(FileFrame::PullRequest {
                transfer_id: transfer_id.clone(),
                file_indices: (0..offer.files.len()).collect(),
            }),
        )
        .await;
        if let Some(a) = &app {
            let _ = a.emit(
                "file-pull-start",
                serde_json::json!({
                    "transfer_id": transfer_id,
                    "device_name": offer.device_name,
                    "total_size": total,
                    "target_dir": root.to_string_lossy(),
                    // P2P 拉取走已建立的直连通道，路由从 start 起就确定为内网，
                    // 前端徽标无需等首个进度帧
                    "route": "lan",
                }),
            );
        }
        // 写盘任务
        let hub_for_cleanup = self.clone();
        let engine = self.engine.clone();
        let tid = transfer_id.clone();
        let device_name = offer.device_name.clone();
        // 捕获文件清单供完成事件携带（offer 即将被 move）
        let file_details: Vec<serde_json::Value> = offer
            .files
            .iter()
            .map(|f| {
                serde_json::json!({
                    "name": f.file_name,
                    "size": f.file_size,
                    "is_dir": f.is_dir,
                })
            })
            .collect();
        // 目标路径：设备名目录下平铺（同名覆盖）；目录条目用 None 占位，跳过不写
        let targets: Vec<Option<PathBuf>> = offer
            .files
            .iter()
            .map(|f| {
                if f.is_dir {
                    None
                } else {
                    Some(root.join(crate::transfer::paths::safe_segment(&f.file_name)))
                }
            })
            .collect();
        // 声明尺寸：用于校验对端提供的 offset/data 长度，防止构造超大稀疏文件
        let declared_sizes: Vec<u64> = offer.files.iter().map(|f| f.file_size).collect();
        // 入站上限（纵深防御：Offer 入口已拦一次，这里再拦一次，防止「声明值被篡改」
        // 或绕过 Offer 校验的历史条目）——0 表示不限制
        let write_cap = self.incoming_size_cap_bytes().unwrap_or(u64::MAX);
        tauri::async_runtime::spawn(async move {
            // 条目清理守卫：写盘任务无论从哪条路径退出（完成/取消/空闲超时/写盘
            // 失败）都摘除 active_pulls 条目，杜绝泄漏与陈旧条目误删文件
            struct EntryGuard<F: FnMut()>(F);
            impl<F: FnMut()> Drop for EntryGuard<F> {
                fn drop(&mut self) {
                    (self.0)();
                }
            }
            let tid_cleanup = tid.clone();
            let _entry_guard = EntryGuard(|| {
                hub_for_cleanup.active_pulls.lock().remove(&tid_cleanup);
            });
            use tokio::io::AsyncSeekExt;
            use tokio::io::AsyncWriteExt;
            let mut written: u64 = 0;
            // 已落盘文件：Vec 保序（写剪贴板的粘贴顺序），HashSet 做 O(1) 去重
            let mut received: Vec<PathBuf> = Vec::new();
            let mut received_seen: HashSet<PathBuf> = HashSet::new();
            let mut last_progress_at = std::time::Instant::now();
            let mut last_progress_pct: u32 = 0;
            loop {
                // 空闲超时：对端中途消失（既不发完成帧也不断开连接）时，
                // 不设超时的话这个落盘任务会一直挂着，白占内存与半截文件。
                let chunk = match tokio::time::timeout(PULL_IDLE_TIMEOUT, chunk_rx.recv()).await {
                    // recv() 外层 Some=通道有消息、内层 None=发送方标记结束
                    Ok(Some(inner)) => inner,
                    Ok(None) => break,
                    Err(_) => {
                        tracing::warn!(
                            "拉取 {tid} 空闲超时（{:?} 无数据），中止落盘任务",
                            PULL_IDLE_TIMEOUT
                        );
                        break;
                    }
                };
                let Some(payload) = chunk else {
                    break;
                };
                // 用户已取消：立即停止消费分片。cancel_pull 已删除半截文件，
                // 这里若继续写入会把刚删除的文件重新写出来（竞态）。
                if cancelled_flag.load(Ordering::Relaxed) {
                    break;
                }
                // 越界索引 / 目录条目（None）直接忽略
                let Some(path) = targets.get(payload.file_index).and_then(|p| p.as_ref()) else {
                    continue;
                };
                // offset 由对端提供：限制在声明尺寸内，避免稀疏文件与越界覆写
                let declared = declared_sizes.get(payload.file_index).copied().unwrap_or(0);
                let end = payload.offset.saturating_add(payload.data.len() as u64);
                // declared==0（空文件）也必须无任何分片——之前的
                // `declared > 0 &&` 前置条件使 0 尺寸条目完全绕过校验，
                // 恶意对端可借此构造超大稀疏文件
                if end > declared {
                    tracing::warn!(
                        "分片越界已丢弃 index={} offset={} len={} declared={declared}",
                        payload.file_index,
                        payload.offset,
                        payload.data.len()
                    );
                    continue;
                }
                // 纵深防御：即便声明值本身超限（例如 Offer 校验被绕过或声明被篡改），
                // 也不允许写超过配置上限的偏移（0 = 不限制时 write_cap 为 u64::MAX）
                if end > write_cap {
                    tracing::warn!(
                        "分片超出配置的文件大小上限已丢弃 index={} offset={} len={} cap={write_cap}",
                        payload.file_index,
                        payload.offset,
                        payload.data.len()
                    );
                    continue;
                }
                // 落盘失败必须留痕：此前 open / seek / write 全部静默，写不进去只表现为
                // 最终的「大小与声明不符」，无法区分是发送端少发了还是本机没写成。
                match tokio::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(path)
                    .await
                {
                    Ok(mut file) => {
                        if let Err(e) = file.seek(std::io::SeekFrom::Start(payload.offset)).await {
                            tracing::warn!(
                                "拉取 {tid} 定位落盘文件失败（{} offset={}）：{e}",
                                path.display(),
                                payload.offset
                            );
                        }
                        match file.write_all(&payload.data).await {
                            Ok(()) => {
                                written += payload.data.len() as u64;
                                if received_seen.insert(path.clone()) {
                                    received.push(path.clone());
                                }
                            }
                            Err(e) => tracing::warn!(
                                "拉取 {tid} 写盘失败（{} offset={} len={}）：{e}",
                                path.display(),
                                payload.offset,
                                payload.data.len()
                            ),
                        }
                    }
                    Err(e) => tracing::warn!(
                        "拉取 {tid} 打开落盘文件失败（{} offset={}）：{e}",
                        path.display(),
                        payload.offset
                    ),
                }
                // 节流上报进度：每 ≥5% 或间隔 ≥200ms 至多 emit 一次，避免事件洪峰
                let pct = (written * 100 / total.max(1)) as u32;
                let now = std::time::Instant::now();
                if pct.saturating_sub(last_progress_pct) >= 5
                    || now.duration_since(last_progress_at) >= std::time::Duration::from_millis(200)
                {
                    last_progress_pct = pct;
                    last_progress_at = now;
                    if let Some(a) = &app {
                        let _ = a.emit(
                            "file-pull-progress",
                            serde_json::json!({
                                "transfer_id": tid,
                                "received": written,
                                "total": total,
                                "percent": pct,
                                // P2P 拉取走已建立的直连通道（局域网/直连 IP），恒为内网
                                "route": "lan",
                            }),
                        );
                    }
                }
            }
            // 落盘完成：自动写本机剪贴板（带内容哈希回声抑制，避免触发新一轮 Offer 广播）。
            // 用户已取消时跳过：既不写剪贴板（半截文件没意义），也不发完成事件
            // （取消收口已由 cancel_pull 的 file-pull-cancelled 事件完成）。
            if !received.is_empty() && !cancelled_flag.load(Ordering::Relaxed) {
                // 完整性校验：对端可能中途「发完就断」或干脆声明一个比实际更大的尺寸
                //（此前接收方只做「分片不越界」校验，从不校验最终落盘大小），
                // 结果是用户拿到打不开/被截断的文件却看到「已完成」。这里逐一比对
                // 实际大小与声明大小，不符则记日志并向前端报「部分文件传输失败」
                //（不删除文件：半截数据总比什么都没有更有价值，且用户可重试）。
                let mut mismatch: Vec<String> = Vec::new();
                for (idx, path) in targets.iter().enumerate() {
                    let Some(path) = path else { continue };
                    let declared = declared_sizes.get(idx).copied().unwrap_or(0);
                    let Ok(meta) = tokio::fs::metadata(path).await else {
                        continue;
                    };
                    if meta.len() != declared {
                        let name = offer.files.get(idx).map(|f| f.file_name.clone());
                        mismatch.push(format!(
                            "{}（声明 {} B，实际 {} B）",
                            name.unwrap_or_else(|| format!("#{idx}")),
                            declared,
                            meta.len()
                        ));
                    }
                }
                if !mismatch.is_empty() {
                    tracing::warn!("拉取 {tid} 落盘大小与声明不符：{}", mismatch.join("；"));
                    if let Some(a) = &app {
                        let _ = a.emit(
                            "file-pull-error",
                            serde_json::json!({
                                "transfer_id": tid,
                                "message": format!(
                                    "{} 个文件大小与声明不符（可能被截断）：{}",
                                    mismatch.len(),
                                    mismatch.join("；")
                                ),
                                "failed_files": mismatch,
                                // 非致命：随后仍会发 complete 收口，前端据此把条目移出
                                "fatal": false,
                            }),
                        );
                    }
                }
                // 抑制「拉取完成后自动写本机剪贴板」被本地监听误判为新的文件拷贝而回环广播：
                // 记录本次写出路径的哈希，处理任务在检测到变化、且读到的路径哈希与之一致时，
                // 即视为本机刚写入的回声而丢弃，不广播 Offer。与文本/图片经 `last_emitted`
                // 内容哈希去重的思路完全一致——基于内容哈希、不依赖监听线程的触发时机，
                // 彻底消除「Mac 复制 → Windows 拉取 → Mac 又看到同一文件」的回环。
                engine.suppress_next_file_offer(&received);
                let _ = engine.clipboard().write_file_paths(&received).await;
            }
            // 收尾：显式上报 100%。快传输时节流（≥5%/≥200ms）可能永远没机会上报末帧，
            // 导致前端进度条卡在 0%、且从未看到 100% 就直接关闭。
            // 取消路径跳过 100% 与 complete 事件：前端已由 file-pull-cancelled 收口，
            // 再发 complete 会把「已取消」覆盖成「已保存」。
            if cancelled_flag.load(Ordering::Relaxed) {
                tracing::info!("拉取 {tid} 已取消，写盘任务退出（写入 {written} 字节后终止）");
                // 复删半截文件：cancel_pull 删除后，写盘任务可能在标志可见前
                // 又写入了个别分片，这里兜底清干净
                for p in targets.iter().flatten() {
                    let _ = std::fs::remove_file(p);
                }
                return;
            }
            if let Some(a) = &app {
                let _ = a.emit(
                    "file-pull-progress",
                    serde_json::json!({
                        "transfer_id": tid,
                        "received": total,
                        "total": total,
                        "percent": 100u32,
                        "route": "lan",
                    }),
                );
            }
            if let Some(a) = &app {
                let _ = a.emit(
                    "file-pull-complete",
                    serde_json::json!({
                        "transfer_id": tid,
                        "device_name": device_name,
                        "target_dir": root.to_string_lossy(),
                        "file_count": received.len(),
                        "files": file_details,
                        "pulled_at": now_secs(),
                        "route": "lan",
                    }),
                );
            }
            tracing::info!("拉取 {tid} 完成，共写入 {written} 字节");
        });
    }

    /// 取消本端发起的拉取（P2P）：立即终止落盘任务，并通知发送方停止发分片。
    ///
    /// 步骤：
    /// 1. 置位 `cancelled` 标记 + 从 `active_pulls` 摘除条目 —— 落盘任务持有的
    ///    `chunk_rx` 对端无人再写，`recv()` 返回 None 自然退出；摘除后后续到达的
    ///    Chunk 命中「收到未知传输的分片」分支被丢弃，传输即刻断流。
    /// 2. 向发送方发 `PullCancel` 帧 —— 对端收到后清理自己的发送任务。
    /// 3. 发 `file-pull-cancelled` 事件给前端收口（P2P 路径的取消没有 complete 帧，
    ///    前端「拉取中」条目必须靠此事件退出）。
    pub fn cancel_pull(&self, transfer_id: &str) {
        let removed = self.active_pulls.lock().remove(transfer_id);
        let Some(st) = removed else {
            // 本端已无该传输：可能是「已完成/已失败」的终态条目，也可能是从未真正启动
            // 的兜底条目（前端据 `file-pull-start` 建立、后端已无对应 active_pulls 项）。
            // 两种情况下前端点「取消」都应得到明确收口 —— 早先这里直接 return，
            // 什么都不发，于是「取消」在小窗里表现为点了没反应，条目永久停在
            // 「等待任务完成后关闭…」（2026-10-14 用户实测：跨天不消失）。
            // 取消是幂等的：终态条目收到 cancelled 会把它从「拉取中」摘除并展示「已取消」，
            // 万一随后还有 complete 到达，它也只覆盖成「已保存」，不会造成错误状态。
            tracing::info!(
                "取消拉取：本端已无进行中的传输 {transfer_id}，仍向前端补发 cancelled 收口"
            );
            if let Some(app) = self.app.lock().clone() {
                let _ = app.emit(
                    "file-pull-cancelled",
                    serde_json::json!({ "transfer_id": transfer_id }),
                );
            }
            return;
        };
        // 先置位再摘除：写盘任务退出时据此跳过「写剪贴板 + 发完成事件」收尾
        st.cancelled.store(true, Ordering::Relaxed);
        // 清掉已写入的半截落盘文件（用户取消即不要这些数据）。
        // 与落盘同源：目标一律由 safe_segment 重新计算，绝不使用对端的 relative_path。
        for f in &st.files {
            if f.is_dir {
                continue;
            }
            let p = st
                .target_dir
                .join(crate::transfer::paths::safe_segment(&f.file_name));
            let _ = std::fs::remove_file(p);
        }
        let device_id = st.device_id.clone();
        // 通知发送方停止发分片（尽力而为：对端不在线就默默放弃）
        if !device_id.is_empty() {
            let peer_tx = {
                let g = self.peers.lock();
                g.get(&device_id).map(|p| p.tx.clone())
            };
            if let Some(tx) = peer_tx {
                let _ = tx.try_send(Outgoing::File(FileFrame::PullCancel {
                    transfer_id: transfer_id.to_string(),
                }));
            }
        }
        if let Some(app) = self.app.lock().clone() {
            let _ = app.emit(
                "file-pull-cancelled",
                serde_json::json!({ "transfer_id": transfer_id }),
            );
        }
        // 取消即**彻底删除**：该条目在拉取开始时已从 pending_offers 摘除，这里不再退回，
        // 也不在任何窗口重新出现（用户明确要求「取消就直接把它从所有位置删除不需要出现」）。
        // 代价：想再要这个文件只能让对端重新复制（Linux 发送方复制同一文件不会再触发通知，
        // 那种情况下需要先复制别的文件打破哈希抑制）。
        tracing::info!("拉取 {transfer_id} 已被用户取消（条目已删除，不再出现）");
    }

    /// 计算多条路径的最长公共父目录（用于还原相对结构）
    fn common_root(paths: &[PathBuf]) -> PathBuf {
        let mut root: Option<PathBuf> = None;
        for p in paths {
            let parent = p.parent().unwrap_or(p).to_path_buf();
            root = Some(match root {
                None => parent,
                Some(r) => Self::common_prefix(&r, &parent),
            });
        }
        root.unwrap_or_else(|| PathBuf::from("/"))
    }

    fn common_prefix(a: &std::path::Path, b: &std::path::Path) -> PathBuf {
        let mut res = PathBuf::new();
        for (x, y) in a.components().zip(b.components()) {
            if x == y {
                res.push(x.as_os_str());
            } else {
                break;
            }
        }
        res
    }

    /// 由本地绝对路径构造 `FileMeta`（相对路径相对于公共根）
    fn build_file_meta(path: &std::path::Path, root: &std::path::Path) -> Option<FileMeta> {
        let meta = std::fs::metadata(path).ok()?;
        let relative_path = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let file_name = path.file_name()?.to_string_lossy().to_string();
        let modified_at = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Some(FileMeta {
            file_name,
            file_size: meta.len(),
            is_dir: meta.is_dir(),
            relative_path,
            modified_at,
            mime_type: String::new(),
            hash: None,
        })
    }

    /// 递归判断某路径下的文件数是否超过 `limit`：一旦超过立即返回 true，不继续遍历，
    /// 不计算精确总数。用于「文件夹文件数超限」拦截（超大目录也不做完整统计，避免卡顿）。
    fn exceeds_file_limit(path: &std::path::Path, limit: usize) -> bool {
        if path.is_file() {
            return 1 > limit;
        }
        let mut count: usize = 0;
        let mut stack: Vec<std::path::PathBuf> = Vec::new();
        if path.is_dir() {
            stack.push(path.to_path_buf());
        }
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for e in entries.flatten() {
                    let child = e.path();
                    if child.is_dir() {
                        stack.push(child);
                    } else if child.is_file() {
                        count += 1;
                        if count > limit {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// 递归展开目录下的所有文件（保留相对结构，含子文件夹），追加到传输清单。
    fn collect_files_recursive(
        dir: &std::path::Path,
        root: &std::path::Path,
        files: &mut Vec<FileMeta>,
        local_paths: &mut Vec<PathBuf>,
    ) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let child = e.path();
                if child.is_dir() {
                    Self::collect_files_recursive(&child, root, files, local_paths);
                } else if child.is_file() {
                    if let Some(meta) = Self::build_file_meta(&child, root) {
                        local_paths.push(child);
                        files.push(meta);
                    }
                }
            }
        }
    }

    /// 计算一份文件清单的「回环指纹」：以「文件名 + 大小」集合（排序后哈希）标识，
    /// 忽略 `relative_path`——因为对端把本机文件落盘后再 offer 时根目录不同，
    /// `relative_path` 必然不一致，而 `file_name + file_size` 足以在绝大多数场景下
    /// 稳定标识「同一份复制的文件」。用于接收方识别「本机刚复制出去、被对端回环广播回来」的回声。
    fn offer_fingerprint(files: &[FileMeta]) -> String {
        use std::hash::{Hash, Hasher};
        let mut v: Vec<(String, u64)> = files
            .iter()
            .map(|f| (f.file_name.clone(), f.file_size))
            .collect();
        v.sort();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        v.hash(&mut h);
        format!("{:x}", h.finish())
    }

    /// 把设备名等非安全字符净化为目录名
    /// 设备名 → 安全的单段目录名。
    ///
    /// 已统一收敛到 [`crate::transfer::paths::safe_segment`]（只取最后一段、
    /// 拒绝 `..`/绝对路径/控制字符），这里保留薄封装以免调用点散落细节。
    #[allow(dead_code)]
    fn sanitize_name(name: &str) -> String {
        crate::transfer::paths::safe_segment(name)
    }

    /// 启动监听器、本地剪贴板广播器，并订阅 mDNS 发现事件（仅对已配对对端自动重连）。
    pub async fn start(self: Arc<Self>, app: AppHandle, listen_port: u16) {
        *self.app.lock() = Some(app.clone());
        self.listen_port
            .store(listen_port, std::sync::atomic::Ordering::Relaxed);

        // 1) 本地剪贴板变化广播器：订阅引擎事件，加密转发给所有对端
        {
            let engine = self.engine.clone();
            let hub = self.clone();
            tauri::async_runtime::spawn(async move {
                let mut rx = engine.subscribe();
                loop {
                    // 不能用 `while let Ok(ev)`：broadcast 落后时返回 `Lagged`，那样会让
                    // 转发任务**永久退出**，本机从此只收不发（接收走 run_connection 里
                    // 另一条路径，仍然正常）——正是「单向能同步」的典型成因。
                    let ev = match rx.recv().await {
                        Ok(ev) => ev,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("转发任务积压，跳过 {n} 条本地变化");
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    match ev {
                        SyncEvent::LocalClipboardChanged { mark, content } => {
                            let msg_id = Uuid::new_v4().to_string();
                            let env = SyncEnvelope {
                                mark,
                                content,
                                msg_id: msg_id.clone(),
                                ttl: RELAY_MAX_TTL,
                            };
                            // 记录本机生成的消息 id，避免经其他路径回传时被重复应用/转发。
                            hub.note_seen(&msg_id);
                            let peers = hub.peers.lock().clone();
                            if peers.is_empty() {
                                tracing::warn!(
                                    "本地剪贴板已变化，但当前没有已连接对端，内容未发出"
                                );
                                continue;
                            }
                            tracing::debug!(
                                "向 {} 个对端转发本地剪贴板变化 (relay ttl={RELAY_MAX_TTL})",
                                peers.len()
                            );
                            // 并发广播（见 broadcast_payload 注释）：串行 await 会让
                            // 单个假死对端把整条广播链拖住，进而触发 Lagged 丢事件。
                            broadcast_payload(
                                &peers,
                                None,
                                "剪贴板同步内容",
                                crate::outbox::BROADCAST_SEND_TIMEOUT,
                                || Outgoing::Sync(env.clone()),
                            )
                            .await;
                        }
                        SyncEvent::LocalFilesCopied { paths } => {
                            // 本地拷贝了文件/目录：广播「可拉取」清单给所有对端。
                            // 注意不把绝对路径外传——对端只拿到元数据，文件内容走拉取。
                            hub.offer_local_files(paths).await;
                        }
                        SyncEvent::RemoteClipboardApplied { .. } => {
                            // 来自对端的剪贴板更新已在本机落盘/写剪贴板，无需再转发回去
                            // （回环由引擎的 last_emitted 哈希去重负责，且 manager 不参与
                            // 本地→对端的转发，仅 LocalClipboardChanged 走此路径）。
                        }
                    }
                }
            });
        }

        // 2) 监听入站连接（作为 SPAKE2 应答方）。
        //    同一端口同时承载跨 LAN 文件 HTTP 拉取：accept 后先嗅探请求行，
        //    `GET /file/` 走文件服务，其余按 WebSocket 握手处理。
        {
            let hub = self.clone();
            let file_share = app.state::<crate::AppState>().file_share.clone();
            let network_key = app.state::<crate::AppState>().network_key.clone();
            tauri::async_runtime::spawn(async move {
                match TcpListener::bind(("0.0.0.0", listen_port)).await {
                    Ok(listener) => {
                        tracing::info!("ClipSync listening on 0.0.0.0:{}", listen_port);
                        // 并发上限：每连接都会 spawn 一个任务并可能阻塞到嗅探超时，
                        // 没有上限时同网段任意主机刷连接即可耗尽任务/内存。
                        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNS));
                        loop {
                            match listener.accept().await {
                                Ok((sock, peer)) => {
                                    // 取不到许可说明并发已满：直接关闭该连接并计数，
                                    // 不排队（排队会让 accept 循环重新变成瓶颈）。
                                    let permit = match sem.clone().try_acquire_owned() {
                                        Ok(p) => p,
                                        Err(_) => {
                                            tracing::warn!(
                                                "入站连接数已达上限（{MAX_CONCURRENT_CONNS}），拒绝 {peer}"
                                            );
                                            drop(sock);
                                            continue;
                                        }
                                    };
                                    // 每连接独立任务：嗅探/握手绝不能串行阻塞 accept 循环。
                                    // 此前 sniff 用裸 `sock.peek()` 且无超时——任何「连上但不发
                                    // 数据」的客户端（浏览器/WebView 预连接、端口扫描、健康检查）
                                    // 都会把整个循环卡死，之后所有入站连接（ping 探测、文件拉取、
                                    // P2P 握手）全部排队无响应。实测表现为探测间歇性「不通」：
                                    // 某连接占用循环 30s+ 后才被处理。
                                    let hub = hub.clone();
                                    let file_share = file_share.clone();
                                    let network_key = network_key.clone();
                                    tauri::async_runtime::spawn(async move {
                                        // 许可随任务存活，任务结束（含所有分支 return）即释放
                                        let _permit = permit;
                                        let ra = sock
                                            .peer_addr()
                                            .map(|a| a.to_string())
                                            .unwrap_or_default();
                                        // 嗅探请求行：连通性探测 → 文件拉取 → 其余升级为 WS。
                                        // 三类路径互斥（都以前缀区分），先匹配最具体的。
                                        // 限时 5s：慢客户端只拖慢自己，不再拖垮全局。
                                        let mut peek_buf = [0u8; 512];
                                        let n = match tokio::time::timeout(
                                            std::time::Duration::from_secs(5),
                                            sock.peek(&mut peek_buf),
                                        )
                                        .await
                                        {
                                            Ok(Ok(n)) => n,
                                            _ => 0,
                                        };
                                        let req_line = {
                                            let slice = &peek_buf[..n];
                                            if let Some(lf) =
                                                slice.windows(2).position(|w| w == b"\r\n")
                                            {
                                                String::from_utf8_lossy(&slice[..lf]).to_string()
                                            } else {
                                                String::new()
                                            }
                                        };
                                        // 浏览器 / 反代探活：根路径 `GET /`（非 WebSocket 握手）
                                        // 与 `/clipsync/ping` 返回同一份身份 JSON。
                                        // 对端 P2P 也用 `ws://host:port`（无路径）连接，握手请求行
                                        // 同样是 `GET / HTTP/1.1`，只能凭 `Upgrade: websocket` 头区分。
                                        let is_ws_upgrade = String::from_utf8_lossy(&peek_buf[..n])
                                            .to_ascii_lowercase()
                                            .contains("upgrade: websocket");
                                        if req_line.starts_with("GET /clipsync/ping")
                                            || (req_line.starts_with("GET / ") && !is_ws_upgrade)
                                        {
                                            // 对外文件地址连通性探测：返回本机身份 + 版本号。
                                            // 不携带任何密钥/敏感信息（仅供探测端校验
                                            // 「连到的就是 ClipSync、对端确实是配置里那个设备」）。
                                            let my_id = hub.identity.id.0.clone();
                                            let my_name = hub.identity.name.clone();
                                            let my_ver = env!("CARGO_PKG_VERSION").to_string();
                                            let body = serde_json::json!({
                                                "device_id": my_id,
                                                "device_name": my_name,
                                                "version": my_ver,
                                            })
                                            .to_string();
                                            let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            body.len(),
                                            body
                                        );
                                            use tokio::io::AsyncWriteExt;
                                            let mut s = sock;
                                            let _ = s.write_all(resp.as_bytes()).await;
                                            let _ = s.shutdown().await;
                                            tracing::debug!("ping 探测来自 {ra}");
                                            return;
                                        }
                                        if req_line.starts_with("GET /file/") {
                                            crate::file_server::handle_file_stream(
                                                sock,
                                                file_share,
                                                network_key,
                                            )
                                            .await;
                                            return;
                                        }
                                        // 握手限时：慢客户端只拖慢自己。否则持有
                                        // 并发许可无限等待握手，64 个慢连接即可
                                        // 占满许可，之后所有入站连接全被拒绝。
                                        match tokio::time::timeout(
                                            std::time::Duration::from_secs(5),
                                            tokio_tungstenite::accept_async(sock),
                                        )
                                        .await
                                        {
                                            // 握手超时：与其它错误同等对待，记日志后释放许可
                                            Err(_) => {
                                                tracing::warn!("ws accept 握手超时 (from {ra})");
                                            }
                                            Ok(Ok(ws)) => {
                                                let hub = hub.clone();
                                                tauri::async_runtime::spawn(async move {
                                                    // 响应方握手/配对失败必须留痕：此前错误被直接
                                                    // 丢弃，对端发起的配对失败在本机日志里完全静默，
                                                    // 排查「配对失败」时无从下手。
                                                    if let Err(e) = hub
                                                        .run_connection(
                                                            ws,
                                                            Role::Responder,
                                                            "incoming".to_string(),
                                                            "incoming".to_string(),
                                                            ra.clone(),
                                                            None,
                                                        )
                                                        .await
                                                    {
                                                        tracing::warn!(
                                                        "incoming connection from {ra} ended: {e}"
                                                    );
                                                    }
                                                });
                                            }
                                            Ok(Err(e)) => {
                                                // 记录来源地址 + 嗅探缓冲区首字节：非 WS 客户端
                                                // （扫描器/协议不兼容的对端）能直接看出对方发的是什么。
                                                let head = String::from_utf8_lossy(&peek_buf[..n]);
                                                let head: String = head.chars().take(64).collect();
                                                tracing::warn!(
                                                "ws accept failed (from {ra}): {e}; head: {head:?}"
                                            );
                                            }
                                        }
                                    });
                                }
                                Err(e) => {
                                    tracing::warn!("accept failed: {e}");
                                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("failed to bind listen port {}: {e}", listen_port)
                    }
                }
            });
        }

        // 3) 订阅 mDNS 发现事件：仅当对端已配对时才自动连接（强制交互式——
        //    未配对对端必须用户在前端手动发起配对，绝不静默自动连接）。
        //    这条路径只为「刚发现就立刻连上」的响应速度服务，可靠性由下面的监控任务兜底。
        {
            let hub = self.clone();
            app.listen("peer-discovered", move |event| {
                let payload = event.payload().to_string();
                if let Ok(peer) = serde_json::from_str::<DiscoveredPeer>(&payload) {
                    hub.clone().spawn_reconnect_if_paired(peer);
                }
            });
        }

        // 4) 连接监控：周期巡检「已配对 + 已发现/已知地址 + 未连接」的对端并重连。
        //    不能只靠上面的发现事件——进程重启后 mDNS 可能早已把对端解析完毕、
        //    不再重复推送，那样已配对设备会一直停在离线状态。
        {
            let hub = self.clone();
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(RECONNECT_INTERVAL).await;
                    let state = app.state::<AppState>();

                    // 4a) mDNS 发现到的对端（仅已配对的才连）
                    {
                        let peers: Vec<DiscoveredPeer> = {
                            let g = state.discovered.lock();
                            g.values().cloned().collect()
                        };
                        for peer in peers {
                            hub.clone().spawn_reconnect_if_paired(peer);
                        }
                    }

                    // 4b) 手动地址簿：mDNS 被防火墙拦截时的兜底直连。
                    //     只有对端确实已配对（握手阶段命中 link secret）才会真正连上，
                    //     指向陌生人的手动地址会在握夹持早失败，不会误连。
                    {
                        let manual: Vec<ManualAddress> = state.manual.lock().list();
                        for m in manual {
                            hub.clone().spawn_connect_addr(m.addr.clone(), m.port);
                        }
                    }

                    // 4c) 已配对设备的最后已知地址：配对成功后由发起方记录，
                    //     mDNS 失效也能自愈重连（重启后从磁盘恢复）。
                    {
                        let paired = state.registry.lock().list();
                        for d in paired {
                            // 被对端拒绝冷却期内不重试（对端已无本机配对信息）
                            if hub.is_rejected(&d.device_id.0) {
                                continue;
                            }
                            if let Some(addr) = d.last_addr {
                                if hub.peers.lock().contains_key(&d.device_id.0) {
                                    continue; // 当前已连，跳过
                                }
                                if let Some((h, p)) = parse_host_port(&addr) {
                                    hub.clone().spawn_connect_addr(h, p);
                                }
                            }
                        }
                    }
                }
            });
        }
    }

    /// 若对端已配对且当前既没连上、也没有正在进行的连接尝试，则后台发起一次重连。
    ///
    /// 幂等：重复调用（发现事件 + 定时巡检同时命中）不会产生并发连接，
    /// 由 `connecting` 守卫按 `addr:port` 去重。
    fn spawn_reconnect_if_paired(self: Arc<Self>, peer: DiscoveredPeer) {
        if !self.is_paired(&peer.device_id) {
            return;
        }
        // 被对端拒绝冷却期内不重试：对端已无本机配对信息，重试只会空锤
        if self.is_rejected(&peer.device_id) {
            return;
        }
        if self.peers.lock().contains_key(&peer.device_id) {
            return;
        }
        let key = format!("{}:{}", peer.addr, peer.port);
        if self.connected_addrs.lock().contains(&key) {
            return;
        }
        if self.connecting.lock().contains(&key) {
            return;
        }
        tauri::async_runtime::spawn(async move {
            self.reconnect_once(peer).await;
        });
    }

    /// 按地址直接尝试连接（不预检配对状态）。
    ///
    /// 只有对端在握手阶段被识别为「已配对」（Hello 拿到的真实 device_id 命中 link
    /// secret 缓存）才会真正建立通道；未配对对端会因「未提供配对码」在握夹持早失败，
    /// 不会误连陌生人。用于 mDNS 失效时的兜底：手填的手动地址 + 已配对设备的最后已知地址。
    ///
    /// 由 `connected_addrs` / `connecting` 按 `addr:port` 双重去重，避免对已连或正在
    /// 连接中的地址反复发起尝试。
    fn spawn_connect_addr(self: Arc<Self>, addr: String, port: u16) {
        let key = format!("{addr}:{port}");
        if self.connected_addrs.lock().contains(&key) {
            return;
        }
        // 手动地址/最后已知地址的重连同样受拒绝冷却约束（此时对端 id 未知，
        // 发起方收到 Reject 时会按地址记录）
        if self.is_rejected_addr(&key) {
            return;
        }
        if self.connecting.lock().contains(&key) {
            return;
        }
        let peer = DiscoveredPeer {
            device_id: String::new(),
            device_name: "手动/已知地址".to_string(),
            addr,
            port,
        };
        tauri::async_runtime::spawn(async move {
            self.reconnect_once(peer).await;
        });
    }

    /// 用户在前端手动发起配对：作为发起方，使用用户输入的对方配对码连接对端。
    /// 成功后由 `run_connection` 把口令写入 `paired_codes` 缓存，供后续自动重连。
    /// 若多次尝试仍失败（如配对码错误或对方未生成），则主动结束并通知前端，避免无限重试。
    pub async fn pair_with(self: Arc<Self>, peer: DiscoveredPeer, code: String) {
        let key = format!("{}:{}", peer.addr, peer.port);
        // 用户主动重新配对：清除拒绝冷却（如有）。握手以 Some(false) 强制走配对码，
        // 成功后新 link secret 会覆盖双方旧值，无需先「取消配对」。
        if !peer.device_id.is_empty() {
            self.clear_rejected(&peer.device_id);
        }
        {
            let mut g = self.connecting.lock();
            if g.contains(&key) {
                return;
            }
            g.insert(key.clone());
        }
        for attempt in 0..MAX_PAIRING_ATTEMPTS {
            match self
                .clone()
                .connect_once(peer.clone(), Some(code.clone()))
                .await
            {
                // Ok 表示已成功配对并进入加密通道（直到对端断开才返回），直接结束
                Ok(()) => break,
                Err(e) => {
                    // 口令不一致是确定性失败：同一个码再试多少次都不会成功，
                    // 继续重试只会每 5 秒重复弹一次错误。立即终止并给出明确提示。
                    if e.downcast_ref::<HandshakeError>().is_some() {
                        tracing::warn!("pairing with {} rejected: {e}", peer.device_name);
                        self.connecting.lock().remove(&key);
                        if let Some(app) = self.app.lock().clone() {
                            let reason = if self.is_paired(&peer.device_id) {
                                "重连失败：与对方配对状态不一致（本机已保存其配对信息但密钥不匹配），请双方先「取消配对」再重新配对".to_string()
                            } else {
                                "配对码不一致，请核对对方界面显示的配对码".to_string()
                            };
                            let _ = app.emit(
                                "pairing-failed",
                                serde_json::json!({
                                    "device_id": peer.device_id,
                                    "reason": reason,
                                }),
                            );
                        }
                        return;
                    }
                    // 对端不可达（地址/端口错误、防火墙、WebSocket 握手未完成）：
                    // 首配对时立即反馈，避免傻等 MAX_PAIRING_ATTEMPTS×5s 才报「配对超时」，
                    // 否则用户点确认后长时间无结果，感知为「确认没反应」。
                    let emsg = e.to_string();
                    if emsg.contains("connect failed")
                        || emsg.contains("Handshake")
                        || emsg.contains("handshake")
                    {
                        tracing::warn!("pairing with {} unreachable: {e}", peer.device_name);
                        self.connecting.lock().remove(&key);
                        if let Some(app) = self.app.lock().clone() {
                            let _ = app.emit(
                                "pairing-failed",
                                serde_json::json!({
                                    "device_id": peer.device_id,
                                    "reason": "对端不可达：请确认对方在线、IP/端口正确（双方监听端口需一致，当前 20071），且未被防火墙拦截",
                                }),
                            );
                        }
                        return;
                    }
                    tracing::warn!(
                        "pair attempt {} to {} failed: {e}",
                        attempt + 1,
                        peer.device_name
                    );
                }
            }
            if attempt + 1 < MAX_PAIRING_ATTEMPTS {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        }
        // 无论成败都解除连接守卫，允许用户在配对超时后重新发起
        self.connecting.lock().remove(&key);
        // 若始终未配对成功，通知前端（成功会写入 paired_codes，is_paired 为真）
        if !self.is_paired(&peer.device_id) {
            if let Some(app) = self.app.lock().clone() {
                let _ = app.emit(
                    "pairing-failed",
                    serde_json::json!({
                        "device_id": peer.device_id,
                        "reason": "配对超时，请确认对方已上线、端口可达且你输入的是对方界面显示的配对码",
                    }),
                );
            }
        }
    }

    /// 通过手动地址（跨网络 / mDNS 被拦截）发起首配对：构造一个对端描述，
    /// 用调用方传入的对方配对码作为 SPAKE2 口令连接对端。device_id 留空，
    /// 连接后由 Hello 阶段的真实身份覆盖。两端配对码各自独立、无需预先相同。
    pub async fn pair_with_manual_address(self: Arc<Self>, addr: String, port: u16, code: String) {
        let peer = DiscoveredPeer {
            device_id: String::new(),
            device_name: addr.clone(),
            addr,
            port,
        };
        self.pair_with(peer, code).await;
    }

    /// 单次连接尝试（作为 SPAKE2 发起方）。成功配对并跑完同步循环返回 Ok，握手失败返回 Err。
    async fn connect_once(
        self: Arc<Self>,
        peer: DiscoveredPeer,
        outgoing_code: Option<String>,
    ) -> anyhow::Result<()> {
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{}:{}", peer.addr, peer.port))
            .await
            .map_err(|e| anyhow::anyhow!("connect failed: {e}"))?;
        let id = peer.device_id.clone();
        let name = peer.device_name.clone();
        let addr = format!("{}:{}", peer.addr, peer.port);
        self.clone()
            .run_connection(ws, Role::Initiator, id, name, addr, outgoing_code)
            .await
    }

    /// 对已配对对端发起**一次**连接尝试（作为 SPAKE2 发起方），用缓存的 link secret
    /// 静默握手；连接建立后会一直跑到断开才返回。
    ///
    /// 这里刻意不做无限重连循环——重试统一由监控任务驱动。否则对端换了 IP 之后，
    /// 旧循环会一直占着按 `addr:port` 建立的守卫空转，而它永远也连不上了。
    async fn reconnect_once(self: Arc<Self>, peer: DiscoveredPeer) {
        let key = format!("{}:{}", peer.addr, peer.port);
        if !self.connecting.lock().insert(key.clone()) {
            return;
        }
        match self.clone().connect_once(peer.clone(), None).await {
            // connect_once 返回 Ok 表示「握手成功、连接跑完才结束」→ 视为一次成功重连
            Ok(()) => clear_reconnect_failure(&key, &peer.device_name),
            Err(e) => log_reconnect_failure(&key, &peer.device_name, &e.to_string()),
        }
        self.connecting.lock().remove(&key);
    }

    /// 处理一条已建立的 WebSocket 连接：Hello 交换 → 选口令 → SPAKE2 → HMAC 校验 →
    /// 登记已配对 → 进入加密消息循环。
    async fn run_connection<S>(
        self: Arc<Self>,
        mut ws: WebSocketStream<S>,
        role: Role,
        dial_id: String,
        _placeholder_name: String,
        peer_addr: String,
        outgoing_code: Option<String>,
    ) -> anyhow::Result<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        // 1) Hello 交换。发起方声明连接意图（reconnect：静默重连 / 用户配对）；
        //    应答方读到对端身份后，按 device_id 查本机配对表并随 Hello 回应。
        //    配对关系完全以客户端 ID 为准——IP 只用于找到对方，不用于识别。
        let my_id = self.identity.id.0.clone();
        let is_initiator = matches!(role, Role::Initiator);
        let reconnect_intent = outgoing_code.is_none(); // 用户配对必带配对码
        let my_hello = HelloPayload {
            device_id: my_id.clone(),
            device_name: self.identity.name.clone(),
            public_key: base64::engine::general_purpose::STANDARD
                .encode(self.identity.public_key_bytes()),
            listen_port: self.listen_port.load(std::sync::atomic::Ordering::Relaxed),
            reconnect: Some(reconnect_intent),
        };
        let (peer_hello, resp_paired) = if is_initiator {
            send_frame(&mut ws, MessageType::Hello, &serde_json::to_vec(&my_hello)?).await?;
            let (ft, hpayload) = recv_frame_timed(&mut ws).await?;
            if ft == MessageType::Reject {
                self.mark_rejected_addr(&peer_addr);
                // 对端明确告知「已无与本机的配对信息」（unpaired）：对端已取消配对，
                // 本机自动解除配对使双方状态一致，无需用户再手动取消。
                // 其他拒绝原因（版本不兼容等）仅暂停重连，不动配对状态。
                let reason = String::from_utf8_lossy(&hpayload).to_string();
                if reason == "unpaired" && !dial_id.is_empty() && self.is_paired(&dial_id) {
                    self.unpair(&dial_id);
                    anyhow::bail!("对端已取消配对，本机已自动解除配对");
                }
                // 对端未说明原因（旧版 / 其他）：停止对该对端的自动重连（冷却期）
                // 并提示一次，不再 5s 空锤。
                let was_new = self.mark_rejected(&dial_id);
                if was_new {
                    if let Some(app) = self.app.lock().clone() {
                        let _ = app.emit(
                            "pairing-failed",
                            serde_json::json!({
                                "device_id": dial_id,
                                "reason": "对方已没有与本机的配对信息（对方可能取消配对或重置），自动重连已暂停，请重新配对",
                            }),
                        );
                    }
                }
                anyhow::bail!("对端拒绝握手（本机对其已无配对关系）");
            }
            let peer: HelloPayload = serde_json::from_slice(&hpayload)
                .map_err(|e| anyhow::anyhow!("bad hello payload: {e}"))?;
            let peer_reconnect = peer.reconnect;
            (peer, peer_reconnect)
        } else {
            let (ht, hpayload) = recv_frame_timed(&mut ws).await?;
            if ht != MessageType::Hello {
                anyhow::bail!("握手首帧不是 Hello（type={ht:?}）");
            }
            let peer: HelloPayload = serde_json::from_slice(&hpayload)
                .map_err(|e| anyhow::anyhow!("bad hello payload: {e}"))?;
            // 旧版客户端（Hello 无 reconnect 字段）：本协议不做任何兼容，直接拒绝。
            // 对端会按握手失败处理并重试，本机仅记日志、不弹窗。
            let peer_reconnect = match peer.reconnect {
                Some(v) => v,
                None => {
                    let _ = send_frame(&mut ws, MessageType::Reject, b"incompatible").await;
                    tracing::debug!(
                        "拒绝旧版客户端 {}（{}）：Hello 缺少 reconnect 字段，请更新对方客户端",
                        peer.device_name,
                        peer.device_id
                    );
                    anyhow::bail!("旧版客户端不受支持，已拒绝");
                }
            };
            let resp_paired = self.is_paired(&peer.device_id);
            // 对端要静默重连但本机按 ID 查无其配对信息 → 直接拒绝，
            // 让对端停止自动重连并提示重新配对，而不是反复空锤。
            if peer_reconnect && !resp_paired {
                let _ = send_frame(&mut ws, MessageType::Reject, b"unpaired").await;
                // 留出缓冲期再关闭，确保对端的 recv 一定读到 Reject 帧
                //（否则对端只看到连接关闭，无法区分「被拒」与「网络故障」，会继续重试）。
                tokio::time::sleep(Duration::from_millis(200)).await;
                if self.should_emit_pairing_fail(&peer.device_id) {
                    if let Some(app) = self.app.lock().clone() {
                        let _ = app.emit(
                            "pairing-failed",
                            serde_json::json!({
                                "device_id": peer.device_id,
                                "reason": format!("「{}」尝试重连，但本机已无其配对信息；请在对方设备上重新配对", peer.device_name),
                            }),
                        );
                    }
                }
                anyhow::bail!("对端静默重连但本机按 ID 无其配对信息，已拒绝");
            }
            let my_hello = HelloPayload {
                reconnect: Some(resp_paired),
                ..my_hello
            };
            send_frame(&mut ws, MessageType::Hello, &serde_json::to_vec(&my_hello)?).await?;
            (peer, Some(resp_paired))
        };
        let peer_id = peer_hello.device_id.clone();
        // 对端自报名称：净化后用于日志/事件/注册表展示（device_id 是身份键，不净化）
        let peer_name = crate::obs::logging::log_safe(&peer_hello.device_name);

        // 防御：拒绝与自身建立连接（自连时双方 id 相同，会让口令确认失去意义）
        if peer_id == my_id {
            anyhow::bail!("拒绝与自身建立连接");
        }

        // 应答方在线爆破防护：配对码是常驻的，若不限速，同网段攻击者可反复连接试探。
        // 直连（link secret）路径不涉及口令试探，正常设备也不会累积失败，不会误伤。
        if !is_initiator {
            let ip = throttle_key(&peer_addr);
            if let Some(left) = pairing_blocked(ip) {
                tracing::warn!("拒绝来自 {peer_addr} 的配对握手：连续失败过多，{left}s 后自动解除");
                anyhow::bail!("配对尝试过于频繁，请稍后再试");
            }
        }

        // 2) 建立会话密钥。规则：**双向都按客户端 ID 判断**——双方配对表里都有对方
        //    → 跳过一切协商，直接用各自的 link secret 派生会话密钥建连；任一方没有
        //    → 用户配对流程（SPAKE2 + 配对码），成功后新 link secret 覆盖旧值，
        //    重新配对无需先取消配对。
        //    「要重连但对方查无此 ID」的不对称组合已在 Hello/Reject 阶段拦截，
        //    走不到这里；因此 direct 与 fresh 两路互斥且两端判定必然一致。
        // 注意两端判定依据不同：发起方 = 自己的重连意图 + 应答方的配对标志
        //（resp_paired 即对端 Hello 里的 reconnect 字段）；应答方 = 发起方声明的
        // 意图（peer_hello.reconnect）+ 本机配对表。不能用 outgoing_code 判断——
        // 应答方永远没有配对码，那会让重连意图判断失效。
        let direct = if is_initiator {
            reconnect_intent && resp_paired == Some(true)
        } else {
            peer_hello.reconnect == Some(true) && resp_paired == Some(true)
        };
        let (key, is_fresh_pairing) = if direct {
            let cached_link = self.paired_codes.lock().get(&peer_id).cloned();
            let link = match cached_link {
                Some(l) => l,
                // 边缘：拨号目标 id 与实际对端不符（IP 复用指向陌生设备）。
                // 明确回拒，让应答方也不要傻等。
                None => {
                    let _ = send_frame(&mut ws, MessageType::Reject, b"no_secret").await;
                    anyhow::bail!("直接建连失败：本机无该对端的 link secret");
                }
            };
            let raw: [u8; 32] =
                hex_decode_32(&link).map_err(|e| anyhow::anyhow!("link secret 非法: {e}"))?;
            (derive_session_key(&raw)?, false)
        } else {
            // 用户配对流程：SPAKE2（发起方先发、应答方先收）。
            // 配对码规范化后使用：显示可带分隔符/大小写差异，口令本身取规范化值，
            // 避免用户按「A2B3-C4D5-E6F7」抄写而对方存的是无分隔形式导致永远不匹配。
            let pw = match role {
                Role::Initiator => {
                    crate::crypto::pake::normalize_pairing_code(&outgoing_code.clone().ok_or_else(
                        || anyhow::anyhow!("未提供配对码（请在配对时输入对方显示的配对码）"),
                    )?)
                }
                Role::Responder => {
                    crate::crypto::pake::normalize_pairing_code(&self.pairing_code())
                }
            };
            // 空口令一律拒绝：规范化后为空说明配对码被清空/填成了纯符号，
            // 继续下去会让两端用「空口令」派生密钥（等于没有口令）。
            if pw.is_empty() {
                anyhow::bail!("配对码为空或格式非法，无法进行 SPAKE2 握手");
            }
            let shared = match role {
                Role::Initiator => {
                    let init = start_initiator(&pw);
                    send_frame(&mut ws, MessageType::Signal, &init.message).await?;
                    let (_t, b) = recv_frame_timed(&mut ws).await?;
                    init.finish(&b)
                        .map_err(|e| anyhow::anyhow!("spake2 finish: {e}"))?
                }
                Role::Responder => {
                    let (st, a) = recv_frame_timed(&mut ws).await?;
                    if st == MessageType::Reject {
                        anyhow::bail!("对端在配对阶段拒绝握手");
                    }
                    let resp = start_responder(&pw);
                    send_frame(&mut ws, MessageType::Signal, &resp.message).await?;
                    resp.finish(&a)
                        .map_err(|e| anyhow::anyhow!("spake2 finish: {e}"))?
                }
            };
            (derive_session_key(&shared)?, true)
        };

        // 4) 口令确认：确认两端使用同一口令，且**必须有序**。
        //
        // 为什么顺序是安全关键：确认标签是会话密钥的确定性函数。若应答方在核对
        // 对端之前就把自己的标签发出去，攻击者（冒充发起方连上来）拿到该标签后，
        // 就能对每个候选配对码算出候选密钥、离线比对标签——**配对码可被离线穷举**，
        // 常驻码一旦泄露即等于该设备可被永久冒充。SPAKE2 保证的「每次协议运行只
        // 暴露一次可验证信息」在「自愿先发标签」的实现下不成立。
        // 因此：应答方**先核对、通过后才出证**；不匹配时只回 Reject、绝不出证。
        //
        // 标签各自绑定发送者身份：每端发 HMAC(key, ctx‖自己 id)，用
        // HMAC(key, ctx‖对端 id) 核对收到的值（若两端都用「对端 id」做输入再直接
        // 比较，因 id 不同两个标签永远不等，配对会 100% 失败）。
        let my_tag = verify_tag(&key, &my_id);
        let expected_peer_tag = verify_tag(&key, &peer_id);
        let tag_matches = |t: &[u8]| ct_eq(t, &expected_peer_tag);
        if is_initiator {
            // 发起方先出证是安全的：其口令来自「用户输入的对方配对码」，
            // 而对方（应答方）本来就知道这个码，故不存在额外的秘密泄露。
            send_frame(&mut ws, MessageType::Verify, &my_tag).await?;
            let (vt, peer_tag) = recv_frame_timed(&mut ws).await?;
            if vt == MessageType::Reject {
                // 直接建连边缘：对端拨号目标与实际身份不符、无本机 secret，主动回拒
                anyhow::bail!("对端在校验阶段拒绝握手（无本机 link secret）");
            }
            if !tag_matches(&peer_tag) {
                note_pairing_result(throttle_key(&peer_addr), false);
                return Err(HandshakeError::CodeMismatch.into());
            }
        } else {
            let (vt, peer_tag) = recv_frame_timed(&mut ws).await?;
            if vt == MessageType::Reject {
                anyhow::bail!("对端在校验阶段拒绝握手（无本机 link secret）");
            }
            if !tag_matches(&peer_tag) {
                // HMAC 校验失败：两端口令不一致。**只回 Reject，不出证**。
                let _ = send_frame(&mut ws, MessageType::Reject, b"code_mismatch").await;
                // 本机作为应答方**只记日志、不弹窗**：若是对方用户输错配对码，
                // 错误反馈出现在发起方（输码一侧）的界面；若是对端持过期 link
                // secret 静默重连（旧版协议无法提前拦截），属后台事件、用户无从
                // 操作——无论哪种，本机弹「配对码不一致」都只是打扰。
                tracing::warn!(
                    "与 {peer_name} 的握手口令校验失败（fresh_pairing={is_fresh_pairing}），连接已断开；若为重新配对请核对配对码，或双方取消配对后重新配对"
                );
                note_pairing_result(throttle_key(&peer_addr), false);
                return Err(HandshakeError::CodeMismatch.into());
            }
            // 口令确认通过 → 现在才出自己的标签（顺序即安全边界）
            send_frame(&mut ws, MessageType::Verify, &my_tag).await?;
        }

        // 握手通过：清掉该来源的失败计数（配对成功即恢复正常）
        note_pairing_result(throttle_key(&peer_addr), true);

        if is_fresh_pairing {
            tracing::info!("paired with {} ({})", peer_name, peer_addr);
        } else {
            tracing::info!("reconnected to {} ({})", peer_name, peer_addr);
        }

        // 5) 登记为已配对：持久化 link secret + 写注册表并落盘 + 通知前端
        if let Some(app) = self.app.lock().clone() {
            let pk = base64::engine::general_purpose::STANDARD
                .decode(&peer_hello.public_key)
                .map_err(|e| anyhow::anyhow!("bad peer public key: {e}"))?;
            let fingerprint = sha256_hex(&pk).get(..32).unwrap_or("").to_string();

            // 只有**首次配对**才派生并保存 link secret。重连时会话密钥是用 link secret
            // 本身派生的，若此时再派生一次并覆盖，两端一旦有一方保存失败就会永久失配。
            if is_fresh_pairing {
                let link = derive_link_secret(&key);
                self.paired_codes
                    .lock()
                    .insert(peer_id.clone(), link.clone());
                crate::device::store::store_secret(&app, &peer_id, &link);
                // 重新配对成功：清除拒绝冷却（如有），恢复正常自动重连
                self.clear_rejected(&peer_id);
                self.pairing_fail_emitted.lock().remove(&peer_id);
            }

            let state = app.state::<AppState>();
            // 双方每次连上（无论发起还是应答）都用「对端声明 listen_port」刷新记录：
            // A↔B 任意一方主动连上都会走到这里，互相更新对方信息。这样即使旧记录里残留
            // 坏地址（如 127.0.0.1:旧端口），下次重连后也能自愈——端口被刷成最新 listen_port。
            // - 端口：一律以 Hello 里的 listen_port 为准（旧版未带 =0 时无法刷新，保留原值）。
            // - host：优先用本次 TCP 连接的对端真实源 IP；但若该 IP 是回环地址、而旧记录里
            //   已有一个非回环地址，则保留旧 host、只更新端口（避免把外网可达地址改回 127.0.0.1）。
            let new_host = peer_addr
                .rsplit_once(':')
                .map(|(h, _)| h)
                .unwrap_or("")
                .to_string();
            let new_port = peer_hello.listen_port;
            let existing_addr = state
                .registry
                .lock()
                .get(&DeviceId(peer_id.clone()))
                .and_then(|d| d.last_addr.clone());
            let last_addr = if new_port == 0 {
                existing_addr.clone() // 旧版未带 listen_port，无法刷新端口，保留已有
            } else {
                let (ex_host, _) = existing_addr
                    .as_ref()
                    .and_then(|a| a.rsplit_once(':'))
                    .map(|(h, p)| (h.to_string(), p.to_string()))
                    .unwrap_or_default();
                let is_new_loopback = new_host == "127.0.0.1" || new_host == "::1";
                let is_ex_loopback = ex_host == "127.0.0.1" || ex_host == "::1";
                let host = if (is_new_loopback && !is_ex_loopback && !ex_host.is_empty())
                    || new_host.is_empty()
                {
                    ex_host // 新源是回环且旧记录有真实地址，或解析不出 host：保留旧 host，只更新端口
                } else {
                    new_host.clone() // 用本次真实源 IP（自愈：即便旧的是坏地址也会被覆盖）
                };
                Some(format!("{host}:{new_port}"))
            };
            state.registry.lock().add(PairedDevice {
                device_id: DeviceId(peer_id.clone()),
                device_name: peer_name.clone(),
                fingerprint: fingerprint.clone(),
                trust: TrustLevel::Verified,
                last_seen: now_secs(),
                last_addr: last_addr.clone(),
            });
            let devices = state.registry.lock().list();
            crate::device::store::save_devices(&app, &devices);

            // 记录当前已连地址，供兜底重连去重（同样只在发起方有效，
            // 此时 peer_addr 才是对端真实监听地址 host:port）。
            if matches!(role, Role::Initiator) {
                self.connected_addrs.lock().insert(peer_addr.clone());
            }

            let _ = app.emit(
                "peer-connected",
                serde_json::json!({
                    "device_id": peer_id,
                    "device_name": peer_name,
                    "addr": peer_addr,
                }),
            );
            // 首次配对才通知前端「已配对」——重连时设备已在已配对列表中，
            // 不应重复弹"已与 X 配对"提示；重连只需 peer-connected 即可。
            if is_fresh_pairing {
                let _ = app.emit(
                    "peer-paired",
                    serde_json::json!({
                        "id": peer_id,
                        "name": peer_name,
                        "fingerprint": fingerprint,
                        "trusted": true,
                        "last_seen": now_secs(),
                        "last_addr": last_addr,
                    }),
                );
            } else {
                // 重连时设备信息可能已更新（改名 / 换地址），用 peer-info-updated
                // 通知前端刷新展示，但不触发"已配对"提示
                let _ = app.emit(
                    "peer-info-updated",
                    serde_json::json!({
                        "id": peer_id,
                        "name": peer_name,
                        "fingerprint": fingerprint,
                        "trusted": true,
                        "last_seen": now_secs(),
                        "last_addr": last_addr,
                    }),
                );
            }
            // 首配对成功后 link secret 已持久化；静态配对口令长期有效，无需解除武装。
        }

        // 6) 注册对端，进入加密同步循环
        let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::channel::<Outgoing>(OUT_QUEUE_CAPACITY);
        // handle_file_frame 需要在解密循环里用发送端回传分片，而 tx 已被移入 Peer
        // 表项（用于转发任务）。此处克隆一份专供文件帧回传，避免「move 后借用」。
        //
        // 副作用：本连接**始终**持有一个发送端 clone，所以「移除 peers 表项 → 通道关闭
        // → rx.recv() 返回 None」这条链**不成立**（历史注释曾如此假设，是错的）。
        // 主动断连因此不能依赖通道关闭，必须走下面的 close 信号。
        let tx_for_file = tx.clone();
        // 主动断连信号（unpair / 被新连接取代）：`Notify` 不会像有界队列那样「满则丢」，
        // 是唯一可靠的关连接手段。
        let close = Arc::new(Notify::new());
        if let Some(old) = self.peers.lock().insert(
            peer_id.clone(),
            Peer {
                conn_id,
                tx,
                close: close.clone(),
            },
        ) {
            // 旧连接被本条取代：必须显式通知它退出，否则两路会话并存
            //（各自都持有发送端 clone，旧 socket 会一直挂着）。
            old.close.notify_one();
            tracing::debug!(
                "与 {peer_name} 的连接 #{} 已被新连接 #{conn_id} 取代",
                old.conn_id
            );
        }

        let (mut write, mut read) = ws.split();

        // 加密消息循环
        loop {
            tokio::select! {
                // 主动断连（取消配对 / 被新连接取代）：优雅关闭后结束本连接。
                // 放在 select 首位且无「满队丢弃」风险——队列满时旧实现会静默丢掉
                // Close 帧，导致取消配对后旧会话永远存活（对端仍可推送并被本机应用）。
                _ = close.notified() => {
                    let _ = write.send(Message::Close(None)).await;
                    tracing::info!("与 {peer_name} 的连接 #{conn_id} 收到主动断连信号，已关闭");
                    break;
                }
                outgoing = rx.recv() => {
                    match outgoing {
                        Some(out) => {
                            // Sync / File / Config 三类帧统一在此用会话密钥加密后发出
                            // （Config 的明文 = bincode(ConfigFrame)；上层已封装为
                            // MessageFrame，此处只需按帧头决定 msg_type 并原样加密载荷）
                            let (msg_type, pt) = match out {
                                Outgoing::Sync(env) => (
                                    MessageType::Sync,
                                    bincode::serialize(&env)
                                        .map_err(|e| anyhow::anyhow!("serialize envelope: {e}"))?,
                                ),
                                Outgoing::File(ff) => (
                                    MessageType::File,
                                    bincode::serialize(&ff)
                                        .map_err(|e| anyhow::anyhow!("serialize file frame: {e}"))?,
                                ),
                                Outgoing::Config(framed) => {
                                    // Config 帧必须保持 MessageType::Config 标签；
                                    // 载荷已是 bincode(ConfigFrame) 的明文（上层封装时已剥帧头）
                                    (framed.msg_type, framed.payload)
                                }
                            };
                            let nonce: [u8; 12] = rand::random();
                            let ct = encrypt(&key, &nonce, &pt)
                                .map_err(|e| anyhow::anyhow!("encrypt: {e}"))?;
                            let mut payload = Vec::with_capacity(12 + ct.len());
                            payload.extend_from_slice(&nonce);
                            payload.extend_from_slice(&ct);
                            let frame = MessageFrame::new(msg_type, payload).encode();
                            if write.send(Message::Binary(frame)).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                incoming = read.next() => {
                    match incoming {
                        Some(Ok(Message::Binary(b))) => {
                            if let Ok(f) = MessageFrame::decode(&b) {
                                match f.msg_type {
                                    MessageType::Sync => {
                                        if f.payload.len() < 12 {
                                            continue;
                                        }
                                        let (nonce, ct) = f.payload.split_at(12);
                                        let mut n = [0u8; 12];
                                        n.copy_from_slice(nonce);
                                        match decrypt(&key, &n, ct) {
                                            Ok(pt) => {
                                                if let Ok(env) =
                                                    bincode::deserialize::<SyncEnvelope>(&pt)
                                                {
                                                    // 网格中继：去重 → 本地应用 → 转发给其他直连对端
                                                    if self.note_seen(&env.msg_id) {
                                                        tracing::debug!(
                                                            "剪贴板消息 {} 已处理过，跳过（防网格回环）",
                                                            env.msg_id
                                                        );
                                                        continue;
                                                    }
                                                    let SyncEnvelope { mark, content, msg_id, ttl } = env;
                                                    self.engine.apply_remote(mark.clone(), content.clone()).await;
                                                    if ttl > 1 {
                                                        let relay = SyncEnvelope {
                                                            mark,
                                                            content,
                                                            msg_id: msg_id.clone(),
                                                            ttl: ttl - 1,
                                                        };
                                                        let peers =
                                                            self.peers.lock().clone();
                                                        let other_count = peers.len().saturating_sub(1);
                                                        // 并发转发，跳过来源对端（见 broadcast_payload 注释）
                                                        broadcast_payload(
                                                            &peers,
                                                            Some(&peer_id),
                                                            "中继转发内容",
                                                            crate::outbox::BROADCAST_SEND_TIMEOUT,
                                                            || Outgoing::Sync(relay.clone()),
                                                        )
                                                        .await;
                                                        tracing::debug!(
                                                            "中继剪贴板消息 {msg_id} 至其他 {other_count} 个对端 (ttl={})",
                                                            ttl - 1
                                                        );
                                                    }
                                                }
                                            }
                                            Err(e) => tracing::warn!("decrypt failed: {e}"),
                                        }
                                    }
                                    MessageType::File => {
                                        if f.payload.len() < 12 {
                                            continue;
                                        }
                                        let (nonce, ct) = f.payload.split_at(12);
                                        let mut n = [0u8; 12];
                                        n.copy_from_slice(nonce);
                                        match decrypt(&key, &n, ct) {
                                            Ok(pt) => {
                                                if let Ok(ff) =
                                                    bincode::deserialize::<FileFrame>(&pt)
                                                {
                                                    self.clone().handle_file_frame(ff, &tx_for_file, &peer_id).await;
                                                }
                                            }
                                            Err(e) => tracing::warn!("file decrypt failed: {e}"),
                                        }
                                    }
                                    MessageType::Config => {
                                        if f.payload.len() < 12 {
                                            continue;
                                        }
                                        let (nonce, ct) = f.payload.split_at(12);
                                        let mut n = [0u8; 12];
                                        n.copy_from_slice(nonce);
                                        match decrypt(&key, &n, ct) {
                                            Ok(pt) => {
                                                if let Ok(cf) =
                                                    bincode::deserialize::<ConfigFrame>(&pt)
                                                {
                                                    match cf {
                                                        ConfigFrame::Query { request_id, kind } => {
                                                            self.handle_config_query(request_id, kind, &peer_id).await;
                                                        }
                                                        ConfigFrame::Reply { request_id, server_url, network_token } => {
                                                            self.handle_config_reply(
                                                                ConfigReply::HasConfig { server_url, network_token },
                                                                &request_id,
                                                            );
                                                        }
                                                        ConfigFrame::NotConfigured { request_id } => {
                                                            self.handle_config_reply(
                                                                ConfigReply::NotConfigured,
                                                                &request_id,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            Err(e) => tracing::warn!("config decrypt failed: {e}"),
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
            }
        }

        // 清理：仅当表中登记的仍是**本条**连接时才摘除。若期间已被更新的连接取代，
        // 无条件 remove 会把活着的新连接一并删掉，本机将只收不发。
        let was_current = {
            let mut g = self.peers.lock();
            match g.get(&peer_id) {
                Some(p) if p.conn_id == conn_id => {
                    g.remove(&peer_id);
                    true
                }
                _ => false,
            }
        };
        if was_current {
            if let Some(app) = self.app.lock().clone() {
                let _ = app.emit("peer-disconnected", &peer_id);
            }
            tracing::info!("connection to {} closed", peer_name);
        } else {
            tracing::debug!("{peer_name} 的旧连接 #{conn_id} 退出，当前连接不受影响");
        }
        // 移出已连地址集合，允许监控任务在断线后重新兜底重连
        self.connected_addrs.lock().remove(&peer_addr);
        Ok(())
    }
}

async fn send_frame<S>(
    ws: &mut WebSocketStream<S>,
    msg_type: MessageType,
    payload: &[u8],
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    ws.send(Message::Binary(
        MessageFrame::new(msg_type, payload.to_vec()).encode(),
    ))
    .await
    .map_err(|e| anyhow::anyhow!("ws send: {e}"))
}

/// 读取下一个二进制帧，跳过控制/非二进制帧；连接关闭或出错时返回 Err。
/// 握手阶段单帧读取限时。
///
/// 嗅探（5s）与 WS accept（5s）之后，握手仍可能被「连上但不发帧」的对端无限拖住，
/// 而每个握手都占着一个入站并发许可（64 个即可拒掉所有入站）。正常握手是毫秒级，
/// 10s 只用于兜住恶意/失联对端。
const HANDSHAKE_RECV_TIMEOUT: Duration = Duration::from_secs(10);

/// 带限时的握手读帧：超时按错误上报（调用方记日志并断开）。
async fn recv_frame_timed<S>(ws: &mut WebSocketStream<S>) -> anyhow::Result<(MessageType, Vec<u8>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    match tokio::time::timeout(HANDSHAKE_RECV_TIMEOUT, recv_frame(ws)).await {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!(
            "握手读帧超时（{}s 内未收到对端帧）",
            HANDSHAKE_RECV_TIMEOUT.as_secs()
        )),
    }
}

async fn recv_frame<S>(ws: &mut WebSocketStream<S>) -> anyhow::Result<(MessageType, Vec<u8>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    while let Some(m) = ws.next().await {
        match m {
            Ok(Message::Binary(b)) => {
                let f =
                    MessageFrame::decode(&b).map_err(|e| anyhow::anyhow!("decode frame: {e}"))?;
                return Ok((f.msg_type, f.payload));
            }
            Ok(Message::Close(_)) | Err(_) => {
                return Err(anyhow::anyhow!("connection closed during handshake"));
            }
            _ => {}
        }
    }
    Err(anyhow::anyhow!("connection closed during handshake"))
}

fn derive_session_key(shared: &[u8; 32]) -> anyhow::Result<[u8; 32]> {
    let okm = derive_session_keys(shared, b"clipsync-session-v1")
        .map_err(|e| anyhow::anyhow!("kdf: {e}"))?;
    let (enc, _mac) = split_keys(okm);
    Ok(enc)
}

/// 解码 64 位十六进制字符串为 32 字节（link secret 存储格式）。
fn hex_decode_32(s: &str) -> anyhow::Result<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        anyhow::bail!("长度应为 64，实际 {}", bytes.len());
    }
    let mut out = [0u8; 32];
    for (i, chunk) in bytes.chunks(2).enumerate() {
        let hi = (chunk[0] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow::anyhow!("非法十六进制字符"))?;
        let lo = (chunk[1] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow::anyhow!("非法十六进制字符"))?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Ok(out)
}

type HmacSha256 = Hmac<Sha256>;

/// 生成口令确认标签：`HMAC(session_key, VERIFY_CONTEXT || device_id)`。
///
/// 每端用**自己的 id** 生成待发送标签，用**对端 id** 生成期望值来核对，
/// 保证两端计算出的两个标签一一对应；口令不同则会话密钥不同，标签必然对不上。
fn verify_tag(key: &[u8; 32], device_id: &str) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac accepts 32-byte key");
    mac.update(VERIFY_CONTEXT);
    mac.update(device_id.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// 派生长期重连口令：`hex(HMAC(session_key, LINK_CONTEXT))`。
///
/// 两端会话密钥相同 → 派生结果必然相同，因此双方无需再交换任何东西即可各自
/// 保存同一个口令。用它替代用户输入的 6 位码有两点好处：熵高得多（256 bit
/// 而非 20 bit），且用户可见的配对码不会变成长期凭据。
fn derive_link_secret(key: &[u8; 32]) -> String {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac accepts 32-byte key");
    mac.update(LINK_CONTEXT);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// 定长常量时间比较，避免通过比较耗时泄漏标签前缀信息。
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn sha256_hex(data: &[u8]) -> String {
    let h = Sha256::digest(data);
    h.iter().map(|b| format!("{:02x}", b)).collect()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 从 `host:port` 解析出 (host, port)；空串或端口非法时返回 None。
/// 取最后一个 `:` 作为分隔，兼容大多数 IPv4/域名地址（IPv6 不在 MVP 局域网范围内）。
fn parse_host_port(s: &str) -> Option<(String, u16)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (h, p) = s.rsplit_once(':')?;
    let port: u16 = p.parse().ok()?;
    if h.is_empty() {
        return None;
    }
    Some((h.to_string(), port))
}

/// 从对端 IPv4 地址推断 lan_group（取前三段）。失败/非 IPv4 返回空串，调用方据此跳过。
fn lan_group_from_addr(addr: &str) -> String {
    let ip: std::net::Ipv4Addr = match addr.parse() {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    let oct = ip.octets();
    format!("{}.{}.{}", oct[0], oct[1], oct[2])
}

/// 单个已配对局域网设备返回的服务端配置候选（按 (server_url, network_token) 分组前的扁平项）。
#[derive(Debug, Clone, Serialize)]
pub struct LanServerConfigSource {
    pub device_id: String,
    pub device_name: String,
    pub lan_group: String,
}

/// 返回给渲染器的**脱敏**扫描结果。
///
/// 明文 `network_token`（既是中继鉴权凭证、又是跨 LAN 端到端加密密钥，等同口令）
/// **不离开 Rust 边界**：前端只拿到 `group_id` 与掩码，选中时把 `group_id` 回传，
/// 由后端取出完整配置写入本机。否则渲染器一被注入（或前端出 bug）就能直接把
/// 对端设备的 Token 读走。
#[derive(Debug, Clone, Serialize)]
pub struct LanServerConfigSummary {
    /// 选中时回传给 `apply_lan_server_config` 的标识（一次性）
    pub group_id: String,
    /// 服务端地址：非机密（弹窗要展示 host、用户要核对），照常返回
    pub server_url: String,
    /// Token 掩码（形如 `abcd••••wxyz`），无 Token 时为空串
    pub token_masked: String,
    pub has_token: bool,
    pub sources: Vec<LanServerConfigSource>,
}

/// Token 掩码：仅保留首尾各 4 字符，供 UI 展示（**永不返回明文**）。
fn mask_secret(s: &str) -> String {
    let n = s.chars().count();
    if n == 0 {
        return String::new();
    }
    if n <= 8 {
        // 太短则整体隐去：留 4+4 等于把短 Token 全暴露
        return "••••".to_string();
    }
    let head: String = s.chars().take(4).collect();
    let tail: String = s.chars().skip(n - 4).collect();
    format!("{head}••••{tail}")
}

/// 一组「相同 (server_url, network_token)」的局域网设备聚合（**仅 Rust 侧使用**，
/// 返回给渲染器的是上面的 `LanServerConfigSummary`）。
#[derive(Debug, Clone, Serialize)]
pub struct LanServerConfigGroup {
    pub server_url: String,
    pub network_token: String,
    pub sources: Vec<LanServerConfigSource>,
}

/// 单次扫描总超时（含收集 + 各端逐个超时）；超过则放弃等待，按已收到的聚合。
const LAN_SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2500);

/// 扫描结果缓存的有效期：明文 Token 只在内存驻留这段时间，且条目被取用即消费。
/// 过期后 `apply_lan_server_config` 会要求用户重新扫描（避免用过期配置覆盖本机）。
const LAN_CONFIG_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

impl ConnectionHub {
    /// 取出（一次性消费）某次扫描缓存的完整配置（含明文 Token）。
    /// 过期 / 不存在 / 已被取用 → None（调用方提示重新扫描）。
    pub fn take_lan_config(&self, group_id: &str) -> Option<LanServerConfigGroup> {
        let mut cache = self.lan_config_cache.lock();
        let now = std::time::Instant::now();
        cache.retain(|(_, _, at)| now.duration_since(*at) < LAN_CONFIG_CACHE_TTL);
        let idx = cache.iter().position(|(id, _, _)| id == group_id)?;
        let (_, group, _) = cache.remove(idx);
        Some(group)
    }

    /// 扫描本机已配对 + 局域网内可达的对端，询问其服务端配置。
    ///
    /// 行为契约：
    /// - 仅候选 = AppState.paired_devices ∩ AppState.discovered（保证对端在本局域网）；
    /// - 候选设备当前**未建立加密通道**（不在 `peers` 表里）时直接跳过——重启/初装
    ///   后第一次跑可让用户先在 P2P 视图里点一下设备触发重连，再回来按按钮；
    /// - 经加密 P2P 通道发 Config::Query{request_id, kind=0}，对端回 Config::Reply
    ///   或 NotConfigured；
    /// - 候选设备全无回复 / 全未配置 → 返回空 Vec；
    /// - 单个聚合结果 → 调用方直写不弹窗；多个 → 弹选择。
    pub async fn scan_lan_server_configs(self: &Arc<Self>) -> Vec<LanServerConfigSummary> {
        use std::time::Duration;
        // 1) 计算本机 lan_group：cfg.lan_group 非空直接用，否则用 infer（与 server_conn 同源逻辑）
        let (my_lg, candidate_devices) = {
            let app_guard = self.app.lock();
            let state = app_guard.as_ref().and_then(|a| a.try_state::<AppState>());
            let Some(state) = state else { return vec![] };
            let configured = state.config.lock().lan_group.clone();
            let my_lg = if !configured.trim().is_empty() {
                configured
            } else {
                // 与 server_conn::infer_lan_group 同算法：首个非回环 IPv4 的前 24 位
                crate::server_conn::infer_lan_group(&configured)
            };
            // 候选 = 配对注册表 ∩ 同局域网 ∩ 当前在线。
            // 注意：**不能**用 discovered 表——它只存未配对设备（mDNS 对已配对设备
            // 走 is_paired 分支从不写入，见 mdns.rs），已配对设备的信息在 registry
            // （PairedDevice.last_addr）。此前用「已配对 ∩ discovered」交集恒空，
            // 扫描必然返回空。地址取 last_addr（host:port），解析出 IP 后推断 lan_group。
            let peers_now: std::collections::HashSet<String> =
                self.peers.lock().keys().cloned().collect();
            let paired_list = state.registry.lock().list();
            let mut candidates: Vec<(String, String, String)> = Vec::new(); // (device_id, device_name, peer_lg)
            for dev in &paired_list {
                let id = dev.device_id.0.clone();
                if !self.paired_codes.lock().contains_key(&id) {
                    continue;
                }
                if !peers_now.contains(&id) {
                    // 当前未在线：跳过（配置查询走加密通道，必须已建立连接）
                    continue;
                }
                // last_addr 形如 "host:port"，取 host 部分推断 lan_group
                let Some(host) = dev
                    .last_addr
                    .as_deref()
                    .and_then(|s| s.rsplit_once(':'))
                    .map(|(h, _)| h)
                else {
                    continue;
                };
                let peer_lg = lan_group_from_addr(host);
                if peer_lg.is_empty() || peer_lg != my_lg {
                    continue;
                }
                candidates.push((id, dev.device_name.clone(), peer_lg));
            }
            (my_lg, candidates)
        };
        // 2) 总超时门闩：到点立刻结束等待，已收的足够聚合
        let started = std::time::Instant::now();
        let overall_deadline = started + LAN_SCAN_TIMEOUT;
        let mut rx_map = std::collections::HashMap::new(); // request_id -> (device_id, device_name, oneshot::Receiver<ConfigReply>)
        let mut pending: std::collections::HashMap<String, (String, String)> =
            std::collections::HashMap::new(); // device_id -> (request_id, device_name)
        for (device_id, device_name, _lg) in &candidate_devices {
            // 按**字符**截取前 8 个（不是字节切片）：device_id 可能不是纯 ASCII——
            // 它既可以来自用户可编辑的 config.json（resolve_device_id 不做字符集校验），
            // 也可以来自配对时对端自报的身份，一旦前 8 字节切在多字节字符中间，
            // `&device_id[..8]` 会直接 panic（字节索引必须落在字符边界上）。
            let id_brief: String = device_id.chars().take(8).collect();
            let request_id = format!("scan-{:016x}-{id_brief}", rand::random::<u64>());
            let (tx, rx) = tokio::sync::oneshot::channel::<ConfigReply>();
            self.config_queries.lock().insert(request_id.clone(), tx);
            rx_map.insert(
                request_id.clone(),
                (device_id.clone(), device_name.clone(), rx),
            );
            pending.insert(device_id.clone(), (request_id.clone(), device_name.clone()));
        }
        // 3) 发出 Query（每端各发一次；共享加密通道走 peers 表里的 tx）
        for (device_id, (request_id, _)) in &pending {
            let pt = bincode::serialize(&ConfigFrame::Query {
                request_id: request_id.clone(),
                kind: 0,
            })
            .unwrap_or_default();
            let frame = MessageFrame::new(MessageType::Config, pt);
            if let Some(peer) = self.peers.lock().get(device_id).cloned() {
                let _ = peer.tx.try_send(Outgoing::Config(frame));
            }
        }
        // 4) 收集回复 / 超时
        let mut replies: Vec<(String, String, ConfigReply)> = Vec::new(); // (device_id, device_name, reply)
        while !rx_map.is_empty() && std::time::Instant::now() < overall_deadline {
            // 简化：轮询 + 短间隔
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            // 清掉已收到的：用 iter_mut 拿到 &mut Receiver 才能 try_recv
            let mut done = Vec::new();
            for (rid, (did, dn, rx)) in rx_map.iter_mut() {
                match rx.try_recv() {
                    Ok(r) => {
                        replies.push((did.clone(), dn.clone(), r));
                        done.push(rid.clone());
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        done.push(rid.clone());
                    }
                }
            }
            for rid in done {
                rx_map.remove(&rid);
                self.config_queries.lock().remove(&rid);
            }
        }
        // 5) 清理剩余（oneshot sender 已 drop 在表里，无需 remove 也不可能再投递）
        self.config_queries.lock().clear();
        // 6) 聚合：按 (server_url, network_token) 分组；空 server_url+空 token 视为「未配置」丢弃
        let mut groups: std::collections::HashMap<(String, String), LanServerConfigGroup> =
            std::collections::HashMap::new();
        for (device_id, device_name, reply) in replies {
            let (server_url, network_token) = match reply {
                ConfigReply::HasConfig {
                    server_url,
                    network_token,
                } => (server_url, network_token),
                ConfigReply::NotConfigured => continue,
            };
            // 空 url + 空 token 视为「该端虽回复但实际未配置」，丢弃
            if server_url.trim().is_empty() && network_token.trim().is_empty() {
                continue;
            }
            let key = (server_url.clone(), network_token.clone());
            groups
                .entry(key)
                .or_insert_with(|| LanServerConfigGroup {
                    server_url: server_url.clone(),
                    network_token: network_token.clone(),
                    sources: Vec::new(),
                })
                .sources
                .push(LanServerConfigSource {
                    device_id,
                    device_name,
                    lan_group: my_lg.clone(),
                });
        }
        let mut out: Vec<LanServerConfigGroup> = groups.into_values().collect();
        // 稳定排序：按首个出现的 source.device_name 字典序，方便 UI 稳定显示
        out.sort_by(|a, b| {
            let an = a
                .sources
                .first()
                .map(|s| s.device_name.clone())
                .unwrap_or_default();
            let bn = b
                .sources
                .first()
                .map(|s| s.device_name.clone())
                .unwrap_or_default();
            an.cmp(&bn)
        });
        // 总耗时未到也没关系——已经收完；故意超时也只是提前返回已收到的
        let _ = Duration::from_millis(0);
        // 7) 完整结果（含明文 Token）留在 Rust 侧缓存，只把**脱敏摘要**返回渲染器。
        //    每次扫描整体覆盖缓存：既保证「选中项一定来自最近一次扫描」，也让明文
        //    不会长期驻留（TTL 5 分钟 + 被取用即消费，见 take_lan_config）。
        let scanned_at = std::time::Instant::now();
        let mut cache = self.lan_config_cache.lock();
        cache.clear();
        let mut summaries: Vec<LanServerConfigSummary> = Vec::with_capacity(out.len());
        for g in out {
            let group_id = Uuid::new_v4().to_string();
            summaries.push(LanServerConfigSummary {
                group_id: group_id.clone(),
                server_url: g.server_url.clone(),
                token_masked: mask_secret(&g.network_token),
                has_token: !g.network_token.is_empty(),
                sources: g.sources.clone(),
            });
            cache.push((group_id, g, scanned_at));
        }
        drop(cache);
        summaries
    }

    /// 收到 Config::Query 时调用：读本机服务端配置，把 Reply/NotConfigured 帧
    /// 通过 peers 表里询问方（from）的 tx **发回线路**。
    /// 注意：request_id 是**询问方**本地 oneshot 表的 key，本端（被询问方）表里
    /// 必然查不到——绝不能在本地表里找投递通道，那会导致 Reply 永远发不回去。
    async fn handle_config_query(&self, request_id: String, kind: u8, from: &str) {
        // 暂时仅支持 kind=0（服务端配置）；其他忽略
        if kind != 0 {
            return;
        }
        let app_guard = self.app.lock();
        let state_opt = app_guard.as_ref().and_then(|a| a.try_state::<AppState>());
        let Some(state) = state_opt else { return };
        let (server_url, network_token) = {
            let cfg = state.config.lock();
            (cfg.server_url.clone(), cfg.network_token.clone())
        };
        drop(app_guard); // 提前释放互斥锁（lock 已不需要）
        let has_cfg = !server_url.trim().is_empty();
        let pt = if has_cfg {
            bincode::serialize(&ConfigFrame::Reply {
                request_id,
                server_url,
                network_token,
            })
            .unwrap_or_default()
        } else {
            bincode::serialize(&ConfigFrame::NotConfigured { request_id }).unwrap_or_default()
        };
        let frame = MessageFrame::new(MessageType::Config, pt);
        let sent = self
            .peers
            .lock()
            .get(from)
            .map(|p| p.tx.try_send(Outgoing::Config(frame)).is_ok())
            .unwrap_or(false);
        tracing::info!(
            "LAN 配置查询：已回复 {}（has_config={}）",
            from,
            sent && has_cfg
        );
    }

    /// 收到 Config::Reply / NotConfigured 时调用：通过 request_id 投递到等待方。
    fn handle_config_reply(&self, reply: ConfigReply, request_id: &str) {
        if let Some(tx) = self.config_queries.lock().remove(request_id) {
            let _ = tx.send(reply);
        }
    }
}

/// 配置查询应答（对端 → 询问方）；仅在内存中流转，不序列化到磁盘。
#[derive(Debug, Clone)]
pub(crate) enum ConfigReply {
    HasConfig {
        server_url: String,
        network_token: String,
    },
    NotConfigured,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 「跳过 0 字节文件」：成对过滤后，清单与路径必须仍然一一对应。
    ///
    /// 这里最容易写错的不是「怎么判断空」，而是**只过滤了一侧** ——
    /// files 与 local_paths 一旦错位，对端收到的清单会指向错误的本地文件（发错内容）。
    #[test]
    fn drop_empty_entries_keeps_manifest_and_paths_aligned() {
        let meta = |name: &str, size: u64| FileMeta {
            file_name: name.to_string(),
            file_size: size,
            is_dir: false,
            relative_path: name.to_string(),
            modified_at: 0,
            mime_type: String::new(),
            hash: None,
        };
        let files = vec![
            meta("empty.txt", 0),
            meta("keep.bin", 3),
            meta("nested/also-empty", 0),
            meta("tail.bin", 9),
        ];
        let paths: Vec<PathBuf> = [
            "a/empty.txt",
            "a/keep.bin",
            "a/nested/also-empty",
            "a/tail.bin",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();

        let (kept_files, kept_paths, skipped) = ConnectionHub::drop_empty_entries(files, paths);

        assert_eq!(
            kept_files
                .iter()
                .map(|m| m.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["keep.bin", "tail.bin"]
        );
        assert_eq!(
            kept_paths,
            vec![PathBuf::from("a/keep.bin"), PathBuf::from("a/tail.bin")],
            "路径必须跟着对应的元数据一起留下，否则清单与实际文件错位"
        );
        assert_eq!(skipped, vec!["empty.txt", "nested/also-empty"]);
    }

    /// 全是空文件时 → 两边都清空（调用方据此直接返回，不广播）。
    #[test]
    fn drop_empty_entries_can_empty_everything() {
        let one_empty = FileMeta {
            file_name: "zero.dat".to_string(),
            file_size: 0,
            is_dir: false,
            relative_path: "zero.dat".to_string(),
            modified_at: 0,
            mime_type: String::new(),
            hash: None,
        };
        let (f, p, s) =
            ConnectionHub::drop_empty_entries(vec![one_empty], vec![PathBuf::from("dir/zero.dat")]);
        assert!(f.is_empty() && p.is_empty());
        assert_eq!(s, vec!["zero.dat"]);
    }

    /// 没有空文件时原样返回（顺序不变）。
    #[test]
    fn drop_empty_entries_is_noop_without_empty_files() {
        let files = vec![
            FileMeta {
                file_name: "a".into(),
                file_size: 1,
                is_dir: false,
                relative_path: "a".into(),
                modified_at: 0,
                mime_type: String::new(),
                hash: None,
            },
            FileMeta {
                file_name: "b".into(),
                file_size: 2,
                is_dir: false,
                relative_path: "b".into(),
                modified_at: 0,
                mime_type: String::new(),
                hash: None,
            },
        ];
        let paths = vec![PathBuf::from("d/a"), PathBuf::from("d/b")];
        let (f, p, s) = ConnectionHub::drop_empty_entries(files.clone(), paths.clone());
        assert_eq!(f.len(), 2);
        assert_eq!(p, paths);
        assert!(s.is_empty());
    }

    /// 回归测试：同一配对码下，两端**交叉核对**的口令确认标签必须相等。
    ///
    /// 早期实现两端都用「对端 id」生成标签后直接相互比较，即使会话密钥一致，
    /// 由于 id 不同，标签也永远不等，导致配对 100% 报「配对码不一致」。
    #[test]
    fn verify_tags_cross_match_with_same_code() {
        let pw = "123456";
        let init = start_initiator(pw);
        let resp = start_responder(pw);
        let init_msg = init.message.clone();
        let k_a = derive_session_key(&init.finish(&resp.message).unwrap()).unwrap();
        let k_b = derive_session_key(&resp.finish(&init_msg).unwrap()).unwrap();
        assert_eq!(k_a, k_b, "相同配对码应派生出相同会话密钥");

        let (id_a, id_b) = ("device-a", "device-b");
        // A 用自己的 id 发标签，B 用「A 的 id」算期望值核对
        assert!(ct_eq(&verify_tag(&k_a, id_a), &verify_tag(&k_b, id_a)));
        // 反方向同理
        assert!(ct_eq(&verify_tag(&k_b, id_b), &verify_tag(&k_a, id_b)));
    }

    /// 配对码不同 → 会话密钥不同 → 交叉核对必须失败。
    #[test]
    fn verify_tags_mismatch_with_wrong_code() {
        let init = start_initiator("123456");
        let resp = start_responder("654321");
        let init_msg = init.message.clone();
        let k_a = derive_session_key(&init.finish(&resp.message).unwrap()).unwrap();
        let k_b = derive_session_key(&resp.finish(&init_msg).unwrap()).unwrap();
        assert!(!ct_eq(
            &verify_tag(&k_a, "device-a"),
            &verify_tag(&k_b, "device-a")
        ));
    }

    /// 两端必须从各自算出的会话密钥派生出**同一个** link secret，
    /// 否则重启后一方用 A、另一方用 B，静默重连会永远失败。
    #[test]
    fn link_secret_matches_on_both_sides() {
        let pw = "482913";
        let init = start_initiator(pw);
        let resp = start_responder(pw);
        let init_msg = init.message.clone();
        let k_a = derive_session_key(&init.finish(&resp.message).unwrap()).unwrap();
        let k_b = derive_session_key(&resp.finish(&init_msg).unwrap()).unwrap();

        let link_a = derive_link_secret(&k_a);
        let link_b = derive_link_secret(&k_b);
        assert_eq!(link_a, link_b);
        // 应为 32 字节 HMAC 的十六进制，且不得等于用户输入的配对码
        assert_eq!(link_a.len(), 64);
        assert_ne!(link_a, pw);
    }

    /// link secret 必须与口令确认标签互不相同，避免把校验值当长期凭据外泄。
    #[test]
    fn link_secret_differs_from_verify_tag() {
        let key = [7u8; 32];
        let tag_hex: String = verify_tag(&key, "")
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        assert_ne!(derive_link_secret(&key), tag_hex);
    }

    #[test]
    fn ct_eq_rejects_length_and_content_diff() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    // ---- 文件回环（回声）防御测试 ----
    use crate::clipboard::types::FileMeta as TestFileMeta;
    use crate::device::identity::DeviceIdentity as TestDeviceIdentity;
    use crate::sync::engine::SyncEngine as TestSyncEngine;
    use std::sync::Arc as TestArc;
    use tokio::sync::mpsc as test_mpsc;

    /// 回归测试：本机复制文件后，对端把同一份文件作为 Offer 广播回来（回环），
    /// 接收方必须丢弃该 Offer，不进入本机待拉取列表、也不 emit 给前端。
    /// 重连失败日志节流：只在首次与 2 的幂次输出，错误变化时立刻输出。
    /// 目的：对端离线时每 5s 一次的重试不再把日志刷满（实测曾连续数小时刷屏）。
    #[test]
    fn reconnect_log_throttle_decides_correctly() {
        // 首次与 2 的幂次：输出
        for n in [1u32, 2, 4, 8, 16, 1024] {
            assert!(super::should_log_reconnect(n, false), "{n} 应输出");
        }
        // 中间的次数：静默
        for n in [3u32, 5, 6, 7, 100, 1000] {
            assert!(!super::should_log_reconnect(n, false), "{n} 应静默");
        }
        // 错误内容变化：无论第几次都要输出
        for n in [3u32, 7, 100] {
            assert!(super::should_log_reconnect(n, true), "{n} 错误变化应输出");
        }
    }

    /// 取消拉取 = **彻底删除**：条目不得再出现在任何列表里。
    ///
    /// 用户明确要求「取消就直接把它从所有位置删除不需要出现」——所以拉取开始时摘除的
    /// 条目在取消后**不能**退回（这是曾经的实现，已被要求撤销）。
    #[test]
    fn cancelled_pull_removes_pending_offer() {
        use std::sync::atomic::AtomicBool;
        use tokio::sync::mpsc as test_mpsc2;

        let identity = TestDeviceIdentity::new(
            crate::clipboard::types::DeviceId("cancel-del-test".into()),
            "cancel-del-test",
        )
        .unwrap();
        let engine = TestSyncEngine::new(identity.clone());
        let hub = ConnectionHub::new(TestArc::new(identity), TestArc::new(engine));

        let tid = "cancel-del-tid".to_string();
        let offer = super::PendingOffer {
            transfer_id: tid.clone(),
            device_id: "peer-1".to_string(),
            device_name: "对端".to_string(),
            files: vec![TestFileMeta {
                file_name: "a.bin".to_string(),
                file_size: 1024,
                is_dir: false,
                relative_path: "a.bin".to_string(),
                modified_at: 0,
                mime_type: String::new(),
                hash: None,
            }],
            top_names: vec!["a.bin".to_string()],
            has_folder: false,
            auto_pull: false,
            received_at: 1,
        };

        // 模拟「拉取已开始」：条目已从 pending_offers 摘除，active_pulls 里挂着传输
        let (tx, _rx) = test_mpsc2::channel(4);
        hub.active_pulls.lock().insert(
            tid.clone(),
            super::PullState {
                chunk_tx: tx,
                target_dir: std::env::temp_dir().join("clipsync-cancel-del-test"),
                files: offer.files.clone(),
                device_id: offer.device_id.clone(),
                total_bytes: 1024,
                cancelled: TestArc::new(AtomicBool::new(false)),
            },
        );

        hub.cancel_pull(&tid);

        assert!(
            hub.pending_offers_snapshot().is_empty(),
            "取消后条目必须彻底消失，不得退回待拉取清单"
        );
        assert!(
            hub.active_pulls.lock().is_empty(),
            "取消后不应残留进行中的传输"
        );
    }

    /// 扫描缓存的取用语义：**一次性消费 + 过期失效**。
    ///
    /// 这是「明文 Token 只在 Rust 侧短暂驻留」这条安全边界的支点：前端只拿到
    /// group_id，取用一次即销毁（防重放），过期即失效（防用陈旧配置覆盖本机）。
    #[test]
    fn lan_config_cache_is_one_shot_and_expires() {
        let identity = TestDeviceIdentity::new(
            crate::clipboard::types::DeviceId("lan-cfg-test".into()),
            "lan-cfg-test",
        )
        .unwrap();
        let engine = TestSyncEngine::new(identity.clone());
        let hub = ConnectionHub::new(TestArc::new(identity), TestArc::new(engine));

        let group = super::LanServerConfigGroup {
            server_url: "ws://relay.example/ws".to_string(),
            network_token: "SECRET-TOKEN".to_string(),
            sources: Vec::new(),
        };
        // 新鲜条目：可取，且只能取一次
        hub.lan_config_cache.lock().push((
            "g1".to_string(),
            group.clone(),
            std::time::Instant::now(),
        ));
        let got = hub.take_lan_config("g1").expect("新鲜条目应可取到");
        assert_eq!(got.network_token, "SECRET-TOKEN");
        assert!(
            hub.take_lan_config("g1").is_none(),
            "group_id 必须一次性消费（防用同一个 id 反复应用/重放）"
        );

        // 过期条目：直接失效
        let old = std::time::Instant::now()
            - super::LAN_CONFIG_CACHE_TTL
            - std::time::Duration::from_secs(1);
        hub.lan_config_cache
            .lock()
            .push(("g2".to_string(), group, old));
        assert!(
            hub.take_lan_config("g2").is_none(),
            "超过 TTL 的扫描结果必须失效"
        );

        // 未知 id：不 panic、返回 None
        assert!(hub.take_lan_config("does-not-exist").is_none());
    }

    /// Token 掩码：明文永不出 Rust，返回前必须只剩首尾 4 字符；短 Token 整体隐去。
    #[test]
    fn mask_secret_hides_token_body() {
        assert_eq!(super::mask_secret("abcdefghijklmnop"), "abcd••••mnop");
        assert_eq!(super::mask_secret("12345678"), "••••");
        assert_eq!(super::mask_secret(""), "");
        assert_eq!(super::mask_secret("abc"), "••••");
        // 关键性质：掩码里不含原文的中段（无法从中还原 Token）
        let m = super::mask_secret("SECRETTOKENVALUE123");
        assert!(!m.contains("ETTOKENVALUE"));
    }

    /// 否则表现为「本机复制的文件又出现在本机待拉取列表（本机也拉取了）」。
    #[tokio::test]
    async fn local_file_echo_from_peer_is_dropped() {
        let identity = TestDeviceIdentity::new(
            crate::clipboard::types::DeviceId("echo-test-node".into()),
            "echo-test-node",
        )
        .unwrap();
        let engine = TestSyncEngine::new(identity.clone());
        let hub = ConnectionHub::new(TestArc::new(identity), TestArc::new(engine));

        // 1) 模拟本机复制一个真实存在的文件 → 进入 active_offers（不进本机待拉取）
        let tmp = std::env::temp_dir().join("clipsync_echo_test.txt");
        std::fs::write(&tmp, b"hello clipsync").unwrap();
        hub.offer_local_files(vec![tmp.clone()]).await;
        assert!(
            !hub.active_offers.lock().is_empty(),
            "本机复制后 active_offers 应非空"
        );
        assert!(hub.pending_offers.lock().is_empty());

        // 2) 构造「对端回环 Offer」：device_id 是别的设备、文件指纹与本机一致
        let size = std::fs::metadata(&tmp).unwrap().len();
        let echo_files = vec![TestFileMeta {
            file_name: tmp.file_name().unwrap().to_string_lossy().to_string(),
            file_size: size,
            is_dir: false,
            relative_path: "clipsync_echo_test.txt".to_string(),
            modified_at: 0,
            mime_type: String::new(),
            hash: None,
        }];
        let echo_offer = FileFrame::Offer {
            transfer_id: "echo-transfer-1".to_string(),
            device_id: "fake-peer-not-self".to_string(),
            device_name: "WindowsPC".to_string(),
            files: echo_files,
            top_names: vec![],
            has_folder: false,
        };
        let (tx, _rx) = test_mpsc::channel::<Outgoing>(OUT_QUEUE_CAPACITY);

        // 3) 处理该回环 Offer
        let h = TestArc::clone(&hub);
        h.handle_file_frame(echo_offer, &tx, "fake-peer-not-self")
            .await;

        // 4) 断言：本机待拉取列表仍为空（回声被丢弃）
        assert!(
            hub.pending_offers.lock().is_empty(),
            "回环 Offer 不应进入本机待拉取列表"
        );

        let _ = std::fs::remove_file(&tmp);
    }

    /// 反向保证：真实的、文件指纹不在本机 active_offers 的对端 Offer 必须正常进入待拉取列表。
    #[tokio::test]
    async fn genuine_remote_offer_is_accepted() {
        let identity = TestDeviceIdentity::new(
            crate::clipboard::types::DeviceId("echo-test-node-2".into()),
            "echo-test-node-2",
        )
        .unwrap();
        let engine = TestSyncEngine::new(identity.clone());
        let hub = ConnectionHub::new(TestArc::new(identity), TestArc::new(engine));

        let remote_files = vec![TestFileMeta {
            file_name: "photo.png".to_string(),
            file_size: 9999,
            is_dir: false,
            relative_path: "photo.png".to_string(),
            modified_at: 0,
            mime_type: String::new(),
            hash: None,
        }];
        let offer = FileFrame::Offer {
            transfer_id: "remote-transfer-1".to_string(),
            device_id: "genuine-peer".to_string(),
            device_name: "WindowsPC".to_string(),
            files: remote_files,
            top_names: vec![],
            has_folder: false,
        };
        let (tx, _rx) = test_mpsc::channel::<Outgoing>(OUT_QUEUE_CAPACITY);
        let h = TestArc::clone(&hub);
        h.handle_file_frame(offer, &tx, "genuine-peer").await;

        assert_eq!(
            hub.pending_offers.lock().len(),
            1,
            "真实对端 Offer 应进入待拉取列表"
        );
    }

    #[test]
    fn offer_fingerprint_ignores_relative_path_and_size() {
        let a = TestFileMeta {
            file_name: "doc.txt".into(),
            file_size: 1234,
            is_dir: false,
            relative_path: "doc.txt".into(),
            modified_at: 0,
            mime_type: String::new(),
            hash: None,
        };
        let mut b = a.clone();
        b.relative_path = "nested/sub/doc.txt".into(); // 不同 relative_path
        assert_eq!(
            ConnectionHub::offer_fingerprint(std::slice::from_ref(&a)),
            ConnectionHub::offer_fingerprint(std::slice::from_ref(&b))
        );

        let mut c = a.clone();
        c.file_size = 9999; // 不同大小
        assert_ne!(
            ConnectionHub::offer_fingerprint(&[a]),
            ConnectionHub::offer_fingerprint(&[c])
        );
    }
}
