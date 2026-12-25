import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";

type TelegramStatus = { authorized: boolean; message: string };
type Video = { channel: string; message_id: number; title: string; posted_at: string; size: number; mime_type: string };

export default function TelegramAccountPanel() {
  const [apiId, setApiId] = useState("");
  const [apiHash, setApiHash] = useState("");
  const [phone, setPhone] = useState("");
  const [code, setCode] = useState("");
  const [password, setPassword] = useState("");
  const [step, setStep] = useState<"setup" | "code" | "password" | "ready">("setup");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const [channels, setChannels] = useState("sese_fuli");
  const [keyword, setKeyword] = useState("");
  const [videos, setVideos] = useState<Video[]>([]);
  const [playUrl, setPlayUrl] = useState("");
  const [indexing, setIndexing] = useState(false);

  async function run(action: () => Promise<TelegramStatus>) {
    setBusy(true);
    setMessage("");
    try {
      const result = await action();
      setMessage(result.message);
      setStep(result.authorized ? "ready" : result.message.includes("两步验证") ? "password" : "code");
    } catch (error) {
      setMessage(String(error));
    } finally {
      setBusy(false);
    }
  }

  const field = "w-full rounded-md px-3 py-2 text-sm outline-none";
  const fieldStyle = { background: "var(--ink-2)", border: "1px solid var(--cream-line)", color: "var(--cream)" };

  return (
    <section className="mx-4 mt-4 max-w-2xl space-y-4">
      <h2 className="text-base font-semibold" style={{ color: "var(--cream)" }}>Telegram 账号</h2>
      <label className="block space-y-1 text-xs" style={{ color: "var(--cream-dim)" }}>
        API ID
        <input className={field} style={fieldStyle} inputMode="numeric" value={apiId} onChange={(e) => setApiId(e.target.value)} autoComplete="off" />
      </label>
      <label className="block space-y-1 text-xs" style={{ color: "var(--cream-dim)" }}>
        API Hash
        <input className={field} style={fieldStyle} type="password" value={apiHash} onChange={(e) => setApiHash(e.target.value)} autoComplete="new-password" />
      </label>
      <label className="block space-y-1 text-xs" style={{ color: "var(--cream-dim)" }}>
        手机号（含国家区号）
        <input className={field} style={fieldStyle} type="tel" placeholder="+8613800000000" value={phone} onChange={(e) => setPhone(e.target.value)} autoComplete="tel" />
      </label>
      {step === "code" && <label className="block space-y-1 text-xs" style={{ color: "var(--cream-dim)" }}>Telegram 验证码<input className={field} style={fieldStyle} value={code} onChange={(e) => setCode(e.target.value)} autoComplete="one-time-code" /></label>}
      {step === "password" && <label className="block space-y-1 text-xs" style={{ color: "var(--cream-dim)" }}>两步验证密码<input className={field} style={fieldStyle} type="password" value={password} onChange={(e) => setPassword(e.target.value)} autoComplete="current-password" /></label>}
      <div className="flex flex-wrap gap-2">
        <button className="rounded-md px-3 py-2 text-sm font-semibold disabled:opacity-50" style={{ background: "var(--ember)", color: "var(--ink)" }} disabled={busy} onClick={() => {
          if (step === "code") return void run(() => invoke("telegram_sign_in", { code }));
          if (step === "password") return void run(() => invoke("telegram_check_password", { password }));
          return void run(() => invoke("telegram_request_code", { apiId: Number(apiId), apiHash, phone }));
        }}>{busy ? "处理中…" : step === "code" ? "验证并登录" : step === "password" ? "完成两步验证" : step === "ready" ? "恢复本机登录" : "发送验证码 / 恢复登录"}</button>
        {step === "ready" && <button className="rounded-md px-3 py-2 text-sm" style={{ border: "1px solid var(--cream-line)", color: "var(--cream)" }} onClick={() => void run(async () => { await invoke("telegram_logout"); setStep("setup"); return { authorized: false, message: "已退出并清除本机 Telegram 会话" }; })}>退出登录</button>}
      </div>
      {message && <p className="text-sm break-words" role="status" style={{ color: "var(--cream-dim)" }}>{message}</p>}
      {step === "ready" && <div className="space-y-3 border-t pt-4" style={{ borderColor: "var(--cream-line)" }}>
        <h3 className="text-sm font-semibold" style={{ color: "var(--cream)" }}>公开频道视频索引</h3>
        <label className="block space-y-1 text-xs" style={{ color: "var(--cream-dim)" }}>频道用户名（每行一个，可带 @）<textarea className={field} style={fieldStyle} rows={3} value={channels} onChange={(e) => setChannels(e.target.value)} /></label>
        <button className="rounded-md px-3 py-2 text-sm" style={{ border: "1px solid var(--cream-line)", color: "var(--cream)" }} onClick={async () => {
          try { const names = await invoke<string[]>("telegram_list_channels"); setChannels((current) => Array.from(new Set([...current.split(/[\r\n,]+/).map((v) => v.trim().replace(/^@/, "")).filter(Boolean), ...names])).join("\n")); setMessage("已从账号对话列表读取公开频道"); }
          catch (error) { setMessage(String(error)); }
        }}>从已加入频道填入</button>
        <button disabled={indexing} className="rounded-md px-3 py-2 text-sm font-semibold disabled:opacity-50" style={{ background: "var(--ember)", color: "var(--ink)" }} onClick={async () => {
          setIndexing(true); setMessage("");
          try { const count = await invoke<number>("telegram_index_channels", { channels: channels.split(/[\r\n,]+/).map((v) => v.trim()).filter(Boolean) }); setMessage("已索引 " + count + " 条视频"); setVideos(await invoke<Video[]>("telegram_search", { keyword })); }
          catch (error) { setMessage(String(error)); } finally { setIndexing(false); }
        }}>{indexing ? "正在读取频道历史…" : "同步频道视频"}</button>
        <div className="flex gap-2"><input className={field} style={fieldStyle} placeholder="搜索标题或频道" value={keyword} onChange={(e) => setKeyword(e.target.value)} /><button className="rounded-md px-3 text-sm" style={{ border: "1px solid var(--cream-line)", color: "var(--cream)" }} onClick={async () => setVideos(await invoke<Video[]>("telegram_search", { keyword }))}>搜索</button></div>
        <div className="space-y-2">{videos.map((video) => <div key={video.channel + ":" + video.message_id} className="flex items-center justify-between gap-3 rounded-md p-3" style={{ background: "var(--ink-2)" }}><div className="min-w-0"><div className="truncate text-sm" style={{ color: "var(--cream)" }}>{video.title}</div><div className="text-xs" style={{ color: "var(--cream-dim)" }}>@{video.channel} · {(video.size / 1024 / 1024).toFixed(1)} MB</div></div><button className="shrink-0 rounded px-3 py-1 text-sm" style={{ background: "var(--ember)", color: "var(--ink)" }} onClick={async () => setPlayUrl(await invoke<string>("telegram_stream_url", { channel: video.channel, messageId: video.message_id }))}>播放</button></div>)}</div>
        {playUrl && <video key={playUrl} className="w-full rounded-md" controls playsInline src={playUrl} />}
      </div>}
      <p className="text-xs" style={{ color: "var(--cream-dim)" }}>API Hash、验证码和两步验证密码仅用于本次操作，不会写入设置。Telegram 会话保存在 DouyTV 本机应用数据目录。</p>
    </section>
  );
}
