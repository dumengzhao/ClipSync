//! Tauri 命令定义
//!
//! 前端通过 `invoke()` 调用这些命令

use serde::Serialize;
use tauri::{AppHandle, State};

use tauri_plugin_autostart::ManagerExt;

// `pull_cross_lan` 需要 emit 拉取结果给「待拉取小窗」（release 同样需要），
// 故 Emitter 不再限定 debug 构建。
use tauri::Emitter;
// `get_webview_window` 在 `show/hide_pull_toast`（Windows 小窗显隐，release 同样需要）
// 与 `debug_simulate_offer`（仅 debug）中均使用，故 `Manager` 必须在 release 也导入，
// 不能限定 debug——否则 release 构建会报 `get_webview_window` 找不到。
use tauri::Manager;

use crate::clipboard::types::ClipboardContent;
use crate::clipboard::ClipboardProvider;
use crate::config::settings::ManualAddress;
use crate::device::registry::{PairedDevice, TrustLevel};
use crate::discovery::manual::ManualAddressBook;
use crate::discovery::DiscoveredPeer;
use crate::AppState;

#[cfg(debug_assertions)]
use crate::clipboard::types::FileMeta;
use crate::transfer::manager::LanServerConfigSummary;
#[cfg(debug_assertions)]
use crate::transfer::manager::Outgoing;
#[cfg(debug_assertions)]
use crate::transfer::websocket::FileFrame;
#[cfg(debug_assertions)]
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(debug_assertions)]
use tokio::sync::mpsc;

#[tauri::command]
pub fn get_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
pub fn get_device_id(state: State<AppState>) -> String {
    state.identity.id.0.clone()
}

#[tauri::command]
pub fn get_device_name(state: State<AppState>) -> String {
    state.config.lock().device_name.clone()
}

#[tauri::command]
pub fn get_config(state: State<AppState>) -> crate::config::AppConfig {
    let mut cfg = state.config.lock().clone();
    // 网络 Token（= 跨 LAN 的鉴权凭证兼端到端加密密钥，等同口令）**不回传渲染器**：
    // 它只用于 Rust 侧向服务端认证与派生 network_key，前端唯一需要知道的是
    // 「有没有配置」。这里用占位符替代真值，`set_config` 见到占位符即保持现值，
    // 于是整份配置回写（前端 persist 全量提交）的语义不受影响、也不暴露密钥。
    if !cfg.network_token.is_empty() {
        cfg.network_token = NETWORK_TOKEN_SENTINEL.to_string();
    }
    cfg
}

/// 网络 Token 的占位符，见 `get_config` / `set_config` 的说明。
pub const NETWORK_TOKEN_SENTINEL: &str = "__clipsync_token_unchanged__";

/// 主窗口当前尺寸（逻辑像素），供设置页「获取实时宽高」按钮获取并回填默认窗口宽高。
#[derive(serde::Serialize)]
pub struct WindowSize {
    pub width: u32,
    pub height: u32,
}

/// 获取主窗口当前实际尺寸（逻辑像素）。与启动时 `set_size(LogicalSize)` 使用同一坐标系，
/// 因此获取后回填保存，下次启动会得到完全一致的窗口尺寸。
#[tauri::command]
pub fn get_window_size(app: AppHandle) -> Result<WindowSize, String> {
    let w = app
        .get_webview_window("main")
        .ok_or_else(|| "找不到主窗口".to_string())?;
    // 用 outer_size 而非 inner_size：本应用窗口 decorations=false（无边框），
    // inner_size 读取的是 webview 内容区，在窗口初次布局完成前会瞬态返回 0，
    // 而 outer_size 取 NSWindow 自身尺寸（创建即确定），始终可靠。
    let size = w.outer_size().map_err(|e| e.to_string())?;
    let scale = w.scale_factor().map_err(|e| e.to_string())?;
    let logical = size.to_logical::<f64>(scale);
    let mut width = logical.width.round() as i64;
    let mut height = logical.height.round() as i64;
    // 兜底：极少数情况下 outer_size 仍为 0，回退到 tauri.conf.json 的默认 800x600，
    // 避免设置页把输入框填成 0。
    if width <= 0 {
        width = 800;
    }
    if height <= 0 {
        height = 600;
    }
    tracing::info!(
        "get_window_size: raw={:?} scale={} -> {}x{}",
        size,
        scale,
        width,
        height
    );
    Ok(WindowSize {
        width: width as u32,
        height: height as u32,
    })
}

/// 更新并持久化配置（如监听端口）。
///
/// - 校验端口范围（1..=65535）
/// - 写入磁盘，重启后仍生效
/// - 若启用 mDNS 且端口变化，立即按新端口重新广播（端口为可配置默认，不写死）
#[tauri::command]
pub fn set_config(
    state: State<AppState>,
    app: AppHandle,
    cfg: crate::config::AppConfig,
) -> Result<(), String> {
    let mut cfg = cfg;
    // Token：**渲染器提交一律不能写空**。两种输入都按「不改动」处理：
    //   ① 哨兵 —— 前端拿不到真值时整份回写的正常形态；
    //   ② 空串 —— 前端把「已设置（占位显示为空）」的输入框当空串提交。2026-09-16 实际
    //      发生过：一次失焦即触发 save_config 删除密钥链条目、跨 LAN 直接断连，而服务端
    //      只存 token 的 hash，**抹掉即不可恢复**。
    // 守卫只放在这里（不放 apply_config）：否则 `clear_network_token` 的显式清空
    // 会被自己挡住（空串被当成「不改动」）。真正的清空只有那一条命令。
    if cfg.network_token.is_empty() || cfg.network_token == NETWORK_TOKEN_SENTINEL {
        let cur = state.config.lock().network_token.clone();
        if cfg.network_token.is_empty() && !cur.is_empty() {
            // 留痕：空串来源值得警惕（说明前端把「已设置」的输入框当空串提交了）
            tracing::warn!(
                "set_config 收到空 network_token，按「不改动」处理（保持已保存的 Token）"
            );
        }
        cfg.network_token = cur;
    }
    apply_config(&state, &app, cfg)
}

