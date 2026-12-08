// 弹出窗口里的界面（对方的一个显示器放在单独的窗口里，见 lib/popout.ts）：主窗口的 React 用 portal 渲染进那个窗口，
// 事件、状态都和主窗口共用。平时是窗口顶上的一条工具栏；全屏时和主窗口一样悬浮在顶端，鼠标碰到屏幕顶端时出现
// （useToolbarReveal）。这里只有这个窗口自己的操作：全屏、放回主窗口；画质、声音、键盘这些还在主窗口的工具栏里。
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { api } from "../lib/api";
import { LocalFiles } from "../lib/files";
import { t, useT } from "../lib/i18n";
import { sessionStateText } from "../lib/messages";
import type { Popout } from "../lib/popout";
import type { RemoteSession } from "../lib/session";
import { useSession, useSessionTitle, useStore } from "../lib/store";
import { IconExpand, IconMonitor, IconPopIn, IconShrink, IconWarn } from "./Icons";
import { useToolbarReveal } from "./SessionView";

/** 所有会话的弹出窗口里的界面 */
export function Popouts() {
  const sessions = useStore((st) => st.sessions);
  return (
    <>
      {sessions.map((s) => (
        <SessionPopouts key={s.id} s={s} />
      ))}
    </>
  );
}

function SessionPopouts({ s }: { s: RemoteSession }) {
  useSession(s);
  return (
    <>
      {s.popoutWindows.map(({ display, popout, gamePaused }) =>
        createPortal(
          <PopoutView s={s} p={popout} display={display} gamePaused={gamePaused} />,
          popout.ui,
          popout.label,
        ),
      )}
    </>
  );
}

function PopoutView({ s, p, display, gamePaused }: { s: RemoteSession; p: Popout; display: number; gamePaused: boolean }) {
  // 订阅语言切换（文案直接用导入的 t）
  useT();
  const host = useSessionTitle(s);
  const title = `${host} · ${t("session.display", { n: display + 1 })}`;
  // 窗口标题（桌面版由 Rust 同步到系统标题栏）
  useEffect(() => p.setTitle(title), [p, title]);
  const fullscreen = p.fullscreen;
  const bar = useRef<HTMLElement>(null);
  const revealed = useToolbarReveal(fullscreen, bar, p.win);
  const live = s.state === "live";
  const st = s.stats;
  const rtt = st.rttMs != null ? Math.round(st.rttMs) : null;
  const [toast, setToast] = useState<string | null>(null);

  useEffect(() => {
    if (!toast) return;
    const id = window.setTimeout(() => setToast(null), 2400);
    return () => clearTimeout(id);
  }, [toast]);

  // 弹出窗口也支持拖拽文件自动粘贴（桌面版走 Tauri 事件，网页版走窗口 DOM 事件）
  useEffect(() => {
    if (api.onFileDrop) {
      return api.onFileDrop((ev) => {
        if (ev.window !== p.label || ev.kind !== "drop") return;
        if (s.state !== "live" || !s.clipboardSync || !ev.paths?.length) return;
        if (ev.x === undefined || ev.y === undefined) return;
        const target = s.hitPopout(p, ev.x, ev.y);
        if (!target) return;
        p.focus();
        void s.dropFiles(ev.paths, target).then((res) => {
          if (res === "offered") setToast(t("session.filesOffered"));
        });
      });
    }
    if (api.kind !== "web") return;
    const stage = p.doc.querySelector(".stage");
    if (!stage) return;
    const onOver = (e: Event) => {
      const de = e as DragEvent;
      const dt = de.dataTransfer;
      if (s.state !== "live" || !s.clipboardSync || !dt || !dt.types.includes("Files")) return;
      if (!s.hitPopout(p, de.clientX, de.clientY)) return;
      de.preventDefault();
      dt.dropEffect = "copy";
    };
    const onDrop = (e: Event) => {
      const de = e as DragEvent;
      if (s.state !== "live" || !s.clipboardSync || !de.dataTransfer) return;
      const target = s.hitPopout(p, de.clientX, de.clientY);
      if (!target) return;
      de.preventDefault();
      const files = LocalFiles.fromDataTransfer(de.dataTransfer);
      if (!files) return;
      p.focus();
      void s.dropFiles(files, target).then((res) => {
        if (res === "offered") setToast(t("session.filesOffered"));
      });
    };
    stage.addEventListener("dragover", onOver);
    stage.addEventListener("drop", onDrop);
    return () => {
      stage.removeEventListener("dragover", onOver);
      stage.removeEventListener("drop", onDrop);
    };
  }, [p, s]);

  return (
    <>
      {fullscreen && <div className="hot-edge" />}
      <header ref={bar} className={`popout-bar ${revealed ? "revealed" : ""}`}>
        <span className={`dot ${s.state}`} />
        <span className="popout-title ellipsis">{title}</span>
        {live && s.displays[display] && (
          <span
            className={`tag ${s.displays[display].isVirtual ? "virtual" : ""}`}
            title={t(s.displays[display].isVirtual ? "session.virtualDisplayHint" : "session.physicalDisplayHint")}
          >
            <IconMonitor size={13} />
            <span className="tag-text">{t(s.displays[display].isVirtual ? "session.virtualDisplay" : "session.physicalDisplay")}</span>
          </span>
        )}
        <span className="popout-stats">
          {live ? `${Math.round(st.fps)} fps · ${rtt != null ? rtt : "—"} ms` : sessionStateText(s)}
        </span>
        <button
          className={`tb-btn icon ${fullscreen ? "on" : ""}`}
          title={fullscreen ? t("session.exitFullscreen") : t("session.fullscreen")}
          // 在这个窗口里的点击里进入全屏：浏览器只在用户操作里让网页全屏
          onClick={() => void p.setFullscreen(!fullscreen)}
        >
          {fullscreen ? <IconShrink size={17} /> : <IconExpand size={17} />}
        </button>
        <button
          className="tb-btn icon"
          title={t("session.popIn")}
          onClick={() => {
            s.dockDisplay(display);
            window.focus();
            s.focus();
          }}
        >
          <IconPopIn size={17} />
        </button>
      </header>
      {(!live || s.loadingVideo) && (
        <div className="stage-overlay">
          <div className="overlay-card">
            {s.state === "closed" ? <IconWarn size={28} /> : <span className="spinner large" />}
            <div className="overlay-title">{s.loadingVideo ? t("session.loadingVideo") : sessionStateText(s)}</div>
            {s.state === "closed" && <div className="muted small">{t("session.popoutClosedHint")}</div>}
          </div>
        </div>
      )}
      {live && gamePaused && <div className="lock-hint">{t("session.clickToLock")}</div>}
      {toast && <div className="toast">{toast}</div>}
    </>
  );
}
