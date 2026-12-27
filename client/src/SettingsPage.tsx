import { useEffect, useRef, useState, type KeyboardEvent, type FocusEvent } from 'react';
import {
  getConfig,
  setConfig,
  getWindowSize,
  pairManual,
  regeneratePairingCode,
  checkUpdate,
  downloadUpdate,
  checkUpdateGithub,
  downloadUpdateGithub,
  installUpdate,
  isInstalledBuild,
  getVersion,
  probeExtFileEp,
  scanLanServerConfigs,
  applyLanServerConfig,
  clearNetworkToken,
  revealNetworkToken,
  firewallRuleExists,
  firewallFix,
  openLogWindow,
  type AppConfig,
  type UpdateInfo,
  type ProbeResult,
  type LanServerConfigSummary,
} from './api/tauri';
import { open } from '@tauri-apps/plugin-dialog';
import { listen } from '@tauri-apps/api/event';
import { applyTheme } from './theme';

// 校验文本是否为合法 IPv4 地址（四段、每段 0-255、仅数字与点）
function isIpv4(s: string): boolean {
  const parts = s.split('.');
  if (parts.length !== 4) return false;
  return parts.every((o) => /^\d{1,3}$/.test(o) && Number(o) <= 255);
}

/**
 * 校验主机名：IPv4 或主机名/域名。
 *
 * RFC 1123 字符集：标签由字母/数字/连字符组成，不以连字符开头或结尾，
 * 单个标签长度 1-63，整体 ≤253。**允许单标签**（如 `localhost`、内网短主机名），
 * 早期要求「至少两段」会把 `localhost:20071` 这类合法写法挡在外面。
 */