/// 应用并持久化一份配置（**命令层与内部调用共用的唯一入口**）。
///
/// 把「校验 → 落盘 → 同步各子系统」集中在这里：`set_config`（渲染器提交）与
/// `apply_lan_server_config`（从局域网设备复制的配置）都必须走同一套规则，
/// 否则两条路径迟早出现「一边校验、一边不校验」的分叉。
pub fn apply_config(
    state: &AppState,
    app: &AppHandle,
    cfg: crate::config::AppConfig,
) -> Result<(), String> {
    if cfg.listen_port == 0 {
        return Err("listen_port 不能为 0（有效范围 1..=65535）".to_string());
    }

    // ext_file_ep = 对外文件地址 `IPv4[:port]`：含端口时拉取端按该端口直连
    // （对端可能走内网穿透代理端口 ≠ listen_port，故不能在本机强行覆盖为 listen_port）。
    // 空字符串视为「未配置对外地址」，跨 LAN 文件不可拉取。
    let mut cfg = cfg;
    cfg.ext_file_ep = cfg.ext_file_ep.trim().to_string();

    // device_id 是身份权威值（启动时解析并落盘），不允许经配置保存被清空或改成空值；
    // 前端提交的空值一律以内存中的现值为准，防止身份意外丢失导致重生成。
    if cfg.device_id.trim().is_empty() {
        cfg.device_id = state.config.lock().device_id.clone();
    }

    // device_name 同理：空名会让标题栏/状态栏设备名消失，以内存现值兜底。
    if cfg.device_name.trim().is_empty() {
        cfg.device_name = state.config.lock().device_name.clone();
    }

    // ---- 字段校验：命令参数来自渲染器，宽松落盘等于把配置交给注入脚本 ----
    // server_url：只允许 ws/wss（否则会被当成明文 ws 静默连错地址——历史上
    // 用户填 https:// 就是这样被静默转成 ws 的）；空串表示未配置。
    {
        let url = cfg.server_url.trim();
        if !url.is_empty() && !(url.starts_with("ws://") || url.starts_with("wss://")) {
            return Err("服务端地址必须以 ws:// 或 wss:// 开头（https 请写成 wss://）".to_string());
        }
        if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("服务端地址不能包含空白或控制字符".to_string());
        }
        cfg.server_url = url.to_string();
    }
    // ext_file_ep：严格 host[:port]，拒绝 scheme/路径/userinfo 等形态
    // （该值还会被远端提供并直接拼成请求地址，宽松解析即 SSRF 面）
    {
        let ep = cfg.ext_file_ep.trim();
        if !ep.is_empty() && !crate::server_conn::ext_file_ep_is_valid(ep) {
            return Err(
                "对外文件地址格式非法：应为 IP 或域名，可选带端口（如 1.2.3.4:20071）；走 HTTPS 反代时可加 https:// 前缀（如 https://clipsync.example.com）".to_string(),
            );
        }
        cfg.ext_file_ep = ep.to_string();
    }
    // sync_dir：允许留空（用系统下载目录）；给了就必须是**用户目录下的绝对路径**，
    // 拒绝盘符根/系统目录——落盘位置由对端文件名参与构造，指到系统目录等于把
    // 写入点放到危险位置。
    if let Some(dir) = cfg
        .sync_dir
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        if dir.contains('\u{0}') {
            return Err("文件同步目录非法".to_string());
        }
        let path = std::path::Path::new(dir);
        if !path.is_absolute() {
            return Err("文件同步目录必须是绝对路径".to_string());
        }
        let bad = {
            let lower = dir.to_ascii_lowercase();
            let windows_block = [r"c:\windows", r"c:\program files", r"c:\programdata"]
                .iter()
                .any(|p| lower.starts_with(p));
            windows_block
                || path.parent().is_none() // 盘符根 / "/"
                || lower == "/etc"
                || lower.starts_with("/etc/")
                || lower.starts_with("/usr/")
                || lower.starts_with("/system/")
        };
        if bad {
            return Err("文件同步目录不能是系统目录或磁盘根目录".to_string());
        }
        cfg.sync_dir = Some(dir.to_string());
    }

    // 配对码：必须满足当前高熵格式（12 位 base32）。用户可能手工改成弱口令
    //（如 "1234"），而它是 SPAKE2 的口令，弱到可被离线穷举即等于配对可被冒充；
    // 非法/空值一律换成新生成的强码，保证「存下来的码永远可用且够强」。
    cfg.pairing_code = {
        let normalized = crate::crypto::pake::normalize_pairing_code(&cfg.pairing_code);
        if crate::crypto::pake::pairing_code_is_current(&normalized) {
            normalized
        } else {
            let fresh = crate::crypto::pake::generate_pairing_code();
            tracing::warn!("提交的配对码格式非法（非 12 位 base32），已自动换成新码");
            fresh
        }
    };

    crate::config::save_config(app, &cfg).map_err(|e| e.to_string())?;
    *state.config.lock() = cfg.clone();

    // 开机自启：配置切换立即注册/移除系统自启条目（与启动时对齐逻辑一致）
    {
        let mgr = app.autolaunch();
        if let Err(e) = if cfg.auto_start {
            mgr.enable()
        } else {
            mgr.disable()
        } {
            tracing::warn!("autostart 切换失败: {e}");
        }
    }

    // 同步「配对码」到连接中枢（应答方首配对的常驻口令）
    state.hub.set_pairing_code(cfg.pairing_code.clone());
    // 同步「文件夹文件数上限」到连接中枢（复制文件夹超限拦截阈值）
    state.hub.set_max_folder_files(cfg.max_folder_files);
    // 同步「跳过 0 字节文件」到连接中枢（复制空文件时不广播）
    state.hub.set_skip_empty_files(cfg.skip_empty_files);

    // 同步手动地址簿：配置是持久化真源，每次保存都据此重建内存地址簿，
    // 使监控任务的兜底直连始终读到最新地址（重启时 lib.rs 也已据此初始化）。
    {
        let mut book = state.manual.lock();
        *book = ManualAddressBook::new();
        for a in &cfg.manual_addresses {
            book.add(a.clone());
        }
    }

    if cfg.enable_mdns {
        let identity = state.identity.clone();
        if let Err(e) = state.discovery.reconfigure(app, &identity, cfg.listen_port) {
            tracing::warn!("mDNS reconfigure on port change failed: {e}");
        }
    }

    // 跨局域网服务端配置可能已变更：唤醒连接循环立即重连（无需重启应用）。
    // 重连会让服务端刷新本机 ext_file_ep（对外可达 IP）等节点信息，其它在线设备实时可见。
    {
        let sc = state.server_conn.lock();
        if let Some(sc) = sc.as_ref() {
            sc.reconnect();
        }
    }

    Ok(())
}

