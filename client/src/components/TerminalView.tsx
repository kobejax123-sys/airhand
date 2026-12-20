// 终端标签：xterm.js 显示对方的 PowerShell。切到别的标签时只是隐藏（不卸载），回来时内容和滚动记录都在
import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { useEffect, useRef } from "react";
import { api } from "../lib/api";
import { useT } from "../lib/i18n";
import { OS } from "../lib/platform";
import { problemText } from "../lib/messages";
import type { TerminalSession } from "../lib/terminal";
import { IconRefresh, IconWarn } from "./Icons";

export function TerminalView({ s, active }: { s: TerminalSession; active: boolean }) {
  const t = useT();
  const box = useRef<HTMLDivElement>(null);
  const term = useRef<Terminal | null>(null);

  useEffect(() => {
    const el = box.current!;
    const xt = new Terminal({ fontFamily: "Consolas, 'Cascadia Mono', monospace", cursorBlink: true });
    const fa = new FitAddon();
    xt.loadAddon(fa);
    xt.open(el);
    term.current = xt;
    s.onOutput = (d) => xt.write(d);
    const data = xt.onData((d) => s.input(d));
    // 复制粘贴用本机的剪贴板（和 Windows Terminal 一样）：Ctrl+V、Ctrl+Shift+V 粘贴；有选中内容时 Ctrl+C 复制，
    // 没有时 Ctrl+C 照常发给 shell。返回 false = xterm 不处理，浏览器照常触发 copy / paste，xterm 再自己接着处理。
    // macOS 上是 Cmd+C / Cmd+V，Ctrl 组合键都发给 shell
    xt.attachCustomKeyEventHandler((e) => {
      if (OS === "mac" || e.type !== "keydown" || !e.ctrlKey || e.altKey || e.metaKey) return true;
      const key = e.key.toLowerCase();
      if (key === "v") return false;
      if (key === "c" && (e.shiftKey || xt.hasSelection())) return false;
      return true;
    });
    // 右键：有选中内容就复制，否则粘贴
    const menu = (e: MouseEvent) => {
      e.preventDefault();
      if (xt.hasSelection()) {
        void navigator.clipboard?.writeText(xt.getSelection()).catch(() => {});
        xt.clearSelection();
      } else {
        void api.localClipboardText().then((text) => text && xt.paste(text), () => {});
      }
      xt.focus();
    };
    el.addEventListener("contextmenu", menu);
    let opened = false;
    const resize = () => {
      // 隐藏时大小是 0：不要把对方改成 1 行
      if (el.clientWidth === 0 || el.clientHeight === 0) return;
      fa.fit();
      if (opened) return s.resize(xt.cols, xt.rows);
      opened = true;
      void s.open(xt.cols, xt.rows);
    };
    const ro = new ResizeObserver(resize);
    ro.observe(el);
    return () => {
      ro.disconnect();
      el.removeEventListener("contextmenu", menu);
      data.dispose();
      s.onOutput = () => {};
      xt.dispose();
      term.current = null;
    };
  }, [s]);

  useEffect(() => {
    if (active) term.current?.focus();
  }, [active]);

  const reconnect = () => {
    const xt = term.current;
    if (!xt) return;
    xt.reset();
    void s.open(xt.cols, xt.rows);
    xt.focus();
  };

  const st = s.state;
  return (
    <div className="terminal-view" hidden={!active}>
      <div className="terminal-box" ref={box} />
      {st.kind === "connecting" && <div className="terminal-bar muted small">{t("terminal.connecting")}</div>}
      {(st.kind === "exited" || st.kind === "closed") && (
        <div className="terminal-bar" role="status">
          {st.kind === "closed" && <IconWarn size={15} />}
          <span>{st.kind === "exited" ? t("terminal.exited", { code: st.code }) : problemText(st.reason)}</span>
          <button className="ghost-btn" onClick={reconnect}>
            <IconRefresh size={14} />
            {t("terminal.reconnect")}
          </button>
        </div>
      )}
    </div>
  );
}
