import { invoke } from "@tauri-apps/api/core";
import type { TermSize } from "./api";
import { t } from "./i18n";

type WindowEvent =
  | { type: "ready" | "resize"; size: TermSize }
  | { type: "input"; data: string }
  | { type: "written"; offset: number };

// 窗口显示退出提示时也还开着，等本机连接关闭再移除。
const openWindows = new Map<WebSocket, () => Promise<void>>();
export const nativeTerminalWindowCount = () => openWindows.size;
export const closeNativeTerminalWindows = () => Promise.allSettled([...openWindows.values()].map((close) => close()));

/** 本机窗口的键盘和 VT 输出走单独的本机 WebSocket。 */
export class NativeTerminal {
  size: TermSize = { cols: 80, rows: 24 };
  private ready = false;
  private socket: WebSocket | null = null;
  private disposed = false;

  constructor(private readonly hooks: {
    input: (data: string) => void;
    resize: () => void;
    written: (offset: number) => void;
    close: () => Promise<void>;
  }) {}

  async open() {
    const url = new URL(await invoke<string>("console_url"));
    if (this.disposed) return;
    url.searchParams.set("terminalWindow", "1");
    const socket = new WebSocket(url);
    this.socket = socket;
    openWindows.set(socket, this.hooks.close);
    await new Promise<void>((resolve, reject) => {
      const fail = () => reject({ kind: "failed", detail: t("terminal.windowFailed") });
      const timer = window.setTimeout(() => {
        fail();
        socket.close();
      }, 25_000);
      socket.onclose = async () => {
        clearTimeout(timer);
        try {
          if (!this.ready) fail();
          else if (!this.disposed) await this.hooks.close();
        } finally {
          openWindows.delete(socket);
        }
      };
      socket.onmessage = ({ data }) => {
        if (this.disposed) return;
        const event = JSON.parse(data) as WindowEvent;
        switch (event.type) {
          case "ready":
            clearTimeout(timer);
            this.size = event.size;
            this.ready = true;
            resolve();
            break;
          case "resize":
            this.size = event.size;
            this.hooks.resize();
            break;
          case "input":
            this.hooks.input(event.data);
            break;
          case "written":
            this.hooks.written(event.offset);
            break;
        }
      };
    });
  }

  write(data: string, offset: number) {
    if (this.socket?.readyState === WebSocket.OPEN) this.socket.send(JSON.stringify({ type: "write", data, offset }));
  }

  finish(message: string) {
    if (!this.ready || this.socket?.readyState !== WebSocket.OPEN) return this.close();
    this.disposed = true;
    this.socket.send(JSON.stringify({ type: "finish", data: `\x1b[0m\r\n${message}\r\n${t("terminal.windowCloseHint")}\r\n` }));
  }

  close() {
    this.disposed = true;
    this.socket?.close();
    this.socket = null;
  }
}