/// 打开（或聚焦已存在的）设置窗口。
///
/// 设置窗口与主窗口**共享同一个前端 bundle**，仅通过窗口 label 区分页面：
/// 前端读取 `getCurrentWindow().label`，为 `"settings"` 时渲染 `SettingsPage`，
/// 否则渲染 `App`。因此这里统一用 `WebviewUrl::App("/")`——Tauri 在 dev/build 下
/// 自动映射到正确的前端地址（dev 下指向 Vite，build 下指向打包资源），**不写死任何
/// 端口**，且加载机制与主窗口完全一致，可避免早期用 `External(devUrl + "#/settings")`
/// 时出现的空白页问题。
/// 退出整个应用（供设置窗口的「退出 ClipSync」按钮调用，等价于托盘「退出 ClipSync」）
#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
pub fn open_settings(app: AppHandle) -> Result<(), String> {
    // 统一用主窗口内嵌显示设置视图：显示主窗口并置顶，再 emit 事件让前端切到 settings。
    // 不再为 release 建独立「settings」窗口——前端以 view 状态渲染（默认 main），
    // 独立窗未 emit open-settings 会停在主视图，表现为「托盘点设置打不开设置页」。
    if let Some(w) = tauri::Manager::get_webview_window(&app, "main") {
        // 窗口若已被最小化到任务栏，Windows 上 show()/set_focus() 不会还原（SW_SHOW 不还原
        // 最小化窗口），表现为「打开过主界面并最小化后再点设置没反应」。必须先 unminimize()
        // 才能正确弹到前台。
        if w.is_minimized().unwrap_or(false) {
            let _ = w.unminimize();
        }
        let _ = w.show();
        let _ = w.set_focus();
    }
    app.emit("open-settings", ()).map_err(|e| e.to_string())
}

/// 列出当前通过 mDNS 发现的局域网对端。
///
/// 已配对设备不会出现在发现列表里——它们归「已配对」列表管理，无需在发现区
/// 重复出现（用户也明确要求「已保存的配对不要出现在发现里」）。注意这里只过滤
/// 返回给前端的拷贝，内存中的 `state.discovered` 表保持完整，重连监控仍会据此
/// 对「已发现 + 已配对」的对端发起重连。
#[tauri::command]
pub fn list_discovered_peers(state: State<AppState>) -> Vec<DiscoveredPeer> {
    let paired: std::collections::HashSet<String> = state
        .registry
        .lock()
        .list()
        .into_iter()
        .map(|p| p.device_id.0)
        .collect();
    state
        .discovered
        .lock()
        .values()
        .filter(|p| !paired.contains(&p.device_id))
        .cloned()
        .collect()
}

/// 列出当前已建立加密通道的对端 device_id。
///
/// 前端挂载时主动拉取一次，兜底 `peer-connected` 事件可能早于监听就绪而丢失的竞态。
#[tauri::command]
pub fn list_connected_peers(state: State<AppState>) -> Vec<String> {
    state.hub.connected_peer_ids()
}

/// 用户在前端手动发起配对：作为发起方，使用用户输入的对方配对码连接指定对端。
///
/// 对端只需在其界面显示同一个配对码即可（首配对时本机作为应答方用它当 SPAKE2 口令），
/// 两端无需预先配置相同值。device_id 取自局域网发现列表。
#[tauri::command]
pub fn pair_with(state: State<AppState>, device_id: String, code: String) -> Result<(), String> {
    let peer = {
        let g = state.discovered.lock();
        g.get(&device_id).cloned()
    };
    let peer =
        peer.ok_or_else(|| format!("未发现设备 {device_id}（请确认对方已上线且在局域网内）"))?;
    let hub = state.hub.clone();
    tauri::async_runtime::spawn(async move {
        hub.pair_with(peer, code).await;
    });
    Ok(())
}

/// 通过手动地址（跨网络 / mDNS 被拦截）发起首配对：用用户输入的对方配对码
/// 作为 SPAKE2 口令连接对端。两端配对码各自独立、无需预先相同。
#[tauri::command]
pub fn pair_manual(
    state: State<AppState>,
    addr: String,
    port: u16,
    code: String,
) -> Result<(), String> {
    if addr.trim().is_empty() {
        return Err("地址不能为空".to_string());
    }
    let hub = state.hub.clone();
    tauri::async_runtime::spawn(async move {
        hub.pair_with_manual_address(addr, port, code).await;
    });
    Ok(())
}

