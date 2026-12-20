// 桌面版：控制台是 Tauri 窗口，控制端服务在同一个进程里（client/src-tauri）。
//
// 会话和网页版一样走 WebSocket（console.ts）：连的是本程序只监听 127.0.0.1 的服务，地址由 `console_url` 命令给出，
// 带着随机令牌（见 src-tauri/src/console.rs）。窗口、语言、我的设备这些还是 Tauri 的命令和事件。
// 剪贴板由 Rust 同步这台电脑的。
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type {
  Backend,
  ExportLogsResult,
  LogLevel,
  NativeFileDropEvent,
  PopoutFrames,
  SavedDevice,
  ServerConfig,
  ServerSettings,
  TerminalWindowDisplay,
  TerminalWindowEvent,
  WindowFrame,
} from "../api";
import { ConsoleLink } from "../console";
import type { EnhanceLevel } from "../enhance";
import type { Lang } from "../i18n";
import type { Theme } from "../theme";

/** 把异步注册的监听变成同步返回的取消函数 */
function unlistenLater(p: Promise<UnlistenFn>): () => void {
  return () => void p.then((f) => f());
}

function windowFrame(): WindowFrame {
  const w = getCurrentWindow();
  return {
    minimize: () => w.minimize(),
    toggleMaximize: () => w.toggleMaximize(),
    isMaximized: () => w.isMaximized(),
    onResized: (cb) => unlistenLater(w.onResized(() => cb())),
    close: () => w.close(),
    destroy: () => w.destroy(),
    onCloseRequested: (cb) =>
      unlistenLater(
        w.onCloseRequested((e) => {
          if (cb()) return;
          e.preventDefault();
          // 例如在任务栏上关闭最小化的窗口：先把窗口拿出来，用户才看得到询问
          void w.unminimize().then(() => w.setFocus());
        }),
      ),
  };
}

/** 弹出窗口（见 lib/popout.ts、src-tauri/src/popout.rs） */
const popoutFrames: PopoutFrames = {
  setFullscreen: (label, on) => invoke<void>("popout_set_fullscreen", { label, on }),
  isFullscreen: (label) => invoke<boolean>("popout_fullscreen", { label }),
  focus: (label) => invoke<void>("popout_focus", { label }),
  close: (label) => invoke<void>("popout_close", { label }),
};

/** 中转服务器的设置（见 src-tauri/src/config.rs 的 set_server）：保存后本机的被控端和控制台用新的设置重新连接 */
const serverSettings: ServerSettings = {
  get: () => invoke<ServerConfig>("server_config"),
  set: (server, fingerprint) => invoke<ServerConfig>("set_server_config", { server, fingerprint }),
};
class DesktopConsole extends ConsoleLink implements Backend {
  readonly kind = "desktop" as const;
  readonly frame = windowFrame();
  readonly popouts = popoutFrames;
  readonly serverSettings = serverSettings;
  readonly terminalWindow = {
    open: (id: string, title: string, connecting: string, onEvent: (event: TerminalWindowEvent) => void) =>
      invoke<void>("open_terminal_window", { id, title, connecting, events: new Channel(onEvent) }),
    write: (id: string, display: TerminalWindowDisplay) => {
      void invoke("write_terminal_window", { id, display }).catch(() => {});
      if (display.kind === "finish" && display.message === null) {
        void getCurrentWindow().setFocus().catch(() => {});
      }
    },
  };

  constructor() {
    super(() => invoke<string>("console_url"));
  }

  localClipboardText() {
    return invoke<string>("clipboard_text");
  }

  saveImage(name: string, data: ArrayBuffer) {
    return invoke<string>("save_image", { name, data: Array.from(new Uint8Array(data)) });
  }

  switchToHost() {
    return invoke<void>("switch_to_host");
  }

  loadDevices() {
    return invoke<SavedDevice[]>("devices_load");
  }

  saveDevices(devices: SavedDevice[]) {
    return invoke<void>("devices_save", { devices });
  }

  setLanguage(lang: Lang) {
    return invoke<void>("set_language", { lang });
  }

  setTheme(theme: Theme) {
    return invoke<void>("set_theme", { theme });
  }

  setEnhance(enhance: EnhanceLevel) {
    return invoke<void>("set_enhance", { enhance });
  }

  setKeepResolution(on: boolean) {
    return invoke<void>("set_keep_resolution", { on });
  }

  setLogging(on: boolean) {
    return invoke<void>("set_logging", { on });
  }

  setLogLevel(level: LogLevel) {
    return invoke<void>("set_log_level", { level });
  }

  clearLogs() {
    return invoke<void>("clear_logs");
  }

  exportLogs() {
    return invoke<ExportLogsResult>("export_logs");
  }

  exportLogsTo(destParent: string) {
    return invoke<ExportLogsResult>("export_logs_to", { destParent });
  }

  onLangChanged(cb: (lang: Lang) => void) {
    return unlistenLater(listen<Lang>("lang-changed", (e) => cb(e.payload)));
  }

  onLoggingChanged(cb: (on: boolean) => void) {
    return unlistenLater(listen<boolean>("logging-changed", (e) => cb(e.payload)));
  }

  onLogLevelChanged(cb: (level: LogLevel) => void) {
    return unlistenLater(listen<LogLevel>("log-level-changed", (e) => cb(e.payload)));
  }

  onFileDrop(cb: (ev: NativeFileDropEvent) => void) {
    return unlistenLater(listen<NativeFileDropEvent>("file-drop", (e) => cb(e.payload)));
  }

  // 不直接用 setFullscreen：无边框窗口全屏时还要停用拖动边缘改大小（见 src-tauri/src/fullscreen.rs）
  setWindowFullscreen(on: boolean) {
    return invoke<void>("set_fullscreen", { on });
  }

  // 不用 isFullscreen：macOS 上的全屏是自己把窗口铺满屏幕（见 src-tauri/src/fullscreen.rs），它不知道，进全屏时窗口一变大就会被当成退出了
  onWindowFullscreenExit(cb: () => void) {
    return unlistenLater(
      getCurrentWindow().onResized(async () => {
        if (!(await invoke<boolean>("window_fullscreen"))) cb();
      }),
    );
  }
}

export function tauriBackend(): Backend {
  return new DesktopConsole();
}