function isHostName(s: string): boolean {
  if (isIpv4(s)) return true;
  if (!s || s.length > 253) return false;
  const labels = s.split('.');
  return labels.every(
    (l) =>
      l.length >= 1 &&
      l.length <= 63 &&
      /^[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?$/.test(l)
  );
}

/** 校验 `主机[:端口]`：主机可以是 IPv4 或域名；端口 1..=65535，可省 */
function isHostWithPort(s: string): boolean {
  const m = /^([^:]+)(?::(\d+))?$/.exec(s);
  if (!m) return false;
  if (!isHostName(m[1])) return false;
  if (m[2] !== undefined) {
    const p = Number(m[2]);
    if (!Number.isInteger(p) || p < 1 || p > 65535) return false;
  }
  return true;
}

/**
 * 校验「对外文件地址」：`[http(s)://]主机[:端口]`。
 *
 * 地址按输入原样使用：不补端口，无 scheme 时按 http:// 处理。带 `https://` 表示对端前面
 * 挂了 TLS 反向代理（443 终结后转给 20071）。返回 null 表示合法，否则返回错误文案。
 */
function validateExtEp(s: string): string | null {
  let rest = s;
  const m = /^([a-zA-Z][a-zA-Z0-9+.-]*):\/\//.exec(s);
  if (m) {
    const scheme = m[1].toLowerCase();
    if (scheme !== 'http' && scheme !== 'https') {
      return '只支持 http:// 或 https:// 前缀';
    }
    rest = s.slice(m[0].length);
  }
  if (!isHostWithPort(rest)) {
    return '请输入合法 主机[:端口]（IPv4 或域名），端口 1-65535 可省；HTTPS 反代可写 https://域名';
  }
  return null;
}

/**
 * 拆分服务端地址：把完整 `ws(s)://host:port/ws` 拆成「协议 + 主机:端口」两部分。
 * 兼容用户直接粘贴完整 URL 或省略协议/路径的写法。
 */
function parseServerUrl(url: string): { scheme: 'ws' | 'wss'; host: string } {
  const s = (url ?? '').trim();
  let scheme: 'ws' | 'wss' = 'ws';
  let rest = s;
  const m = /^([a-zA-Z][a-zA-Z0-9+.-]*):\/\//.exec(s);
  if (m) {
    if (m[1].toLowerCase() === 'wss') scheme = 'wss';
    rest = s.slice(m[0].length);
  }
  const slash = rest.indexOf('/'); // 去掉路径（含固定的 /ws）
  if (slash >= 0) rest = rest.slice(0, slash);
  return { scheme, host: rest };
}

/** 拼装服务端地址：协议下拉 + 主机:端口 输入框 + 固定 /ws 路径。主机为空则不设置。 */
function buildServerUrl(scheme: 'ws' | 'wss', host: string): string {
  const cleaned = parseServerUrl(host).host;
  return cleaned ? `${scheme}://${cleaned}/ws` : '';
}

/**
 * 设置窗口页面。
 *
 * 复用 `AppConfig` 单一配置结构；后续新增配置项只需：
 *   1) 在 Rust 端 `AppConfig` 增加字段 + 默认值
 *   2) 在下方表单增加一个对应的 row
 * 窗口创建、hash 路由、命令通道均无需改动——天然多端统一、可扩展。
 */
export default function SettingsPage({ onBack }: { onBack: () => void }) {
  const [cfg, setCfg] = useState<AppConfig | null>(null);
  // 以「弹出式 toast」替代底部静态文字，确保保存结果等反馈一定可见（底部 msg 容易看不到）。
  const [toast, setToast] = useState<{ text: string; type: 'ok' | 'err' } | null>(null);
  const toastTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const setMsg = (text: string, forceType?: 'ok' | 'err') => {
    const type: 'ok' | 'err' =
      forceType ?? (/失败|错误|无效|不正确|未授权/.test(text) ? 'err' : 'ok');
    if (toastTimer.current) clearTimeout(toastTimer.current);
    setToast({ text, type });
    toastTimer.current = setTimeout(() => setToast(null), 1800);
  };
  const [thresholdWarn, setThresholdWarn] = useState('');
  // 「默认窗口宽高」直接读 config（启动时若未设置已由 Rust 端写入当前窗口尺寸作为默认值），
  // 不再在打开设置时动态获取，故拖动改变窗口大小不会影响显示值；仅手动输入或点「获取实时宽高」才改。
  // 服务端地址拆分为：ws/wss 协议下拉 + 主机:端口 输入框（/ws 路径固定，不显示、不可编辑）
  const [srvScheme, setSrvScheme] = useState<'ws' | 'wss'>('ws');
  const [srvHost, setSrvHost] = useState('');
  // 手动连接地址（mDNS 被防火墙拦截时的兜底直连）
  const [maLabel, setMaLabel] = useState('');
  const [maAddr, setMaAddr] = useState('');
  const [maPort, setMaPort] = useState('');
  // 对外文件地址弹窗：探测通过才允许保存
  const [extEpModal, setExtEpModal] = useState<{
    open: boolean;
    value: string;
    probing: boolean;
    probe: ProbeResult | null;
  }>({ open: false, value: '', probing: false, probe: null });
  // 「从局域网其他已配对设备获取服务端配置」：扫描中、结果、选择弹窗
  const [lanScanBusy, setLanScanBusy] = useState(false);
  const [lanPickModal, setLanPickModal] = useState<{
    open: boolean;
    groups: LanServerConfigSummary[];
  }>({ open: false, groups: [] });
  // Network Token 显隐：默认隐藏（星号）
  const [showToken, setShowToken] = useState(false);
  // 「显示」时向后端要真值（默认不回显），拿到后缓存；编辑或清空即失效
  const [revealedToken, setRevealedToken] = useState<string | null>(null);
  // 防火墙修复：规则是否已放行 / 修复中
  const [fwOk, setFwOk] = useState<boolean | null>(null);
  const [fwBusy, setFwBusy] = useState(false);
  // 手动地址配对时输入的对方配对码（按当前正在配对的那条地址记录）
  const [manualPairing, setManualPairing] = useState<{ addr: string; port: number } | null>(null);
  const [manualPairCode, setManualPairCode] = useState('');
  // 记录已落盘的快照，用于判断「值是否真的变化」，避免受控组件重渲染导致的误判。
  const persistedRef = useRef<AppConfig | null>(null);
  /** Token 占位符：Rust 侧 get_config 用它替代真实 Token（真实值不进渲染器）。
   *  显示上要当作「已设置」而非真实内容；保存时原样回传即表示「保持现值」。 */
  const TOKEN_SENTINEL = '__clipsync_token_unchanged__';
  const tokenIsSet = cfg?.network_token === TOKEN_SENTINEL;
  // 客户端自更新（基址取自 server_url 配置，无签名自托管）
  const [upd, setUpd] = useState<UpdateInfo | null>(null);
  const [updBusy, setUpdBusy] = useState<'check' | 'download' | null>(null);
  const [updMsg, setUpdMsg] = useState('');
  // GitHub 直连更新：**另一条独立链路**，自成一套状态，不与上面那条纠缠。
  // 用途：客户端所在网络连不上配置的服务端时仍可更新（服务端地址取自 GitHub 仓库本身）。
  const [ghUpd, setGhUpd] = useState<UpdateInfo | null>(null);
  const [ghBusy, setGhBusy] = useState<'check' | 'download' | null>(null);
  const [ghMsg, setGhMsg] = useState('');
  // 两条链路共用后端同一条 emit("update-progress")，用它把进度消息路由到正确的提示位
  const ghDownloadingRef = useRef(false);
  // 免安装版不支持更新，启动时一次性探测，整段更新 UI 直接不渲染
  const [installedBuild, setInstalledBuild] = useState<boolean | null>(null);
  // 当前客户端版本号（来自 Cargo.toml / tauri.conf.json 的 package version）
  const [appVersion, setAppVersion] = useState<string>('');

  useEffect(() => {
    getConfig()
      .then((c) => {
        setCfg(c);
        persistedRef.current = c;
        const p = parseServerUrl(c.server_url ?? '');
        setSrvScheme(p.scheme);
        setSrvHost(p.host);
        applyTheme(c.theme);
      })
      .catch((e) => setMsg('加载配置失败: ' + String(e)));
    // 不再于打开设置时动态获取窗口尺寸：默认值已在启动时由 Rust 端写入 config。
    isInstalledBuild()
      .then(setInstalledBuild)
      .catch(() => setInstalledBuild(false));
    // 取一次客户端版本号，用于「更新」section 显示当前版本（便于与远端版本比对）
    getVersion().then(setAppVersion).catch(() => setAppVersion(''));
    // 防火墙放行状态（仅 Windows 有意义；null = 查询失败按未放行处理）
    firewallRuleExists()
      .then(setFwOk)
      .catch(() => setFwOk(false));
  }, []);

  // 「防火墙修复」：UAC 提权跑一次 netsh，完成后轮询确认规则是否真的加上
  const doFirewallFix = async () => {
    setFwBusy(true);
    try {
      await firewallFix();
      // UAC 交互 + netsh 执行需要时间，稍候再查
      await new Promise((r) => setTimeout(r, 1500));
      const ok = await firewallRuleExists().catch(() => false);
      setFwOk(ok);
      setMsg(ok ? '防火墙规则已添加，局域网发现应恢复正常' : '规则未生效——可能在 UAC 弹窗点了「否」，或权限不足');
    } catch (e) {
      setMsg('修复失败: ' + String(e));
    } finally {
      setFwBusy(false);
    }
  };

  // 「检查更新」：调 Rust 自写更新器；null=已是最新/未发布
  const doCheckUpdate = async () => {
    setUpdBusy('check');
    setUpdMsg('');
    try {
      const r = await checkUpdate();
      if (!r) {
        setUpd(null);
        setUpdMsg('已是最新');
      } else {
        setUpd(r);
        setUpdMsg('');
      }
    } catch (e) {
      setUpd(null);
      setUpdMsg('检查失败: ' + String(e));
    } finally {
      setUpdBusy(null);
    }
  };

  // 自更新下载进度：Rust 侧 emit "update-progress"。
  // 此前下载阶段界面只有一句静态提示，用户会以为点了没反应，这里实时显示百分比。
  useEffect(() => {
    const un = listen<{
      phase: string;
      downloaded: number;
      total: number;
      percent: number | null;
      message?: string;
    }>('update-progress', (e) => {
      const p = e.payload;
      // 两条链路共用后端同一个事件，按「当前在下载哪一路」分流到各自的提示位
      const setter = ghDownloadingRef.current ? setGhMsg : setUpdMsg;
      if (p.message) setter(p.message);
      else if (p.percent !== null) setter(`正在下载更新… ${p.percent}%`);
      else setter(`正在下载更新… ${(p.downloaded / 1048576).toFixed(1)} MB`);
    });
    return () => {
      un.then((u) => u());
    };
  }, []);

  // 「下载并安装」：下载 + sha256 校验 + 拉起安装包（Windows 上随后自动退出旧进程）
  const doInstall = async () => {
    if (!upd) return;
    ghDownloadingRef.current = false;
    setUpdBusy('download');
    setUpdMsg('');
    try {
      const p = await downloadUpdate(upd.url, upd.sha256);
      setUpdMsg('校验通过，正在启动安装…');
      await installUpdate(p);
    } catch (e) {
      setUpdMsg('安装失败: ' + String(e));
    } finally {
      setUpdBusy(null);
    }
  };

  // GitHub 直连：检查。与上面那条链路共用 `install_update`，安装闸门完全一致。
  const doCheckGithub = async () => {
    setGhBusy('check');
    setGhMsg('');
    try {
      const r = await checkUpdateGithub();
      if (!r) {
        setGhUpd(null);
        setGhMsg('已是最新');
      } else {
        setGhUpd(r);
        setGhMsg('');
      }
    } catch (e) {
      setGhUpd(null);
      setGhMsg('检查失败: ' + String(e));
    } finally {
      setGhBusy(null);
    }
  };

  const doInstallGithub = async () => {
    if (!ghUpd) return;
    ghDownloadingRef.current = true;
    setGhBusy('download');
    setGhMsg('');
    try {
      const p = await downloadUpdateGithub(ghUpd.url, ghUpd.sha256);
      setGhMsg('校验通过，正在启动安装…');
      await installUpdate(p);
    } catch (e) {
      setGhMsg('安装失败: ' + String(e));
    } finally {
      setGhBusy(null);
    }
  };

  const update = <K extends keyof AppConfig>(key: K, value: AppConfig[K]) => {
    setCfg((c) => (c ? { ...c, [key]: value } : c));
  };

  // 配置未加载完成时先渲染占位，避免下方函数内 cfg 被判为可能为 null
  if (!cfg) return <div className="settings"><p>加载中…</p></div>;

  // 直接持久化：把增量 patch 写回后端并弹提示，无需统一的保存按钮。
  const persist = async (patch: Partial<AppConfig>, okMsg = '已保存') => {
    if (!cfg) return;
    const next: AppConfig = { ...cfg, ...patch };
    setCfg(next);
    persistedRef.current = next;
    try {
      await setConfig(next);
      if ('theme' in patch && patch.theme) applyTheme(patch.theme);
      setMsg(okMsg);
    } catch (e) {
      setMsg('保存失败: ' + String(e));
    }
  };

  // 「获取实时宽高」：取当前主窗口实际尺寸，回填并立即保存；不影响手动输入宽高的独立保存。
  const handleGetRealtimeSize = async () => {
    try {
      const s = await getWindowSize();
      update('window_width', s.width);
      update('window_height', s.height);
      await persist({ window_width: s.width, window_height: s.height }, '已获取并保存当前窗口宽高');
    } catch (e) {
      setMsg('获取窗口尺寸失败: ' + String(e), 'err');
    }
  };

  // 宽/高输入框落盘：仅当值真正发生变化才写盘。特别地，配置本为「未设置」且本次值恰好等于
  // 「当前窗口实时尺寸」(仅作为显示回退) 时，视为未改动，不写盘，避免把「未设置」误存成「已设置」。
  const commitSize = (key: 'window_width' | 'window_height', raw: string) => {
    const trimmed = raw.trim();
    const n = Math.round(Number(trimmed));
    const v: number | null = trimmed === '' || !Number.isFinite(n) ? null : Math.max(0, n);
    const cur = persistedRef.current
      ? (persistedRef.current[key] as number | null | undefined)
      : undefined;
    if (v === cur) return;
    persist({ [key]: v } as Partial<AppConfig>);
  };

  // 文本框：回车或失焦即保存（带类型转换，且值未变时不写盘）。
  const textSave = (
    key: keyof AppConfig,
    parse: (s: string) => AppConfig[keyof AppConfig] = (s) => s,
  ) => {
    const commit = (raw: string) => {
      const v = parse(raw);
      const cur = persistedRef.current ? persistedRef.current[key] : undefined;
      if (v === cur) return; // 无变化不写盘
      persist({ [key]: v } as Partial<AppConfig>);
    };
    return {
      onKeyDown: (e: KeyboardEvent<HTMLInputElement>) => {
        if (e.key === 'Enter') {
          commit((e.target as HTMLInputElement).value);
          (e.target as HTMLInputElement).blur(); // 保存后让输入框失焦
        }
      },
      onBlur: (e: FocusEvent<HTMLInputElement>) => {
        commit((e.target as HTMLInputElement).value);
      },
    };
  };

  // 对外文件地址：必须经过连通性探测才允许保存。空字符串「不设置」是合法状态。
  // 流程：打开弹窗 → 输入 → 点「测试并保存」→ 调 probe_ext_file_ep → 通过则落盘并关闭；
  // 探测失败不写盘，toast 显示原因。探测可能耗时（最多 5s），按钮显示 loading。
  const openExtEpModal = () => {
    setExtEpModal({
      open: true,
      value: cfg.ext_file_ep ?? '',
      probing: false,
      probe: null,
    });
  };
  const cancelExtEpModal = () => {
    if (extEpModal.probing) return;
    setExtEpModal({ open: false, value: '', probing: false, probe: null });
  };
  const probeAndSaveExtEp = async () => {
    const v = extEpModal.value.trim();
    const epErr = validateExtEp(v);
    if (epErr) {
      setExtEpModal((s) => ({
        ...s,
        probe: {
          ok: false,
          device_id: null,
          device_name: null,
          version: null,
          error: epErr,
        },
      }));
      return;
    }
    setExtEpModal((s) => ({ ...s, probing: true, probe: null }));
    try {
      const r = await probeExtFileEp(v);
      setExtEpModal((s) => ({ ...s, probing: false, probe: r }));
      if (r.ok) {
        const cur = persistedRef.current?.ext_file_ep ?? '';
        if (v !== cur) {
          await persist({ ext_file_ep: v }, '已保存对外文件地址');
        } else {
          setMsg('对外文件地址未变化');
        }
        setExtEpModal({ open: false, value: '', probing: false, probe: null });
      }
    } catch (e) {
      setExtEpModal((s) => ({
        ...s,
        probing: false,
        probe: {
          ok: false,
          device_id: null,
          device_name: null,
          version: null,
          error: String(e),
        },
      }));
    }
  };
  const clearExtEp = async () => {
    const cur = persistedRef.current?.ext_file_ep ?? '';
    if (cur === '') {
      setMsg('对外文件地址已为空');
      return;
    }
    await persist({ ext_file_ep: '' }, '已清空对外文件地址');
  };

  /// 从局域网其他已配对设备获取服务端配置：扫描 → 弹窗列出所有候选设备。
  /// 不管扫到几组，一律弹窗由用户挑一台设备确认后再写入本机；0 个 toast 提示。
  const lanScanAndApply = async () => {
    if (lanScanBusy) return;
    setLanScanBusy(true);
    try {
      const groups = await scanLanServerConfigs();
      if (groups.length === 0) {
        setMsg('未在已配对局域网设备中找到可用的服务端配置');
        return;
      }
      // 一律弹选择窗：用户挑一台设备确认后再写入（不自动直写）
      setLanPickModal({ open: true, groups });
    } catch (e) {
      setMsg('扫描失败: ' + String(e), 'err');
    } finally {
      setLanScanBusy(false);
    }
  };
  const cancelLanPick = () => setLanPickModal({ open: false, groups: [] });
  /// 应用选中的服务端配置。
  ///
  /// 只把 `group_id` 回传后端：明文 Token 由 Rust 侧缓存持有并直接写入配置，
  /// **全程不经过渲染器**（早先前端拿完整 Token 再提交，渲染器一旦被注入即可读走
  /// 对端设备的中继密钥）。应用后重新读回配置，同步界面上的 scheme/host 状态。
  const applyLanGroup = async (g: LanServerConfigSummary) => {
    setLanPickModal({ open: false, groups: [] });
    try {
      const result = await applyLanServerConfig(g.group_id);
      const c = await getConfig();
      setCfg(c);
      persistedRef.current = c;
      const parsed = parseServerUrl(c.server_url ?? '');
      setSrvScheme(parsed.scheme);
      setSrvHost(parsed.host);
      setMsg(result || '已从局域网其他设备获取服务端配置');
    } catch (e) {
      setMsg('应用失败: ' + String(e), 'err');
    }
  };
  // 把 server_url 的 host 部分（去掉 /ws）抽出来用于弹窗里展示
  const serverUrlHost = (url: string): string => {
    const m = /^([a-zA-Z][a-zA-Z0-9+.-]*:\/\/)?([^/]+)/.exec(url.trim());
    return m ? m[2] : url;
  };

  /// Token 输入框提交：**留空 = 不改动**。
  ///
  /// 真实 Token 在 Rust 侧（前端只有哨兵），所以输入框平时显示为空——若把空串当
  /// 「清空」提交，一次失焦就会删掉密钥链条目、跨 LAN 直接断连（2026-09-16 实际
  /// 发生过，且服务端只存 hash 无法找回）。清空必须点「清空」按钮走显式命令。
  const commitNetworkToken = async (raw: string) => {
    const v = raw.trim();
    if (!v) return; // 留空 = 不改动
    // 判重必须对「上次持久化的值」（persistedRef），不能对 cfg：
    // onChange 已把输入同步进 cfg，二者恒等会导致永远不提交（2026-09-16 二进宫：
    // 用户连填几遍 Token 都没保存、跨 LAN 一直未连接）。
    const persisted = persistedRef.current?.network_token ?? '';
    if (persisted !== TOKEN_SENTINEL && v === persisted) return; // 无变化不写盘
    await persist({ network_token: v });
    // persist 成功后 cfg 里残留明文：立即从后端刷新，让状态回到哨兵、输入框清空，
    // 真实 Token 不在前端状态/界面上停留。
    try {
      const c = await getConfig();
      setCfg(c);
      persistedRef.current = c;
    } catch {
      /* 刷新失败不影响保存结果 */
    }
  };

  /// 清空 Token：走显式命令（后端标记为「用户主动清空」并删除密钥链条目）
  const handleClearNetworkToken = async () => {
    try {
      await clearNetworkToken();
      const c = await getConfig();
      setCfg(c);
      persistedRef.current = c;
      setMsg('已清空网络 Token（跨 LAN 同步已断开，需重新填入）', 'err');
    } catch (e) {
      setMsg('清空失败: ' + String(e), 'err');
    }
  };

  // 服务端地址：失焦即把「协议 + 主机:端口」拼回完整 ws(s)://host:port/ws 落盘
  const commitServerUrl = () => {
    const next = buildServerUrl(srvScheme, srvHost);
    if ((cfg.server_url ?? '') === next) return; // 无变化不写盘
    persist({ server_url: next });
  };

  const pickSyncDir = async () => {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === 'string') {
      // 必须 persist：update() 只改本地 state，选完目录不写盘 = 设置直接丢失
      persist({ sync_dir: selected }, '已保存同步目录');
    }
  };

  const addManual = () => {
    if (!cfg) return;
    const addr = maAddr.trim();
    const port = Number(maPort);
    if (!addr || !Number.isFinite(port) || port <= 0 || port > 65535) {
      setMsg('请填写有效的地址和端口（端口范围 1–65535）');
      return;
    }
    const label = maLabel.trim() || `${addr}:${port}`;
    const list = cfg.manual_addresses ? [...cfg.manual_addresses] : [];
    if (list.some((m) => m.label === label)) {
      setMsg('该标签的手动地址已存在');
      return;
    }
    list.push({ label, addr, port });
    update('manual_addresses', list);
    setMaLabel('');
    setMaAddr('');
    setMaPort('');
    persist({ manual_addresses: list }, '已添加（已保存，配对设备将自动尝试直连）');
  };

  const removeManual = (i: number) => {
    if (!cfg) return;
    const list = (cfg.manual_addresses ?? []).filter((_, idx) => idx !== i);
    update('manual_addresses', list);
    persist({ manual_addresses: list }, '已删除该手动地址（已保存）');
  };

  // 通过手动地址配对时，输入「对方界面显示的配对码」作为 SPAKE2 口令发起首配对。
  // 两端配对码各自独立、无需预先相同。
  const startManualPair = async (addr: string, port: number) => {
    const code = manualPairCode.trim();
    if (!code) {
      setMsg('请先输入对方界面显示的配对码');
      return;
    }
    try {
      await pairManual(addr, port, code);
      setMsg(`正在与「${addr}:${port}」配对…（请输入对方界面显示的配对码）`);
      setManualPairing(null);
      setManualPairCode('');
    } catch (e) {
      setMsg('配对发起失败: ' + String(e));
    }
  };

  // 重新生成「配对码」：新码即刻生效，已配对设备不受影响（它们走 link secret 重连）。
  const refreshPairingCode = async () => {
    try {
      const code = await regeneratePairingCode();
      update('pairing_code', code);
      setMsg('已刷新配对码（已配对设备不受影响）');
    } catch (e) {
      setMsg('刷新失败: ' + String(e));
    }
  };

  return (
    <div className="settings">
      <div className="settings-header">
        <div className="settings-header-inner">
          <div style={{ display: 'flex', alignItems: 'center', gap: '0.75rem' }}>
            <button className="btn btn-ghost btn-sm" onClick={onBack}>
              返回
            </button>
            <h1>设置</h1>
          </div>
        </div>
      </div>

      <div className="settings-body">

      <div className="section">设备</div>
      <div className="row">
        <label>设备名称</label>
        <input
          type="text"
          value={cfg.device_name}
          onChange={(e) => update('device_name', e.target.value)}
          {...textSave('device_name')}
        />
      </div>
      <div className="row">
        <label>设备 ID（机器唯一标识，自动生成，勿改）</label>
        <span
          style={{
            fontFamily: 'monospace',
            fontSize: '0.8rem',
            color: '#94a3b8',
            userSelect: 'text',
            cursor: 'text',
            wordBreak: 'break-all',
            maxWidth: '260px',
            textAlign: 'right',
          }}
          title="取自本机机器码；取不到机器码的设备为 000000 开头的生成值"
        >
          {cfg.device_id || '—'}
        </span>
      </div>

      <div className="section">网络</div>
      <div className="row">
        <label>监听端口（默认 20071，可改）</label>
        <input
          type="number"
          value={cfg.listen_port}
          onChange={(e) => update('listen_port', Number(e.target.value))}
          {...textSave('listen_port', (s) => Number(s))}
        />
      </div>
      <div className="row">
        <label>启用局域网发现 (mDNS)</label>
        <div style={{ display: 'flex', alignItems: 'center', gap: '0.6rem', flex: '0 0 auto' }}>
          <input
            type="checkbox"
            checked={cfg.enable_mdns}
            onChange={(e) => persist({ enable_mdns: e.target.checked })}
          />
          {/* 防火墙兜底入口（LocalSend 同款）：仅为未放行时的一个小灰字链接，
              不做醒目提示——单子网内发现通常本就能用，放行只是边界场景加固 */}
          {fwOk === false && (
            <button
              type="button"
              onClick={doFirewallFix}
              disabled={fwBusy}
              style={{
                border: 'none',
                background: 'transparent',
                padding: 0,
                cursor: fwBusy ? 'default' : 'pointer',
                fontSize: '0.78rem',
                color: '#94a3b8',
                textDecoration: 'underline',
              }}
            >
              {fwBusy ? '修复中…' : '防火墙修复'}
            </button>
          )}
        </div>
      </div>

      <div className="section">启动</div>
      <div className="row">
        <label>开机自启</label>
        <input
          type="checkbox"
          checked={cfg.auto_start}
          onChange={(e) => persist({ auto_start: e.target.checked })}
        />
      </div>
      <div className="row">
        <label>启动后是否打开主窗口</label>
        <input
          type="checkbox"
          checked={cfg.show_main_window_on_launch ?? true}
          onChange={(e) => persist({ show_main_window_on_launch: e.target.checked })}
        />
      </div>

      <div className="row">
        <label>配对码</label>
        <div style={{ display: 'flex', gap: '0.5rem', flex: '0 0 auto' }}>
          {/* 只读展示：配对码是 12 位 base32（60 bit）机器生成值，手改既无正当用途、
              又会被后端按「格式非法即换新码」处理，导致界面显示与落盘值不一致。
              要换码点「刷新」（已配对设备走 link secret，不受影响）。 */}
          <input
            type="text"
            readOnly
            title="本机配对码：新设备首次配对时需要输入它。点击「刷新」可重新生成。"
            style={{ width: '160px', background: 'var(--readonly-bg, transparent)' }}
            value={cfg.pairing_code}
          />
          <button className="btn btn-sm btn-ghost" onClick={refreshPairingCode}>
            刷新
          </button>
        </div>
      </div>

      <div className="section">同步内容</div>
      <div className="row">
        <label>同步文本</label>
        <input type="checkbox" checked={cfg.sync_text} onChange={(e) => persist({ sync_text: e.target.checked })} />
      </div>
      <div className="row">
        <label>同步图片</label>
        <input type="checkbox" checked={cfg.sync_image} onChange={(e) => persist({ sync_image: e.target.checked })} />
      </div>
      <div className="row">
        <label>同步文件</label>
        <input type="checkbox" checked={cfg.sync_file} onChange={(e) => persist({ sync_file: e.target.checked })} />
      </div>
      <div className="row">
        <label>同步主选区 (Linux)</label>
        <input
          type="checkbox"
          checked={cfg.sync_primary_selection}
          onChange={(e) => persist({ sync_primary_selection: e.target.checked })}
        />
      </div>
      <div className="row">
        <label>最大图片大小 (MB)</label>
        <input
          type="number"
          value={cfg.max_image_size_mb}
          onChange={(e) => update('max_image_size_mb', Number(e.target.value))}
          {...textSave('max_image_size_mb', (s) => Number(s))}
        />
      </div>
      <div className="row">
        <label>最大文件大小 (MB)</label>
        <input
          type="number"
          value={cfg.max_file_size_mb}
          onChange={(e) => update('max_file_size_mb', Number(e.target.value))}
          {...textSave('max_file_size_mb', (s) => Number(s))}
        />
      </div>

      <div className="section">文件同步</div>
      <div className="row">
        <label>文件同步目录（留空则用系统下载目录）</label>
        <div style={{ display: 'flex', gap: '0.5rem', flex: '0 0 auto' }}>
          <input
            type="text"
            style={{ width: '180px' }}
            placeholder="例如 D:/ClipSync"
            value={cfg.sync_dir ?? ''}
            onChange={(e) => update('sync_dir', e.target.value)}
            {...textSave('sync_dir', (s) => s)}
          />
          <button className="btn btn-sm btn-ghost" onClick={pickSyncDir}>
            浏览
          </button>
        </div>
      </div>
      <div className="row">
        <label>自动拉取（关闭后需手动点「拉取」）</label>
        <input
          type="checkbox"
          checked={cfg.auto_pull_enabled ?? false}
          onChange={(e) => persist({ auto_pull_enabled: e.target.checked })}
        />
      </div>
      <div className="row">
        <label>自动拉取阈值 (MB，默认 1；超过 10 将提醒)</label>
        <input
          type="number"
          min={0}
          value={cfg.auto_pull_threshold_mb ?? 1}
          onChange={(e) => {
            const raw = e.target.value.trim();
            const v = Math.round(Number(raw));
            if (!Number.isFinite(v) || v < 0) return;
            update('auto_pull_threshold_mb', v as number);
            if (v > 10) {
              setThresholdWarn(
                '阈值超过 10MB：小文件将自动拉取到本机，可能占用较多带宽与磁盘空间（仍可保存）。',
              );
            } else {
              setThresholdWarn('');
            }
          }}
          {...textSave('auto_pull_threshold_mb', (s) => {
            const v = Math.round(Number(s));
            return Number.isFinite(v) && v >= 0 ? v : 1;
          })}
        />
      </div>
      {thresholdWarn && (
        <p className="hint" style={{ color: '#d97706' }}>
          {thresholdWarn}
        </p>
      )}
      <div className="row">
        <label>文件夹文件数上限（0 不限制，默认 100）</label>
        <input
          type="number"
          min={0}
          value={cfg.max_folder_files ?? 100}
          onChange={(e) => {
            const raw = e.target.value.trim();
            const v = Math.round(Number(raw));
            if (!Number.isFinite(v) || v < 0) return;
            update('max_folder_files', v as number);
          }}
          {...textSave('max_folder_files', (s) => {
            const v = Math.round(Number(s));
            return Number.isFinite(v) && v >= 0 ? v : 0;
          })}
        />
      </div>
      <div className="row">
        <label>跳过 0 字节文件（默认开，复制空文件时不推送）</label>
        <input
          type="checkbox"
          checked={cfg.skip_empty_files ?? true}
          onChange={(e) => persist({ skip_empty_files: e.target.checked })}
        />
      </div>

      <div className="section">手动连接地址（mDNS 被拦截时的兜底直连）</div>
      {cfg.manual_addresses && cfg.manual_addresses.length > 0 && (
        <ul className="peer-list">
          {cfg.manual_addresses.map((m, i) => (
            <li
              key={m.label}
              className="peer-item"
              style={{ flexDirection: 'column', alignItems: 'stretch' }}
            >
              <div style={{ display: 'flex', alignItems: 'center', gap: '0.5rem' }}>
                <span className="peer-name">{m.label}</span>
                <span className="peer-addr">
                  {m.addr}:{m.port}
                </span>
                <button
                  className="btn btn-sm"
                  onClick={() => {
                    setManualPairing({ addr: m.addr, port: m.port });
                    setManualPairCode('');
                  }}
                >
                  配对
                </button>
                <button className="btn btn-sm btn-ghost" onClick={() => removeManual(i)}>
                  删除
                </button>
              </div>
              {manualPairing && manualPairing.addr === m.addr && manualPairing.port === m.port && (
                <div style={{ display: 'flex', gap: '0.5rem', marginTop: '0.4rem' }}>
                  <input
                    type="text"
                    style={{ flex: 1 }}
                    autoFocus
                    placeholder="输入对方显示的配对码"
                    value={manualPairCode}
                    onChange={(e) => setManualPairCode(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') startManualPair(m.addr, m.port);
                    }}
                  />
                  <button className="btn btn-sm" onClick={() => startManualPair(m.addr, m.port)}>
                    确认
                  </button>
                  <button
                    className="btn btn-sm btn-ghost"
                    onClick={() => {
                      setManualPairing(null);
                      setManualPairCode('');
                    }}
                  >
                    取消
                  </button>
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
      <div className="row" style={{ gap: '0.5rem' }}>
        <input type="text" style={{ flex: '0 0 120px' }} placeholder="标签（可选）" value={maLabel} onChange={(e) => setMaLabel(e.target.value)} />
        <input type="text" style={{ flex: '1 1 auto' }} placeholder="地址 / IP" value={maAddr} onChange={(e) => setMaAddr(e.target.value)} />
        <input
          type="number"
          style={{ flex: '0 0 70px' }}
          placeholder="端口"
          value={maPort}
          onChange={(e) => setMaPort(e.target.value)}
        />
        <button className="btn btn-sm" onClick={addManual}>
          添加
        </button>
      </div>
      <p className="hint">
        已配对设备只要曾经连上过，本端就会记住对方地址并在断线后自动重连；此处再填对方地址，
        可在防火墙拦截局域网发现（mDNS）时兜底直连。
      </p>

      <div className="section" style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: '1rem' }}>
        <span>跨局域网中转（服务端）</span>
        <button
          className="btn btn-sm"
          onClick={lanScanAndApply}
          disabled={lanScanBusy}
          style={{ marginTop: 0 }}
        >
          {lanScanBusy ? '扫描中…' : '复制局域网设备配置'}
        </button>
      </div>
      <div className="row">
        <label>服务端地址</label>
        <div style={{ display: 'flex', alignItems: 'center', gap: '0.4rem', flex: '0 0 auto' }}>
          <select
            style={{ width: 'auto', padding: '0.35rem 0.4rem' }}
            value={srvScheme}
            onChange={(e) => {
              // 切换 ws/wss 立即生效：拼回完整地址落盘并触发重连
              const sc = e.target.value as 'ws' | 'wss';
              setSrvScheme(sc);
              const next = buildServerUrl(sc, srvHost);
              if ((cfg.server_url ?? '') !== next) persist({ server_url: next });
            }}
          >
            <option value="ws">ws://</option>
            <option value="wss">wss://</option>
          </select>
          <input
            type="text"
            style={{ width: '200px' }}
            placeholder="例如 clipsync.example.com:20070"
            value={srvHost}
            onChange={(e) => setSrvHost(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') (e.target as HTMLInputElement).blur();
            }}
            onBlur={() => commitServerUrl()}
          />
          <span className="ext-ep-port">/ws</span>
        </div>
      </div>
      <div className="row">
        <label>Network Token（共享密钥）</label>
        {/* Token 输入框：加宽；显隐按钮整体包裹在输入框内（右侧内嵌） */}
        <div
          style={{
            position: 'relative',
            width: '320px',
            display: 'inline-block',
          }}
        >
          <input
            type={showToken ? 'text' : 'password'}
            style={{ width: '100%', paddingRight: '2.6rem' }}
            placeholder={
              tokenIsSet
                ? '已设置（留空表示不改动，输入新值可覆盖）'
                : '服务端创建网络时返回的一次性 Token'
            }
            // 占位符不当内容显示：留空即「不改动」（真实 Token 由 Rust 侧保留）
            value={
              showToken && tokenIsSet
                ? (revealedToken ?? '')
                : tokenIsSet
                  ? ''
                  : (cfg.network_token ?? '')
            }
            onChange={(e) => update('network_token', e.target.value)}
            // 不用 textSave：它把「空串 ≠ 持久值」当变化提交，而这里空串恰恰是
            // 「不改动」的表示（真实 Token 在后端）。回车/失焦只提交非空的新值。
            onKeyDown={(e) => {
              if (e.key === 'Enter') (e.target as HTMLInputElement).blur();
            }}
            onBlur={(e) => commitNetworkToken((e.target as HTMLInputElement).value)}
          />
          <button
            type="button"
            aria-label={showToken ? '隐藏 Token' : '显示 Token'}
            title={showToken ? '隐藏 Token' : '显示 Token'}
            onClick={async () => {
              if (showToken) {
                setShowToken(false);
                return;
              }
              // 已设置但真值不回显：点「显示」时按需取一次
              if (tokenIsSet && revealedToken === null) {
                try {
                  setRevealedToken(await revealNetworkToken());
                } catch (e) {
                  setMsg('读取 Token 失败: ' + String(e));
                  return;
                }
              }
              setShowToken(true);
            }}
            style={{
              position: 'absolute',
              right: '0.45rem',
              top: '50%',
              transform: 'translateY(-50%)',
              border: 'none',
              background: 'transparent',
              cursor: 'pointer',
              padding: '0.15rem',
              lineHeight: 1,
              fontSize: '0.85rem',
              color: 'inherit',
              opacity: 0.6,
            }}
          >
            {showToken ? '🙈' : '👁'}
          </button>
        </div>
        {/* Token 真值不回传渲染器（见 Rust get_config 的占位符说明），
            因此「留空」只能表示「不改动」；要清空必须显式点这个按钮。 */}
        {tokenIsSet && (
          <button
            type="button"
            className="btn btn-sm btn-ghost"
            style={{ marginLeft: '0.5rem' }}
            onClick={handleClearNetworkToken}
            title="清除已保存的 Token（清空后跨 LAN 同步将断开，需重新填入）"
          >
            清空
          </button>
        )}
      </div>
      <div className="row">
        <label>对外文件地址</label>
        <div style={{ display: 'flex', alignItems: 'center', gap: '0.5rem', flex: '0 0 auto' }}>
          <input
            type="text"
            readOnly
            style={{ width: '220px', background: 'var(--readonly-bg, transparent)' }}
            placeholder="（未设置）"
            value={cfg.ext_file_ep ?? ''}
          />
          <button className="btn btn-sm" onClick={openExtEpModal}>
            设置…
          </button>
          <button
            className="btn btn-sm btn-ghost"
            onClick={clearExtEp}
            disabled={!cfg.ext_file_ep}
          >
            清空
          </button>
        </div>
      </div>
      <p className="hint">
        对外可达的文件地址 `IPv4[:port]`（端口可省，默认 {cfg.listen_port}）。
        点击「设置…」在弹窗中输入并测试连通性，探测通过后才会保存。
      </p>
      <div className="row">
        <label>局域网分组 (lanGroup，可选)</label>
        <input
          type="text"
          style={{ width: '160px' }}
          placeholder="留空按网段自动推断"
          value={cfg.lan_group ?? ''}
          onChange={(e) => update('lan_group', e.target.value)}
          {...textSave('lan_group')}
        />
      </div>
      <p className="hint">
        填入并失焦/回车即自动重连服务端（无需重启）：本机常连服务端，实现跨局域网文字/文件同步。
        设备需在服务端管理页被管理员「启用」后才参与同步。
      </p>

      <div className="section">缓存</div>
      <div className="row">
        <label>文件缓存有效期 (小时)</label>
        <input
          type="number"
          value={cfg.cache_ttl_hours}
          onChange={(e) => update('cache_ttl_hours', Number(e.target.value))}
          {...textSave('cache_ttl_hours', (s) => Number(s))}
        />
      </div>

      <div className="section">待拉取小窗</div>
      <div className="row">
        <label>未操作自动关闭 (秒)</label>
        <input
          type="number"
          min={0}
          value={Math.round((cfg.toast_auto_hide_ms ?? 15000) / 1000)}
          onChange={(e) =>
            update('toast_auto_hide_ms', Math.max(0, Number(e.target.value)) * 1000)
          }
          {...textSave('toast_auto_hide_ms', (s) => Math.max(0, Number(s)) * 1000)}
        />
      </div>
      <p className="hint">
        小窗弹出后，若在该时长内<b>未点击「拉取」</b>则自动关闭；一旦点击了拉取，就取消倒计时，
        改为<b>等拉取完成并写入本机剪贴板之后</b>才关闭（拉取中绝不会自动关闭）。
        填 0 表示从不自动关闭，需手动处理。
      </p>

      <div className="section">主窗口</div>
      <div className="row">
        <label style={{ display: 'inline-flex', alignItems: 'center' }}>
          默认窗口宽高
          <span
            onClick={handleGetRealtimeSize}
            style={{ color: '#3b82f6', cursor: 'pointer', marginLeft: '0.6rem', fontSize: '0.85em' }}
          >
            获取实时宽高
          </span>
        </label>
        <div style={{ display: 'flex', alignItems: 'center', gap: '0.4rem', flex: '0 0 auto' }}>
          <input
            type="number"
            min={1}
            style={{ width: '100px' }}
            placeholder="宽"
            value={cfg.window_width ?? ''}
            onChange={(e) => {
              const raw = e.target.value.trim();
              const n = Math.round(Number(raw));
              update('window_width', raw === '' || !Number.isFinite(n) ? null : Math.max(0, n));
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter') (e.target as HTMLInputElement).blur();
            }}
            onBlur={(e) => commitSize('window_width', e.target.value)}
          />
          <span>×</span>
          <input
            type="number"
            min={1}
            style={{ width: '100px' }}
            placeholder="高"
            value={cfg.window_height ?? ''}
            onChange={(e) => {
              const raw = e.target.value.trim();
              const n = Math.round(Number(raw));
              update('window_height', raw === '' || !Number.isFinite(n) ? null : Math.max(0, n));
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter') (e.target as HTMLInputElement).blur();
            }}
            onBlur={(e) => commitSize('window_height', e.target.value)}
          />
        </div>
      </div>
      <p className="hint">
        默认值已在启动时写入当前窗口尺寸；如需固定为特定值请填写宽与高（需<b>同时填写</b>）。点击「获取实时宽高」可填入并保存当前窗口实际尺寸。
      </p>

      <div className="section">外观</div>
      <div className="row">
        <label>主题</label>
        <select
          value={cfg.theme}
          onChange={(e) => persist({ theme: e.target.value as AppConfig['theme'] })}
        >
          <option value="System">跟随系统</option>
          <option value="Light">浅色</option>
          <option value="Dark">深色</option>
        </select>
      </div>

      <div className="section">诊断</div>
      <div className="row">
        <label>实时日志</label>
        <div style={{ display: 'flex', alignItems: 'center', gap: '0.6rem', flex: '0 0 auto' }}>
          <button
            className="btn btn-sm"
            onClick={() => {
              openLogWindow().catch((e: unknown) =>
                setMsg('打开日志窗口失败：' + String(e)),
              );
            }}
          >
            打开日志窗口
          </button>
        </div>
      </div>
      <p className="hint">
        独立窗口实时显示本机日志（与日志文件内容一致）；窗口关闭即销毁，不落盘、不常驻。
      </p>

      <div className="section">更新</div>
      {installedBuild === null ? null : installedBuild ? (
        <>
          <div className="row">
            <label>检查新版本（更新地址取自服务端配置）</label>
            <button onClick={doCheckUpdate} disabled={updBusy !== null}>
              {updBusy === 'check' ? '检查中…' : '检查更新'}
            </button>
            {upd && (
              <button onClick={doInstall} disabled={updBusy !== null}>
                {updBusy === 'download' ? '下载中…' : `下载并安装 v${upd.version}`}
              </button>
            )}
          </div>
          <p className="hint">
            当前版本{appVersion ? ` v${appVersion}` : ''}
            {upd
              ? ` · 远端 v${upd.version}${upd.pub_date ? `（${upd.pub_date}）` : ''}${
                  upd.notes ? `：${upd.notes}` : ''
                }`
              : updMsg
                ? ` · ${updMsg}`
                : ''}
          </p>

          <div className="row">
            <label>检查新版本（直连 GitHub 仓库）</label>
            <button onClick={doCheckGithub} disabled={ghBusy !== null}>
              {ghBusy === 'check' ? '检查中…' : '检查更新 GitHub'}
            </button>
            {ghUpd && (
              <button onClick={doInstallGithub} disabled={ghBusy !== null}>
                {ghBusy === 'download' ? '下载中…' : `下载并安装 v${ghUpd.version}`}
              </button>
            )}
          </div>
          <p className="hint">
            {ghUpd
              ? `远端 v${ghUpd.version}${ghUpd.pub_date ? `（${ghUpd.pub_date}）` : ''}${
                  ghUpd.notes ? `：${ghUpd.notes}` : ''
                }`
              : ghMsg
                ? ghMsg
                : '与上面那条互不影响：服务端连不上时可走这条，安装包直接来自 GitHub'}
          </p>
        </>
      ) : (
        <>
          <p className="hint">当前版本{appVersion ? ` v${appVersion}` : ''}（免安装版，不支持在线更新，请使用 NSIS 安装版）</p>
        </>
      )}

      {/* 对外文件地址弹窗：探测通过才允许保存 */}
      {extEpModal.open && (
        <div className="modal-overlay" onClick={cancelExtEpModal}>
          <div className="modal" onClick={(e) => e.stopPropagation()}>
            <h3 className="modal-title">设置对外文件地址</h3>
            <p className="modal-body">
              输入本机对外可达的地址：IP 或域名，可带端口；不写端口按协议默认端口（http 80 / https 443）。
              地址按输入原样使用，未写协议时默认 http://。走 HTTPS 反向代理时写完整地址，如 https://clipsync.example.com。
              点击「测试并保存」会向该地址发起连通性探测，收到 ClipSync 响应才会写入配置。
            </p>
            <input
              className="pair-input"
              autoFocus
              placeholder={`例如 1.2.3.4:${cfg.listen_port}、clipsync.example.com:${cfg.listen_port} 或 https://clipsync.example.com`}
              value={extEpModal.value}
              onChange={(e) =>
                setExtEpModal((s) => ({ ...s, value: e.target.value, probe: null }))
              }
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !extEpModal.probing) {
                  probeAndSaveExtEp();
                }
              }}
              disabled={extEpModal.probing}
            />
            {extEpModal.probe && (
              <p
                className="modal-body"
                style={{
                  color: extEpModal.probe.ok ? '#16a34a' : '#dc2626',
                  marginBottom: '0.6rem',
                }}
              >
                {extEpModal.probe.ok
                  ? `✓ 已连通：${extEpModal.probe.device_name ?? '?'}（${extEpModal.probe.device_id ?? '?'}）v${extEpModal.probe.version ?? '?'}`
                  : `✗ ${extEpModal.probe.error ?? '探测失败'}`}
              </p>
            )}
            <div className="modal-actions">
              <button
                className="btn btn-ghost"
                onClick={cancelExtEpModal}
                disabled={extEpModal.probing}
              >
                取消
              </button>
              <button
                className="btn"
                onClick={probeAndSaveExtEp}
                disabled={extEpModal.probing}
              >
                {extEpModal.probing ? '探测中…' : '测试并保存'}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 「复制局域网设备配置」选择弹窗：列出候选设备，点一台确认写入 */}
      {lanPickModal.open && (
        <div className="modal-overlay" onClick={cancelLanPick}>
          <div className="modal" onClick={(e) => e.stopPropagation()} style={{ width: 'min(420px, calc(100vw - 3rem))' }}>
            <h3 className="modal-title">复制局域网设备配置</h3>
            <ul
              style={{
                listStyle: 'none',
                padding: 0,
                margin: '0 0 0.9rem',
                minHeight: '14rem',
                maxHeight: 'min(60vh, 26rem)',
                overflowY: 'auto',
              }}
            >
              {lanPickModal.groups.map((g, i) => {
                // 掩码由后端给出（渲染器根本没有明文可算）
                const tokenMasked = g.has_token ? g.token_masked : '（无 Token）';
                return (
                  <li key={i} style={{ marginBottom: '0.4rem' }}>
                    <button
                      className="btn btn-ghost"
                      style={{ width: '100%', textAlign: 'left', padding: '0.6rem 0.75rem' }}
                      onClick={() => applyLanGroup(g)}
                    >
                      <div style={{ fontWeight: 500 }}>
                        {g.sources.map((s) => s.device_name).join('、')}
                      </div>
                      <div style={{ fontSize: '0.78rem', color: '#64748b', marginTop: '0.2rem' }}>
                        {serverUrlHost(g.server_url)}
                      </div>
                      <div style={{ fontSize: '0.75rem', color: '#94a3b8', marginTop: '0.15rem', fontFamily: 'monospace' }}>
                        Token: {tokenMasked}
                      </div>
                    </button>
                  </li>
                );
              })}
            </ul>
            <div className="modal-actions">
              <button className="btn btn-ghost" onClick={cancelLanPick}>
                取消
              </button>
            </div>
          </div>
        </div>
      )}

      {toast && (
        <div className={`toast toast-${toast.type}`} role="status">
          {toast.text}
        </div>
      )}
      </div>
    </div>
  );
}