/// 显式清空本机网络 Token（仅由设置页「清空」按钮调用）。
///
/// 单独成命令的原因：让「清空中继密钥」成为一个**显式、不可误触**的动作。
/// `set_config` 一律把空 token 视为「不改动」，否则前端把「已设置」的输入框
/// 当空串提交时就会悄悄抹掉密钥（服务端只存 token 的 hash，抹掉即不可恢复）。
/// 显式取出真实的网络 Token（仅由设置页「显示」按钮调用）。
///
/// 默认**不回显**：`get_config` 一律把真值换成占位符（见 `NETWORK_TOKEN_SENTINEL`），
/// 这样「空串 = 不改动」的语义才成立、真值也不随前端状态来回读写。
/// 想看/复制时走这个命令 —— 明文只在 Rust → 渲染器的这一次调用里出现。
#[tauri::command]
pub fn reveal_network_token(state: State<AppState>) -> Result<String, String> {
    Ok(state.config.lock().network_token.clone())
}

#[tauri::command]
pub fn clear_network_token(state: State<AppState>, app: AppHandle) -> Result<(), String> {
    let mut cfg = state.config.lock().clone();
    // 显式清空不可逆（服务端只存 token 的 hash，抹掉即无法找回）：留 WARN 便于回溯
    tracing::warn!("用户显式清空网络 Token（密钥链条目将删除，跨 LAN 同步会断开）");
    cfg.network_token = String::new();
    apply_config(&state, &app, cfg)
}

/// 重新生成本机「配对码」并立即持久化、同步到连接中枢。
///
/// 新码即刻生效（应答方首配对用它当 SPAKE2 口令）；已配对设备不受影响（它们走 link secret
/// 重连，不依赖本机配对码）。返回新生成的配对码供前端展示。
#[tauri::command]
pub fn regenerate_pairing_code(state: State<AppState>, app: AppHandle) -> Result<String, String> {
    let new_code = crate::crypto::pake::generate_pairing_code();
    {
        let mut cfg = state.config.lock();
        cfg.pairing_code = new_code.clone();
        crate::config::save_config(&app, &cfg).map_err(|e| e.to_string())?;
    }
    state.hub.set_pairing_code(new_code.clone());
    Ok(new_code)
}

/// 取消与某设备的配对：删除持久化的重连口令与设备记录，并断开当前连接。
///
/// 对端仍会保留自己那一侧的记录，但因本端不再接受它的静默重连，
/// 它会停在「离线」状态；双方都需重新配对才能恢复同步。
#[tauri::command]
pub fn unpair(state: State<AppState>, device_id: String) {
    state.hub.unpair(&device_id);
}

/// 拉取某次文件传输：从对端下载到本机 `sync_dir`，完成后自动写本机剪贴板。
#[tauri::command]
pub fn pull_files(state: State<AppState>, transfer_id: String) {
    let hub = state.hub.clone();
    tauri::async_runtime::spawn(async move {
        hub.pull_files(transfer_id).await;
    });
}

/// 取消本端发起的 P2P 拉取：立即终止落盘任务并通知发送方停止发分片。
#[tauri::command]
pub fn cancel_pull(state: State<AppState>, transfer_id: String) {
    state.hub.cancel_pull(&transfer_id);
}

/// 返回当前接收到的「待拉取」文件清单（前端挂载时主动拉取一次，兜底事件丢失）。
#[tauri::command]
pub fn list_pending_offers(state: State<AppState>) -> Vec<serde_json::Value> {
    state.hub.pending_offers_snapshot()
}

/// 清空客户端「接收到的」全部待处理清单：局域网待拉取（P2P）+ 跨 LAN 待复制。
/// 返回 (待拉取, 跨 LAN) 两条清单各自被清掉的条目数。
///
/// **只动客户端内存**：两份清单都在本进程（`hub.pending_offers` /
/// `AppState.cross_lan_offers`），不触碰服务端记录、也不影响对端。
/// 进行中的传输（`active_pulls`）不受影响，继续正常完成。
///
/// 清空后广播 `pending-offers-cleared`：主窗口列表与小窗各持一份 state，
/// 不广播的话另一个窗口会残留「点不动的死条目」（点击只会拿到「传输已失效」）。
#[tauri::command]
pub fn clear_received_offers(state: State<AppState>, app: AppHandle) -> serde_json::Value {
    let pending = state.hub.clear_pending_offers();
    let cross_lan = {
        let mut g = state.cross_lan_offers.lock();
        let n = g.len();
        g.clear();
        n
    };
    let _ = app.emit("pending-offers-cleared", pending + cross_lan);
    if pending + cross_lan > 0 {
        tracing::info!("用户清空接收到的清单：待拉取 {pending} 条、跨 LAN 待复制 {cross_lan} 条");
    }
    serde_json::json!({ "pending": pending, "cross_lan": cross_lan })
}

/// 丢弃单条**局域网（P2P）**待拉取条目 —— 拉取失败即终结。
///
/// 与跨 LAN 侧的失败删除对称（用户要求 2026-09-23：「失败就失败，直接删除重新复制」）。
/// 只动内存清单，不碰进行中的传输；想再要这份文件就让对端重新复制。
#[tauri::command]
pub fn drop_pending_offer(state: State<AppState>, transfer_id: String) -> usize {
    let n = state
        .hub
        .drop_pending_offers(std::slice::from_ref(&transfer_id));
    tracing::info!("拉取失败即终结：丢弃待拉取条目 {transfer_id}（移除 {n} 条）");
    n
}

