import { useCallback, useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { isTauri } from "@/lib/proxy";
import { clearHot } from "@/lib/hotCache";
import { getActiveProxyUrl } from "@/stores/proxy";
import { useScriptStore } from "@/stores/scripts";
import { appConfirm } from "@/components/AppDialog";
import { IconCheck, IconRefresh } from "@/components/Icon";

interface TelegramConfig {
  api_id: number;
  phone: string;
  port: number;
  service_token: string;
  include_private: boolean;
  include_noforwards: boolean;
  include_groups: boolean;
  max_videos_per_channel: number;
  selected_channel_ids: number[];
}

interface TelegramStatusPayload {
  authorized: boolean;
  step: "setup" | "code" | "password" | "ready" | string;
  account_name: string | null;
  password_hint: string | null;
  message: string;
  service_running: boolean;
  service_url: string;
  service_port: number;
  service_token: string;
  active_proxy: string | null;
  syncing: boolean;
  sync_progress: string;
  indexed_channels: number;
  indexed_videos: number;
  last_sync_at: number | null;
  config: TelegramConfig;
}

interface TelegramDialogChannel {
  channel_id: number;
  title: string;
  username: string | null;
  is_private: boolean;
  is_group: boolean;
  noforwards: boolean;
  video_count: number;
}

const MAX_LIMIT_OPTIONS: Array<{ label: string; value: number }> = [
  { label: "200 条", value: 200 },
  { label: "500 条", value: 500 },
  { label: "2000 条", value: 2000 },
  { label: "不限", value: 0 },
];

export default function TelegramAccountPanel() {
  const scripts = useScriptStore((s) => s.scripts);
  const updateScript = useScriptStore((s) => s.update);

  const [status, setStatus] = useState<TelegramStatusPayload | null>(null);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState("");
  const [errorMsg, setErrorMsg] = useState("");

  // 登录表单
  const [apiId, setApiId] = useState("");
  const [apiHash, setApiHash] = useState("");
  const [phone, setPhone] = useState("");
  const [code, setCode] = useState("");
  const [password, setPassword] = useState("");

  // 网络与端口表单
  const [portInput, setPortInput] = useState("8787");
  const [showToken, setShowToken] = useState(false);

  // 频道挑选
  const [channelsOpen, setChannelsOpen] = useState(false);
  const [dialogChannels, setDialogChannels] = useState<TelegramDialogChannel[]>([]);
  const [loadingChannels, setLoadingChannels] = useState(false);
  const [channelFilter, setChannelFilter] = useState("");
  const [selectedIds, setSelectedIds] = useState<Set<number>>(new Set());

  const applyStatus = useCallback((next: TelegramStatusPayload, syncForm = false) => {
    setStatus(next);
    if (next.message) setNotice(next.message);
    if (syncForm) {
      if (next.config.api_id > 0) setApiId(String(next.config.api_id));
      if (next.config.phone) setPhone(next.config.phone);
      setPortInput(String(next.config.port || 8787));
      setSelectedIds(new Set(next.config.selected_channel_ids || []));
    }
  }, []);

  useEffect(() => {
    if (!isTauri) return;
    let cancelled = false;
    invoke<TelegramStatusPayload>("telegram_get_status")
      .then((res) => {
        if (!cancelled) applyStatus(res, true);
      })
      .catch((err) => {
        if (!cancelled) setErrorMsg(String(err));
      });
    return () => {
      cancelled = true;
    };
  }, [applyStatus]);

  // 后台同步期间轮询实时进度
  useEffect(() => {
    if (!isTauri || (!busy && !status?.syncing)) return;
    const timer = window.setInterval(() => {
      invoke<TelegramStatusPayload>("telegram_get_status")
        .then((res) => applyStatus(res, false))
        .catch(() => {});
    }, 1200);
    return () => window.clearInterval(timer);
  }, [busy, status?.syncing, applyStatus]);

  const matchedScript = useMemo(
    () =>
      scripts.find(
        (s) =>
          s.key === "telegram-account" ||
          s.name === "Telegram 我的频道" ||
          (s.type !== "cms" &&
            Boolean(s.code?.includes("service_token") && s.code?.includes("/detail/")))
      ),
    [scripts]
  );

  const isScriptSynced = useMemo(() => {
    if (!matchedScript || !status) return false;
    const cfg = matchedScript.config ?? {};
    const url = String(cfg.service_url || "http://127.0.0.1:8787").replace(/\/+$/, "");
    const tok = String(cfg.service_token || "").trim();
    return url === status.service_url && tok === status.service_token;
  }, [matchedScript, status]);

  const runAction = async (fn: () => Promise<TelegramStatusPayload>, syncForm = false) => {
    setBusy(true);
    setErrorMsg("");
    try {
      const res = await fn();
      applyStatus(res, syncForm);
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setBusy(false);
    }
  };

  const copyText = async (value: string, label: string) => {
    try {
      await navigator.clipboard.writeText(value);
      setNotice(`已复制${label}`);
      setErrorMsg("");
    } catch {
      setErrorMsg(`复制${label}失败，请手动选中复制`);
    }
  };

  const syncConfigToScript = () => {
    if (!matchedScript || !status) return;
    updateScript(matchedScript.key, {
      config: {
        ...(matchedScript.config ?? {}),
        service_url: status.service_url,
        service_token: status.service_token,
      },
    });
    void clearHot();
    setNotice(`已将服务地址与令牌写入脚本「${matchedScript.name}」`);
    setErrorMsg("");
  };

  const savePatch = async (patch: Record<string, unknown>) => {
    await runAction(() =>
      invoke<TelegramStatusPayload>("telegram_save_config", {
        patch,
      })
    );
  };

  const loadJoinedChannels = async () => {
    setLoadingChannels(true);
    setErrorMsg("");
    try {
      const rows = await invoke<TelegramDialogChannel[]>("telegram_list_channels");
      setDialogChannels(rows);
      setChannelsOpen(true);
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setLoadingChannels(false);
    }
  };

  const filteredChannels = useMemo(() => {
    const q = channelFilter.trim().toLowerCase();
    if (!q) return dialogChannels;
    return dialogChannels.filter(
      (c) =>
        c.title.toLowerCase().includes(q) ||
        (c.username && c.username.toLowerCase().includes(q))
    );
  }, [dialogChannels, channelFilter]);

  if (!isTauri) {
    return (
      <div
        className="p-4 rounded-lg text-xs font-mono"
        style={{ background: "var(--ink-2)", border: "1px solid var(--cream-line)", color: "var(--cream-dim)" }}
      >
        本机 Telegram 索引与流式服务仅在 Tauri 桌面客户端中可用。
      </div>
    );
  }

  const cardStyle = {
    background: "var(--ink-2)",
    border: "1px solid var(--cream-line)",
  };
  const inputStyle = {
    background: "var(--ink-3)",
    border: "1px solid var(--cream-line)",
    color: "var(--cream)",
  };
  const step = status?.step ?? "setup";

  return (
    <div className="space-y-3 pb-6">
      {/* 状态提示栏 */}
      {(errorMsg || notice) && (
        <div
          className="p-2.5 rounded-lg text-[11px] font-mono break-words"
          style={
            errorMsg
              ? { background: "rgba(255,80,80,0.08)", border: "1px solid rgba(255,80,80,0.28)", color: "#FF6B6B" }
              : { background: "var(--ink-2)", border: "1px solid var(--cream-line)", color: "var(--cream-dim)" }
          }
        >
          {errorMsg || notice}
        </div>
      )}

      {/* 1. 本机 API 服务与脚本配对 */}
      <section className="p-3.5 rounded-lg space-y-2.5" style={cardStyle}>
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <div className="flex items-center gap-2">
            <span
              className="w-2 h-2 rounded-full shrink-0"
              style={{
                background: status?.service_running ? "var(--phosphor)" : "#FF6B6B",
              }}
            />
            <h3 className="text-[12px] font-display font-bold text-cream">
              本机 Telegram 索引服务
            </h3>
            <span
              className="font-mono text-[9px] px-1.5 py-0.5 rounded"
              style={
                status?.service_running
                  ? { background: "var(--phosphor-soft)", color: "var(--phosphor)" }
                  : { background: "rgba(255,80,80,0.12)", color: "#FF6B6B" }
              }
            >
              {status?.service_running ? "RUNNING" : "OFFLINE"}
            </span>
          </div>
          <span className="font-mono text-[10px] text-cream-faint">
            {status?.indexed_channels ?? 0} 频道 · {status?.indexed_videos ?? 0} 视频
            {status?.last_sync_at
              ? ` · ${new Date(status.last_sync_at).toLocaleTimeString()}`
              : ""}
          </span>
        </div>

        <p className="text-[10px] font-mono text-cream-faint leading-relaxed">
          导入或重装 telegram-account.js 后，请在此配对令牌。播放时按需读取 Telegram 远程视频，不保存视频文件。
        </p>

        <div className="grid grid-cols-1 gap-2 text-[11px] font-mono">
          <div className="flex items-center gap-1.5">
            <span className="text-cream-faint w-20 shrink-0">service_url</span>
            <input
              readOnly
              value={status?.service_url ?? "http://127.0.0.1:8787"}
              className="flex-1 px-2 py-1 rounded text-[11px] outline-none"
              style={inputStyle}
            />
            <button
              type="button"
              onClick={() => void copyText(status?.service_url ?? "http://127.0.0.1:8787", "服务地址")}
              className="px-2 py-1 rounded text-[10px] tap shrink-0"
              style={{ background: "var(--ink-3)", color: "var(--cream-dim)", border: "1px solid var(--cream-line)" }}
            >
              复制
            </button>
          </div>

          <div className="flex items-center gap-1.5">
            <span className="text-cream-faint w-20 shrink-0">service_token</span>
            <input
              readOnly
              type={showToken ? "text" : "password"}
              value={status?.service_token ?? ""}
              className="flex-1 px-2 py-1 rounded text-[11px] outline-none"
              style={inputStyle}
            />
            <button
              type="button"
              onClick={() => setShowToken((v) => !v)}
              className="px-2 py-1 rounded text-[10px] tap shrink-0"
              style={{ background: "var(--ink-3)", color: "var(--cream-dim)", border: "1px solid var(--cream-line)" }}
            >
              {showToken ? "隐藏" : "显示"}
            </button>
            <button
              type="button"
              disabled={!status?.service_token}
              onClick={() => status?.service_token && void copyText(status.service_token, "服务令牌")}
              className="px-2 py-1 rounded text-[10px] tap shrink-0 disabled:opacity-40"
              style={{ background: "var(--ink-3)", color: "var(--cream-dim)", border: "1px solid var(--cream-line)" }}
            >
              复制
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={async () => {
                if (await appConfirm("重新生成后旧令牌将立即失效，需重新配对令牌，确认继续？", { tone: "warning" })) {
                  await runAction(() => invoke<TelegramStatusPayload>("telegram_regenerate_token"));
                }
              }}
              className="px-2 py-1 rounded text-[10px] tap shrink-0 disabled:opacity-40"
              style={{ background: "var(--ink-3)", color: "var(--cream-faint)", border: "1px solid var(--cream-line)" }}
            >
              重置
            </button>
          </div>
        </div>

        {/* 脚本联动区 */}
        <div
          className="p-2.5 rounded-md flex items-center justify-between gap-2 flex-wrap"
          style={{ background: "var(--ink-3)", border: "1px solid var(--cream-line)" }}
        >
          {matchedScript ? (
            <>
              <div className="min-w-0">
                <div className="flex items-center gap-1.5">
                  <span className="text-[11px] font-display font-semibold text-cream truncate">
                    已安装脚本：{matchedScript.name}
                  </span>
                  <span
                    className="font-mono text-[9px] px-1.5 py-0.5 rounded"
                    style={
                      isScriptSynced
                        ? { background: "var(--phosphor-soft)", color: "var(--phosphor)" }
                        : { background: "var(--ember-soft)", color: "var(--ember)" }
                    }
                  >
                    {isScriptSynced ? "令牌已配对" : "令牌未配对"}
                  </span>
                </div>
                <p className="text-[9px] font-mono text-cream-faint mt-0.5">
                  key: {matchedScript.key}
                </p>
              </div>
              <button
                type="button"
                disabled={!status?.service_token}
                onClick={syncConfigToScript}
                className="px-2.5 py-1.5 rounded text-[10px] font-display font-semibold tap disabled:opacity-40"
                style={{ background: "var(--ember)", color: "var(--ink)" }}
              >
                {isScriptSynced ? "重新配对令牌" : "一键配对令牌"}
              </button>
            </>
          ) : (
            <>
              <p className="text-[10px] font-mono text-cream-dim flex-1 min-w-[200px]">
                尚未检测到 telegram-account.js 脚本源：请先在「视频源」导入该脚本（或从订阅仓库安装），即可在此一键配对令牌。
              </p>
            </>
          )}
        </div>
      </section>

      {/* 2. Telegram 账号登录 */}
      <section className="p-3.5 rounded-lg space-y-2.5" style={cardStyle}>
        <div className="flex items-center justify-between gap-2">
          <h3 className="text-[12px] font-display font-bold text-cream">
            Telegram 账号会话
          </h3>
          <span
            className="font-mono text-[9px] px-1.5 py-0.5 rounded"
            style={
              status?.authorized
                ? { background: "var(--phosphor-soft)", color: "var(--phosphor)" }
                : { background: "var(--ink-3)", color: "var(--cream-faint)" }
            }
          >
            {status?.authorized ? "已授权" : "未登录"}
          </span>
        </div>

        {status?.authorized ? (
          <div className="flex items-center justify-between gap-2 flex-wrap">
            <div>
              <p className="text-[12px] font-display font-semibold text-cream">
                {status.account_name || status.config.phone || "Telegram 已登录"}
              </p>
              <p className="text-[10px] font-mono text-cream-faint mt-0.5">
                API ID: {status.config.api_id} · 应用重启自动恢复会话
              </p>
            </div>
            <button
              type="button"
              disabled={busy}
              onClick={async () => {
                if (await appConfirm("退出将清除本机保存的 telegram.session 会话文件（已索引元数据保留），确认退出？", { tone: "danger" })) {
                  await runAction(() => invoke<TelegramStatusPayload>("telegram_logout"));
                }
              }}
              className="px-3 py-1.5 rounded text-[10px] font-mono tap disabled:opacity-40"
              style={{ background: "rgba(255,80,80,0.12)", color: "#FF6B6B", border: "1px solid rgba(255,80,80,0.25)" }}
            >
              退出登录
            </button>
          </div>
        ) : (
          <div className="space-y-2">
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
              <label className="block space-y-1 text-[10px] font-mono text-cream-faint">
                <span>API ID</span>
                <input
                  inputMode="numeric"
                  value={apiId}
                  onChange={(e) => setApiId(e.target.value)}
                  placeholder="my.telegram.org 数字 ID"
                  className="w-full px-2.5 py-1.5 rounded text-[11px] outline-none"
                  style={inputStyle}
                  autoComplete="off"
                />
              </label>
              <label className="block space-y-1 text-[10px] font-mono text-cream-faint">
                <span>API Hash（仅登录时使用，不落盘）</span>
                <input
                  type="password"
                  value={apiHash}
                  onChange={(e) => setApiHash(e.target.value)}
                  placeholder="32 位十六进制字符串"
                  className="w-full px-2.5 py-1.5 rounded text-[11px] outline-none"
                  style={inputStyle}
                  autoComplete="new-password"
                />
              </label>
            </div>
            <label className="block space-y-1 text-[10px] font-mono text-cream-faint">
              <span>手机号（含国际区号）</span>
              <input
                type="tel"
                value={phone}
                onChange={(e) => setPhone(e.target.value)}
                placeholder="+8613800000000"
                className="w-full px-2.5 py-1.5 rounded text-[11px] outline-none"
                style={inputStyle}
                autoComplete="tel"
              />
            </label>

            {step === "code" && (
              <label className="block space-y-1 text-[10px] font-mono text-ember">
                <span>Telegram 客户端收到的验证码</span>
                <input
                  value={code}
                  onChange={(e) => setCode(e.target.value)}
                  placeholder="输入 5 位验证码"
                  className="w-full px-2.5 py-1.5 rounded text-[11px] outline-none"
                  style={inputStyle}
                  autoComplete="one-time-code"
                />
              </label>
            )}

            {step === "password" && (
              <label className="block space-y-1 text-[10px] font-mono text-ember">
                <span>
                  两步验证云密码{status?.password_hint ? `（提示：${status.password_hint}）` : ""}
                </span>
                <input
                  type="password"
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                  placeholder="输入两步验证密码"
                  className="w-full px-2.5 py-1.5 rounded text-[11px] outline-none"
                  style={inputStyle}
                  autoComplete="current-password"
                />
              </label>
            )}

            <div className="flex flex-wrap gap-2 pt-1">
              {step === "code" ? (
                <>
                  <button
                    type="button"
                    disabled={busy || !code.trim()}
                    onClick={() =>
                      void runAction(async () => {
                        const res = await invoke<TelegramStatusPayload>("telegram_sign_in", { code });
                        setCode("");
                        return res;
                      })
                    }
                    className="px-3.5 py-1.5 rounded text-[11px] font-display font-semibold tap disabled:opacity-40"
                    style={{ background: "var(--ember)", color: "var(--ink)" }}
                  >
                    {busy ? "验证中…" : "验证并登录"}
                  </button>
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() =>
                      void runAction(() =>
                        invoke<TelegramStatusPayload>("telegram_request_code", {
                          apiId: Number(apiId),
                          apiHash,
                          phone,
                          appProxyUrl: getActiveProxyUrl() ?? "",
                        })
                      )
                    }
                    className="px-3 py-1.5 rounded text-[11px] font-mono tap disabled:opacity-40"
                    style={{ background: "var(--ink-3)", color: "var(--cream-dim)", border: "1px solid var(--cream-line)" }}
                  >
                    重新发送验证码
                  </button>
                </>
              ) : step === "password" ? (
                <button
                  type="button"
                  disabled={busy || !password}
                  onClick={() =>
                    void runAction(async () => {
                      const res = await invoke<TelegramStatusPayload>("telegram_check_password", {
                        password,
                      });
                      setPassword("");
                      return res;
                    })
                  }
                  className="px-3.5 py-1.5 rounded text-[11px] font-display font-semibold tap disabled:opacity-40"
                  style={{ background: "var(--ember)", color: "var(--ink)" }}
                >
                  {busy ? "验证中…" : "完成两步验证"}
                </button>
              ) : (
                <button
                  type="button"
                  disabled={busy || !apiId.trim()}
                  onClick={() =>
                    void runAction(() =>
                      invoke<TelegramStatusPayload>("telegram_request_code", {
                        apiId: Number(apiId),
                        apiHash,
                        phone,
                        appProxyUrl: getActiveProxyUrl() ?? "",
                      })
                    )
                  }
                  className="px-3.5 py-1.5 rounded text-[11px] font-display font-semibold tap disabled:opacity-40"
                  style={{ background: "var(--ember)", color: "var(--ink)" }}
                >
                  {busy ? "正在连接 Telegram…" : "发送验证码 / 恢复会话"}
                </button>
              )}
            </div>
          </div>
        )}
      </section>

      {/* 3. 服务端口 */}
      <section className="p-3.5 rounded-lg space-y-2.5" style={cardStyle}>
        <h3 className="text-[12px] font-display font-bold text-cream">
          本机服务端口
        </h3>
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <div className="flex items-center gap-2">
            <span className="text-[10px] font-mono text-cream-faint">本机监听端口</span>
            <input
              inputMode="numeric"
              value={portInput}
              onChange={(e) => setPortInput(e.target.value)}
              className="w-20 px-2 py-1 rounded text-[11px] font-mono outline-none"
              style={inputStyle}
            />
            <span className="text-[10px] font-mono text-cream-faint">
              网络跟随应用设置
            </span>
          </div>
          <button
            type="button"
            disabled={busy}
            onClick={() =>
              void savePatch({
                port: Number(portInput) || 8787,
              })
            }
            className="px-3 py-1.5 rounded text-[10px] font-display font-semibold tap disabled:opacity-40"
            style={{ background: "var(--ember-soft)", color: "var(--ember)" }}
          >
            保存端口
          </button>
        </div>
      </section>

      {/* 4. 频道范围与视频同步 */}
      <section className="p-3.5 rounded-lg space-y-3" style={cardStyle}>
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <h3 className="text-[12px] font-display font-bold text-cream">
            频道聚合范围与索引同步
          </h3>
          <span className="text-[10px] font-mono text-cream-faint">
            后台每 15 分钟自动增量同步
          </span>
        </div>

        <div className="grid grid-cols-1 sm:grid-cols-3 gap-2 text-[11px]">
          <label className="flex items-center gap-2 p-2 rounded cursor-pointer" style={{ background: "var(--ink-3)" }}>
            <input
              type="checkbox"
              className="accent-ember"
              checked={status?.config.include_private ?? true}
              onChange={(e) => void savePatch({ include_private: e.target.checked })}
            />
            <span className="text-cream text-[11px]">包含私有频道</span>
          </label>
          <label className="flex items-center gap-2 p-2 rounded cursor-pointer" style={{ background: "var(--ink-3)" }}>
            <input
              type="checkbox"
              className="accent-ember"
              checked={status?.config.include_noforwards ?? true}
              onChange={(e) => void savePatch({ include_noforwards: e.target.checked })}
            />
            <span className="text-cream text-[11px]">包含禁转发频道</span>
          </label>
          <label className="flex items-center gap-2 p-2 rounded cursor-pointer" style={{ background: "var(--ink-3)" }}>
            <input
              type="checkbox"
              className="accent-ember"
              checked={status?.config.include_groups ?? false}
              onChange={(e) => void savePatch({ include_groups: e.target.checked })}
            />
            <span className="text-cream text-[11px]">包含超级群组</span>
          </label>
        </div>

        {/* 单频道上限 */}
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <span className="text-[10px] font-mono text-cream-faint">
            单频道最多扫描视频数
          </span>
          <div className="flex gap-1.5">
            {MAX_LIMIT_OPTIONS.map((opt) => {
              const cur = status?.config.max_videos_per_channel ?? 500;
              const active = cur === opt.value;
              return (
                <button
                  key={opt.value}
                  type="button"
                  onClick={() => void savePatch({ max_videos_per_channel: opt.value })}
                  className="px-2.5 py-1 rounded text-[10px] font-mono tap"
                  style={{
                    background: active ? "var(--ember)" : "var(--ink-3)",
                    color: active ? "var(--ink)" : "var(--cream-dim)",
                    border: `1px solid ${active ? "var(--ember)" : "var(--cream-line)"}`,
                  }}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>
        </div>

        {status?.config.max_videos_per_channel === 0 && (
          <p className="text-[11px] text-cream-dim">不限模式会补扫可访问的历史消息，每 200 条保存进度。只读取元数据，首次同步可能耗时较长，无需重建索引。</p>
        )}
        {/* 同步按钮与进度 */}
        {status?.syncing && (
          <div
            className="p-2.5 rounded text-[11px] font-mono flex items-center gap-2"
            style={{ background: "var(--ember-soft)", color: "var(--ember)" }}
          >
            <IconRefresh size={12} className="animate-spin shrink-0" />
            <span className="truncate">{status.sync_progress || "正在同步频道视频…"}</span>
          </div>
        )}

        <div className="flex flex-wrap gap-2">
          <button
            type="button"
            disabled={!status?.authorized || status.syncing || busy}
            onClick={() =>
              void runAction(() => invoke<TelegramStatusPayload>("telegram_sync_now", { full: false }))
            }
            className="px-3.5 py-1.5 rounded text-[11px] font-display font-semibold tap disabled:opacity-40 flex items-center gap-1.5"
            style={{ background: "var(--ember)", color: "var(--ink)" }}
          >
            <IconRefresh size={12} className={status?.syncing ? "animate-spin" : ""} />
            <span>{status?.syncing ? "同步进行中…" : status?.config.max_videos_per_channel === 0 ? "同步并补齐历史" : "增量同步新视频"}</span>
          </button>

          <button
            type="button"
            disabled={!status?.authorized || status.syncing || busy}
            onClick={async () => {
              if (await appConfirm("全量重建将清空现有索引游标并重新扫描所有频道视频，确认继续？", { tone: "warning" })) {
                await runAction(() => invoke<TelegramStatusPayload>("telegram_sync_now", { full: true }));
              }
            }}
            className="px-3 py-1.5 rounded text-[11px] font-mono tap disabled:opacity-40"
            style={{ background: "var(--ink-3)", color: "var(--cream-dim)", border: "1px solid var(--cream-line)" }}
          >
            全量重建索引
          </button>

          <button
            type="button"
            disabled={!status?.authorized || loadingChannels}
            onClick={() => void loadJoinedChannels()}
            className="px-3 py-1.5 rounded text-[11px] font-mono tap disabled:opacity-40"
            style={{ background: "var(--ink-3)", color: "var(--cream-dim)", border: "1px solid var(--cream-line)" }}
          >
            {loadingChannels
              ? "读取对话中…"
              : (status?.config.selected_channel_ids.length ?? 0) > 0
                ? `指定频道（已选 ${status?.config.selected_channel_ids.length} 个）`
                : "挑选指定频道（当前：全部）"}
          </button>
        </div>

        {/* 频道白名单选择器 */}
        {channelsOpen && (
          <div
            className="p-3 rounded-lg space-y-2.5"
            style={{ background: "var(--ink-3)", border: "1px solid var(--cream-line)" }}
          >
            <div className="flex items-center justify-between gap-2 flex-wrap">
              <span className="text-[10px] font-mono text-cream-dim">
                共 {dialogChannels.length} 个对话 ·{" "}
                {selectedIds.size === 0
                  ? "未勾选 = 默认聚合全部符合上方开关的频道"
                  : `仅聚合已勾选的 ${selectedIds.size} 个频道`}
              </span>
              <div className="flex gap-1.5">
                <button
                  type="button"
                  onClick={() => setSelectedIds(new Set())}
                  className="px-2 py-1 rounded text-[9px] font-mono tap text-cream-dim"
                  style={{ background: "var(--ink-2)", border: "1px solid var(--cream-line)" }}
                >
                  恢复全部
                </button>
                <button
                  type="button"
                  onClick={() =>
                    setSelectedIds((prev) => {
                      const next = new Set(prev);
                      for (const c of filteredChannels) next.add(c.channel_id);
                      return next;
                    })
                  }
                  className="px-2 py-1 rounded text-[9px] font-mono tap text-cream-dim"
                  style={{ background: "var(--ink-2)", border: "1px solid var(--cream-line)" }}
                >
                  全选筛选结果
                </button>
                <button
                  type="button"
                  onClick={() => setChannelsOpen(false)}
                  className="px-2 py-1 rounded text-[9px] font-mono tap text-cream-faint"
                  style={{ background: "var(--ink-2)" }}
                >
                  收起
                </button>
              </div>
            </div>

            <input
              value={channelFilter}
              onChange={(e) => setChannelFilter(e.target.value)}
              placeholder="搜索频道名称或 @username…"
              className="w-full px-2.5 py-1.5 rounded text-[11px] font-mono outline-none"
              style={{ background: "var(--ink-2)", border: "1px solid var(--cream-line)", color: "var(--cream)" }}
            />

            <div className="max-h-60 overflow-y-auto space-y-1 pr-1">
              {filteredChannels.map((ch) => {
                const checked = selectedIds.has(ch.channel_id);
                return (
                  <div
                    key={ch.channel_id}
                    onClick={() =>
                      setSelectedIds((prev) => {
                        const next = new Set(prev);
                        if (next.has(ch.channel_id)) next.delete(ch.channel_id);
                        else next.add(ch.channel_id);
                        return next;
                      })
                    }
                    className="flex items-center gap-2 p-2 rounded cursor-pointer"
                    style={{
                      background: checked ? "var(--ember-soft)" : "var(--ink-2)",
                      border: `1px solid ${checked ? "var(--ember)" : "var(--cream-line)"}`,
                    }}
                  >
                    <div
                      className="w-4 h-4 rounded shrink-0 flex items-center justify-center"
                      style={{
                        background: checked ? "var(--ember)" : "transparent",
                        border: `1.5px solid ${checked ? "var(--ember)" : "var(--cream-faint)"}`,
                        color: "var(--ink)",
                      }}
                    >
                      {checked && <IconCheck size={10} />}
                    </div>
                    <div className="flex-1 min-w-0">
                      <div className="flex items-center gap-1.5 flex-wrap">
                        <span className="text-[11px] font-display font-semibold text-cream truncate">
                          {ch.title}
                        </span>
                        {ch.is_private && (
                          <span
                            className="font-mono text-[8px] px-1 py-0.5 rounded"
                            style={{ background: "var(--vhs-soft)", color: "var(--vhs)" }}
                          >
                            私有
                          </span>
                        )}
                        {ch.is_group && (
                          <span
                            className="font-mono text-[8px] px-1 py-0.5 rounded"
                            style={{ background: "var(--ink-3)", color: "var(--cream-dim)" }}
                          >
                            群组
                          </span>
                        )}
                        {ch.noforwards && (
                          <span
                            className="font-mono text-[8px] px-1 py-0.5 rounded"
                            style={{ background: "var(--ember-soft)", color: "var(--ember)" }}
                          >
                            禁转
                          </span>
                        )}
                      </div>
                      <p className="text-[9px] font-mono text-cream-faint truncate">
                        ID: {ch.channel_id}
                        {ch.username ? ` · @${ch.username}` : ""}
                        {ch.video_count > 0 ? ` · 已索引 ${ch.video_count} 条` : ""}
                      </p>
                    </div>
                  </div>
                );
              })}
            </div>

            <button
              type="button"
              disabled={busy}
              onClick={async () => {
                await savePatch({ selected_channel_ids: Array.from(selectedIds) });
                void clearHot();
              }}
              className="w-full py-1.5 rounded text-[11px] font-display font-semibold tap disabled:opacity-40"
              style={{ background: "var(--ember)", color: "var(--ink)" }}
            >
              保存频道选择（保存后可点击增量同步拉取所选频道）
            </button>
          </div>
        )}
      </section>
    </div>
  );
}
