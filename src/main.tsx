import React from "react";
import ReactDOM from "react-dom/client";
import { BrowserRouter } from "react-router-dom";
import ErrorBoundary from "@/components/ErrorBoundary";
import { initializeAppStorage } from "@/lib/appStorage";
import "./styles.css";

const root = ReactDOM.createRoot(document.getElementById("root")!);
async function start() {
  let stage = "加载本地数据";
  try {
    await initializeAppStorage();
    stage = "加载代理模块";
    const { initStreamProxyPort } = await import("@/lib/proxy");
    void initStreamProxyPort();
    stage = "加载应用模块";
    const { default: App } = await import("./App");
    root.render(
      <React.StrictMode>
        <ErrorBoundary>
          <BrowserRouter>
            <App />
          </BrowserRouter>
        </ErrorBoundary>
      </React.StrictMode>,
    );
  } catch (error) {
    console.error("[startup]", stage, error);
    const detail = error instanceof Error ? error.message : String(error);
    root.render(
      <div role="alert" className="p-6 text-cream select-text">
        <p>{stage}失败，未重置本地数据。</p>
        <pre className="my-3 whitespace-pre-wrap break-all text-sm">{detail}</pre>
        <button type="button" className="underline" onClick={() => window.location.reload()}>重试</button>
      </div>,
    );
  }
}
void start();