/// 弹出「待拉取文件」小窗，定位统一由 Rust 负责：
/// macOS 落在屏幕右上角（跟随菜单栏托盘），Windows 落在右下角（跟随任务栏）。
/// 前端只在待拉取清空时主动 hide()，避免各端坐标错位。
#[tauri::command]
pub fn show_pull_toast(app: AppHandle) {
    crate::transfer::manager::ConnectionHub::show_pull_toast(&app);
}

/// 收起待拉取小窗。
///
/// macOS 补偿逻辑：小窗 show 时用了 `set_focus()`（可见性必需），这会让整个 App 被激活；
/// 等小窗 hide 之后，系统会自动把该 App 的下一个窗口顶上来 —— 表现为
/// 「关掉小窗却弹出主窗口」。这里在隐藏前记下主窗口原本的可见性，若它原本不可见
/// 却被系统带出来了，就延迟一小段再把它重新隐藏。
#[tauri::command]
pub fn hide_pull_toast(app: AppHandle) {
    // 仅在 macOS 分支使用；Windows/Linux 构建该 cfg 块被排除，故用 `_` 前缀静默
    // 「unused variable」警告（macOS 下仍正常读取，不影响补偿逻辑）。
    let _main_was_visible = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);

    if let Some(w) = app.get_webview_window("pull-toast") {
        let _ = w.hide();
        // Windows：Tauri 的 hide() 在 RDP/受限会话下同样可能静默失效（与 show() 同一类问题），
        // 这里用 Win32 ShowWindow(SW_HIDE) 兜底，确保「自动关闭」一定生效。
        // 注意：前端日志里的「hide_pull_toast 成功」只代表 invoke 返回成功，不代表窗口真隐藏了。
        #[cfg(windows)]
        if let Ok(h) = w.hwnd() {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, ShowWindow, SW_HIDE};
            let hwnd = HWND(h.0);
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
                if IsWindowVisible(hwnd).as_bool() {
                    tracing::warn!("hide_pull_toast(win32): ShowWindow(SW_HIDE) 后窗口仍可见");
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    if !_main_was_visible {
        let app2 = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let app3 = app2.clone();
            let _ = app2.run_on_main_thread(move || {
                if let Some(m) = app3.get_webview_window("main") {
                    if m.is_visible().unwrap_or(false) {
                        let _ = m.hide();
                        tracing::info!("hide_pull_toast: 主窗口被系统带出，已重新隐藏");
                    }
                }
            });
        });
    }
}

/// [DEBUG] 前端挂载上报：确认每个窗口实际渲染了哪个分支。
/// pull-toast 窗口必须渲染 PullToast；若渲染成 App，说明 `main.tsx` 的 `isToast`
/// 判断失效 —— 这类问题只看 Rust 日志永远发现不了，因为窗口照样 `is_visible()==true`，
/// 只是内容不对，用户自然认为"没弹"。
#[cfg(debug_assertions)]
#[tauri::command]
pub fn debug_report_mount(label: String, is_toast: bool) {
    tracing::info!(
        "[MOUNT] 窗口 {label} 挂载, is_toast={is_toast}, 渲染={}",
        if is_toast { "PullToast" } else { "App" }
    );
}

/// 前端诊断日志：把关键节点/错误文案上报到 Rust 日志（**release 也启用**）。
///
/// 2026-09-22 起从前端 DEV-only 改为始终可用：那次排查「拉取弹窗里显示的错误」时，
/// 用户看得见报错、我们却因为日志里一行都没有而完全查不到 —— 前端可见状态必须能落盘。
#[tauri::command]
pub fn frontend_log(window: tauri::WebviewWindow, msg: String) {
    // 带窗口 label：主窗口 / 小窗 / 日志窗口共用同一命令，日志里能区分来源。
    tracing::info!("[前端/{}] {}", window.label(), msg);
}

/// [DEBUG] 模拟一次**跨 LAN** 文件通知：走与真实跨 LAN 完全相同的链路
/// （emit cross-lan-file → show_pull_toast），用于验证小窗对跨 LAN 条目是否弹出。
#[cfg(debug_assertions)]
#[tauri::command]
pub fn simulate_cross_lan_offer(app: AppHandle) {
    // 每次生成不同的 key：真实场景下不同文件/不同时刻的通知 key 也不同，
    // 若固定 key 会被前端去重逻辑挡掉，测不出"第二次弹窗"的真实行为。
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let manifest = serde_json::json!([
        { "file_name": format!("跨LAN演示文件-{now}.zip"), "file_size": 3 * 1024 * 1024, "is_dir": false }
    ]);
    let offer = crate::server_conn::CrossLanOffer {
        from: format!("cross-lan-sim-{now}"),
        from_name: "跨LAN模拟设备".to_string(),
        manifest,
        ext_file_ep: format!("127.0.0.1:{}", 50000 + (now % 1000) as u16),
        received_at: now as u64,
    };
    let _ = app.emit("cross-lan-file", offer);
    // 与真实跨 LAN 路径保持一致：通知后弹出待拉取小窗
    crate::transfer::manager::ConnectionHub::show_pull_toast(&app);
    tracing::info!("SIM-CROSS-LAN 已发出模拟跨 LAN 文件通知");
}

/// [DEBUG] 手动模拟一次对端文件 Offer：走与真实对端完全相同的接收链路
/// （写 pending_offers → emit file-offer → show_pull_toast），用于在无对端时验证
/// 「待拉取小窗」是否真的弹出、定位是否正确。需在前端 / DevTools 主动调用，不会自动触发。
#[cfg(debug_assertions)]
#[tauri::command]
pub async fn simulate_incoming_offer(app: AppHandle) {
    debug_simulate_offer(app).await;
}

#[cfg(debug_assertions)]
pub(crate) async fn debug_simulate_offer(app: AppHandle) {
    let (tx, _rx) = mpsc::channel::<Outgoing>(crate::transfer::manager::OUT_QUEUE_CAPACITY);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let frame = FileFrame::Offer {
        transfer_id: format!("sim-{now}"),
        device_id: "sim-device-0000".to_string(),
        device_name: "模拟设备A".to_string(),
        files: vec![FileMeta {
            file_name: "演示文件.txt".to_string(),
            // 5MB：刻意超过 auto_pull 阈值（默认 1MB），这样不会走自动拉取，
            // 小窗会常驻显示「拉取」按钮，便于人工确认窗口是否弹出、位置是否正确。
            // （若小于阈值会自动拉取 → 因模拟对端不存在而失败，小窗一闪而过不好判断）
            file_size: 5 * 1024 * 1024,
            is_dir: false,
            relative_path: "演示文件.txt".to_string(),
            modified_at: 0,
            mime_type: "text/plain".to_string(),
            hash: None,
        }],
        top_names: vec!["演示文件.txt".to_string()],
        has_folder: false,
    };
    let hub = app.state::<AppState>().hub.clone();
    hub.handle_file_frame(frame, &tx, "sim").await;
    // 延迟检查 pull-toast 真实可见/聚焦状态，做实证
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        if let Some(w) = app2.get_webview_window("pull-toast") {
            let vis = w.is_visible().unwrap_or(false);
            let foc = w.is_focused().unwrap_or(false);
            tracing::info!("SIM-OFFER pull-toast 状态: visible={vis} focused={foc}");
        } else {
            tracing::warn!("SIM-OFFER pull-toast 窗口不存在，无法验证");
        }
    });
}

// 注意：以下两个命令必须复用引擎持有的常驻剪贴板句柄，不能自建临时实例。
// X11/Wayland 下临时实例一旦 Drop 就会失去 selection 所有权，写入等于白写。

#[tauri::command]
pub async fn get_clipboard(state: State<'_, AppState>) -> Result<String, String> {
    let cb = state.engine.clipboard();
    match cb.read().await {
        Ok(ClipboardContent::Text(t)) => Ok(t),
        Ok(_) => Err("clipboard does not contain text".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
pub async fn set_clipboard(state: State<'_, AppState>, text: String) -> Result<(), String> {
    let cb = state.engine.clipboard();
    cb.write(ClipboardContent::Text(text))
        .await
        .map_err(|e| e.to_string())
}

/// 已配对设备信息（转发给前端）
#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
    pub trusted: bool,
    pub last_seen: u64,
    /// 对端最后一次出现的可拨号地址（host:port），供前端展示和兜底重连参考
    pub last_addr: Option<String>,
}

impl From<PairedDevice> for DeviceInfo {
    fn from(p: PairedDevice) -> Self {
        Self {
            id: p.device_id.0,
            name: p.device_name,
            fingerprint: p.fingerprint,
            trusted: matches!(p.trust, TrustLevel::Verified),
            last_seen: p.last_seen,
            last_addr: p.last_addr,
        }
    }
}

#[tauri::command]
pub fn get_paired_devices(state: State<AppState>) -> Vec<DeviceInfo> {
    state
        .registry
        .lock()
        .list()
        .into_iter()
        .map(DeviceInfo::from)
        .collect()
}

#[tauri::command]
pub fn add_manual_address(state: State<AppState>, addr: ManualAddress) -> Result<(), String> {
    state.manual.lock().add(addr);
    Ok(())
}

#[tauri::command]
pub fn list_manual_addresses(state: State<AppState>) -> Vec<ManualAddress> {
    state.manual.lock().list()
}

#[tauri::command]
pub fn remove_manual_address(state: State<AppState>, label: String) -> Result<(), String> {
    if state.manual.lock().remove(&label) {
        Ok(())
    } else {
        Err(format!("manual address '{label}' not found"))
    }
}

/// 缓存统计（调试用）
#[derive(Debug, Clone, Serialize)]
pub struct CacheStats {
    pub entries: usize,
}

#[tauri::command]
pub fn cache_stats(state: State<AppState>) -> CacheStats {
    CacheStats {
        entries: state.cache.len(),
    }
}

/// 跨局域网服务端连接状态（0 未连接 / 1 待审批 / 2 已启用）。
#[tauri::command]
pub fn get_server_status(state: State<AppState>) -> u8 {
    match state.server_conn.lock().as_ref() {
        Some(sc) => match sc.status() {
            crate::server_conn::ServerStatus::Disconnected => 0,
            crate::server_conn::ServerStatus::Pending => 1,
            crate::server_conn::ServerStatus::Active => 2,
        },
        None => 0,
    }
}

/// 跨局域网已启用节点列表（来自服务端下发的 nodes_update）。
#[tauri::command]
pub fn get_server_nodes(state: State<AppState>) -> Vec<crate::server_conn::RemoteNode> {
    state
        .server_conn
        .lock()
        .as_ref()
        .map(|sc| sc.nodes())
        .unwrap_or_default()
}

/// 当前跨 LAN「待复制」清单（前端初始化快照；实时更新走 `cross-lan-file` 事件）。
#[tauri::command]
pub fn list_cross_lan_offers(state: State<AppState>) -> Vec<crate::server_conn::CrossLanOffer> {
    state.cross_lan_offers.lock().clone()
}

/// 拉取某条跨 LAN 文件通知：从对端 ext_file_ep 下载并写本机剪贴板。
/// `pull_id` 是前端待拉取条目 id（不含 `local:` 前缀），用于把进度/完成事件
/// 精确投递到对应条目；失败时补发 `file-pull-complete(ok:false)` 便于前端提示。
#[tauri::command]
pub async fn pull_cross_lan(
    app: AppHandle,
    state: State<'_, AppState>,
    pull_id: String,
    from: String,
    ext_file_ep: String,
    manifest: serde_json::Value,
) -> Result<(), String> {
    let sc = state.server_conn.lock().clone();
    let sc = sc.ok_or_else(|| "服务端未连接".to_string())?;
    let r = sc
        // manifest 传引用计数的克隆：失败分支要用原始值定位并删除该通知
        .pull_cross_lan(&pull_id, &from, &ext_file_ep, manifest.clone())
        .await
        .map_err(|e| e.to_string());
    // 用户主动取消：以专属事件收口（带 cancelled 标记），不走失败补发，
    // 避免前端把「用户取消」误显示成「拉取失败」。
    if matches!(&r, Err(e) if e == "__CANCELLED__") {
        let _ = app.emit(
            "file-pull-cancelled",
            serde_json::json!({ "transfer_id": pull_id, "kind": "cross" }),
        );
        // 取消 = **彻底删除**（用户明确要求「从所有位置删除不需要出现」）：
        // 前端在拉取开始时已移除该行；这里还必须把它从**后端缓冲**（`cross_lan_offers`）
        // 里删掉——否则重启后前端用挂载快照回填时，这条又会出现。
        if let Some(origin) = sc.take_cross_pull_origin(&pull_id) {
            let removed = {
                let mut g = state.cross_lan_offers.lock();
                let before = g.len();
                g.retain(|o| {
                    !(o.from == origin.from
                        && o.ext_file_ep == origin.ext_file_ep
                        && o.manifest == origin.manifest)
                });
                before - g.len()
            };
            tracing::info!("跨 LAN 拉取 {pull_id} 已取消：条目已从待复制清单删除（{removed} 条）");
        }
        // 推一份快照，让两个窗口以后端为准（该条目已不在其中）
        state.enforce_received_cap();
        return Ok(());
    }
    // 成功/失败等结局不再需要恢复用的原始通知，清掉避免堆积
    sc.drop_cross_pull_origin(&pull_id);
    // 拉取过程由 server_conn 实时上报 file-pull-progress / file-pull-complete(ok:true)。
    // 仅当整条拉取失败（如网络不可达）时在此补发一次失败完成事件，便于前端提示。
    if let Err(e) = &r {
        // **失败即终结**（用户要求 2026-09-23：「失败就失败，直接删除重新复制」）：
        // 把这条通知从待复制清单真正删掉。不删的话窗口下次挂载会用后端快照回填，
        // 失败条目又冒出来 —— 用户视角就是「删不掉、又回来了」，且看不出是哪条失败。
        // 想再要这份文件就让对端重新复制一次。
        let removed = {
            let mut g = state.cross_lan_offers.lock();
            let before = g.len();
            g.retain(|o| {
                !(o.from == from && o.ext_file_ep == ext_file_ep && o.manifest == manifest)
            });
            before - g.len()
        };
        state.enforce_received_cap();
        tracing::info!(
            "跨 LAN 拉取 {pull_id} 失败：条目已从待复制清单删除（{removed} 条），原因：{e}"
        );
        // 广播给两个窗口：主窗口/小窗各持一份 state，不广播就会残留点不动的死条目。
        // 带身份（from + ep + manifest）让前端能算出同一条的 id（crossItemBase 只依赖这三项）。
        let _ = app.emit(
            "cross-lan-offer-dropped",
            serde_json::json!({
                "from": from,
                "ext_file_ep": ext_file_ep,
                "manifest": manifest,
                "reason": "failed",
            }),
        );
        let _ = app.emit(
            "file-pull-complete",
            serde_json::json!({
                "transfer_id": pull_id,
                "ok": false,
                "error": e.clone(),
            }),
        );
    }
    r
}

/// 取消跨 LAN 拉取：置位取消标记，下载循环在下一个分片边界检测到后立即中止。
///
/// 与 P2P 取消不同：跨 LAN 的落盘循环就在 `pull_cross_lan` 命令自己的 await 里，
/// 发出的 Err 会被上方 `pull_cross_lan` 的失败补发逻辑捕获吗？不会——此处标记
/// 导致循环以 `Err("已取消")` 退出，`pull_cross_lan` 命令会照常补发
/// `file-pull-complete(ok:false)`，前端把它当作一次失败收口（文案区分取消与失败）。
#[tauri::command]
pub fn cancel_pull_cross_lan(state: State<AppState>, app: AppHandle, pull_id: String) {
    let sc = state.server_conn.lock().clone();
    let Some(sc) = sc else { return };
    let cancelled = sc.cancel_cross_pull(&pull_id);
    if cancelled {
        let _ = app.emit(
            "file-pull-progress",
            serde_json::json!({
                "transfer_id": pull_id,
                "received": 0,
                "total": 0,
                "percent": 0,
                "route": "lan",
            }),
        );
    }
}

/// 对外文件地址连通性探测结果（含对端身份，用于前端展示）。
#[derive(serde::Serialize)]
pub struct ProbeResult {
    /// 是否收到合法的 ClipSync ping 响应
    pub ok: bool,
    /// 对端 device_id（探测到 ClipSync 才有）
    pub device_id: Option<String>,
    /// 对端 device_name（同上）
    pub device_name: Option<String>,
    /// 对端版本（同上）
    pub version: Option<String>,
    /// 失败原因（ok=false 时给出可读消息）
    pub error: Option<String>,
}

/// 探测 `IPv4[:port]` 是否指向一台运行中的 ClipSync（即本机的对外文件地址可连通性）。
///
/// 设计要点：
/// - 走 HTTP `GET /clipsync/ping`，固定 5s connect+read 超时，对端要返回
///   `{device_id, device_name, version}` 三元组才算通过；
/// - 不携带任何凭据，探测端收到响应后用对端 device_id 与「本机已配对设备」或
///   「本机自身 device_id」做提示性比对（不在此函数内做强制校验，仅展示给用户）；
/// - 地址按输入原样使用（不补端口）；无 scheme 时补 `http://`；空 ep 直接报错。
#[tauri::command]
pub async fn probe_ext_file_ep(ep: String) -> Result<ProbeResult, String> {
    let ep = ep.trim().to_string();
    if ep.is_empty() {
        return Ok(ProbeResult {
            ok: false,
            device_id: None,
            device_name: None,
            version: None,
            error: Some("地址为空".to_string()),
        });
    }
    // 探测前先按与保存同一套规则校验：地址会被拼成请求 URL，宽松放行等于让调用方
    // 指定任意请求地址（路径/查询/userinfo 等）；前端虽也校验，但命令本身要守住边界。
    if !crate::server_conn::ext_file_ep_is_valid(&ep) {
        return Ok(ProbeResult {
            ok: false,
            device_id: None,
            device_name: None,
            version: None,
            error: Some("地址格式非法：应为 [http(s)://]IP 或域名[:端口]".to_string()),
        });
    }
    // 与跨 LAN 拉取的选路共用同一函数，保证「探测通过 = 保存后拉取可用」：
    // 地址按输入原样使用（不补端口），无 scheme 时补 http://。
    let url = format!(
        "{}/clipsync/ping",
        crate::server_conn::ext_file_ep_base(&ep)
    );
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .connect_timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            return Ok(ProbeResult {
                ok: false,
                device_id: None,
                device_name: None,
                version: None,
                error: Some(format!("无法连接 {ep}：{e}")),
            });
        }
    };
    let status = resp.status();
    let body = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            return Ok(ProbeResult {
                ok: false,
                device_id: None,
                device_name: None,
                version: None,
                error: Some(format!("读取响应失败：{e}")),
            });
        }
    };
    if !status.is_success() {
        return Ok(ProbeResult {
            ok: false,
            device_id: None,
            device_name: None,
            version: None,
            error: Some(format!(
                "HTTP {status}；请确认对端是运行中的 ClipSync 且端口可访问"
            )),
        });
    }
    // 解析 JSON：缺字段也判失败（避免客户端拼错格式后误判为通过）
    let v: serde_json::Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => {
            return Ok(ProbeResult {
                ok: false,
                device_id: None,
                device_name: None,
                version: None,
                error: Some("响应不是合法 JSON".to_string()),
            });
        }
    };
    let id = v
        .get("device_id")
        .and_then(|x| x.as_str())
        .map(String::from);
    let name = v
        .get("device_name")
        .and_then(|x| x.as_str())
        .map(String::from);
    let ver = v.get("version").and_then(|x| x.as_str()).map(String::from);
    if id.is_none() || name.is_none() || ver.is_none() {
        return Ok(ProbeResult {
            ok: false,
            device_id: id,
            device_name: name,
            version: ver,
            error: Some("响应缺少 device_id/device_name/version".to_string()),
        });
    }
    Ok(ProbeResult {
        ok: true,
        device_id: id,
        device_name: name,
        version: ver,
        error: None,
    })
}

/// 扫描本机已配对 + 局域网内可达的对端，询问其服务端配置。
/// 返回按 (server_url, network_token) 分组的聚合结果；前端按 groups.len() 决定 UI：
/// - 0 个：提示「未找到任何已配对局域网设备的服务端配置」；
/// - 1 个：直接写入该配置；
/// - ≥2 个：让用户挑。
#[tauri::command]
pub async fn scan_lan_server_configs(
    state: State<'_, AppState>,
) -> Result<Vec<LanServerConfigSummary>, String> {
    Ok(state.hub.scan_lan_server_configs().await)
}

/// 应用「从局域网其他设备复制的服务端配置」。
///
/// 明文 Token **全程不经过渲染器**：前端只回传扫描时拿到的 `group_id`，这里从
/// Rust 侧缓存取出完整配置（server_url + token）后走 `apply_config` 同一套校验与
/// 副作用。返回面向用户的结果文案（已应用 / 未变化）。
#[tauri::command]
pub fn apply_lan_server_config(
    state: State<AppState>,
    app: AppHandle,
    group_id: String,
) -> Result<String, String> {
    let group = state
        .hub
        .take_lan_config(&group_id)
        .ok_or_else(|| "配置已过期或已被使用，请重新扫描".to_string())?;
    let mut cfg = state.config.lock().clone();
    let unchanged = cfg.server_url == group.server_url && cfg.network_token == group.network_token;
    cfg.server_url = group.server_url.clone();
    cfg.network_token = group.network_token.clone();
    apply_config(&state, &app, cfg)?;
    Ok(if unchanged {
        "服务端配置未变化".to_string()
    } else {
        "已从局域网其他设备获取服务端配置".to_string()
    })
}

/// 查询 mDNS 防火墙放行规则是否已存在（无需管理员权限，netsh show 空跑很快）。
#[cfg(windows)]
#[tauri::command]
pub fn firewall_rule_exists() -> bool {
    crate::firewall::rule_exists()
}

#[cfg(not(windows))]
#[tauri::command]
pub fn firewall_rule_exists() -> bool {
    true
}

/// 用户主动点击「防火墙修复」时调用：触发 UAC 提权执行一次 netsh 加规则。
/// 结果不直接返回（UAC 交互耗时不定），前端执行后轮询 firewall_rule_exists 确认。
#[cfg(windows)]
#[tauri::command]
pub async fn firewall_fix() -> Result<(), String> {
    // 同步子进程调用丢到阻塞线程池，避免卡住 async runtime
    tauri::async_runtime::spawn_blocking(crate::firewall::add_rule_elevated)
        .await
        .map_err(|e| format!("join error: {e}"))?;
    Ok(())
}

#[cfg(not(windows))]
#[tauri::command]
pub async fn firewall_fix() -> Result<(), String> {
    Ok(())
}
