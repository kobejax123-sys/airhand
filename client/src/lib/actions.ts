// 跨组件的操作：连接、我的设备、重新打开关闭的会话、关闭控制台 / 切换为被控端（先确认）、全屏。
import { api, PAIRING_PROBLEMS, toProblem, type QualitySettings, type SavedDevice } from "./api";
import * as devices from "./devices";
import { t as tr } from "./i18n";
import { problemText } from "./messages";
import { OS } from "./platform";
import { RemoteSession } from "./session";
import { activeCount, emptyDraft, store } from "./store";
import { TerminalSession } from "./terminal";

export { fmtCode } from "./devices";

/** 新建连接标签里正在连的会话（关掉这个标签就放弃） */
let pending: RemoteSession | null = null;

/**
 * 怎么连：配对码（对方要求配对时；对方的身份变了、用户确认是重装之后也是重新配对，
 * 配对码认的就是对方，记着的旧公钥不作数，见 airhand_proto::handshake 的"身份"）
 */
export interface OpenOptions {
  pairing?: string | null;
}

/**
 * 连接控制码为 `code` 的电脑，在新建连接标签里显示进度和错误，连上后这个标签变成会话标签。
 * 已经有这台电脑的标签：切过去（断开了就重新连接）。
 */
export async function openSession(code: string, settings: QualitySettings, opts: OpenOptions = {}): Promise<void> {
  const st = store.get();
  const dup = st.sessions.find((s) => s.code === code);
  if (dup) {
    if (st.view === "new") store.closeDraft();
    store.setView(dup.id);
    if (dup.state === "closed") {
      if (opts.pairing) dup.pairWith(opts.pairing);
      else dup.reconnect();
    }
    return;
  }
  if (!st.draft) store.newTab();
  if (store.get().draft?.busy) return;
  store.patchDraft({ digits: code.split(""), busy: true, error: null });
  // 我的设备里有：带着上次的重连凭证连（对方不在线时等它上线，而不是报错），连上之前就显示它的名字；
  // 只认记着的对方公钥（带着配对码时认配对码，连上之后记下对方现在的公钥）
  const saved = st.devices.find((d) => d.code === code);
  const s = new RemoteSession(code, settings, saved, opts.pairing);
  pending = s;
  try {
    await s.open();
    if (pending !== s) {
      // 等待期间关掉了新建连接标签
      s.dispose();
      return;
    }
    store.add(s);
    // 连上了就记进我的设备（在等对方上线的，等连上时再记）；之后每次重连、改画质也更新
    if (s.sid !== null) rememberSession(s);
    s.onConnected = rememberSession;
    s.onSettingsChange = rememberQuality;
    s.onInputSettingsChange = rememberInputSettings;
  } catch (e) {
    s.dispose();
    if (pending === s) store.patchDraft({ busy: false, error: toProblem(e) });
  } finally {
    if (pending === s) pending = null;
  }
}

/**
 * Windows 桌面版打开本机 PowerShell 窗口，其余控制台在标签里显示终端。
 * 我的设备里有就带上记着的公钥和重连凭证；连上后记进我的设备（不改记着的画质）
 */
export function openTerminal(code: string, opts: OpenOptions = {}): void {
  const saved = store.get().devices.find((d) => d.code === code);
  const t = new TerminalSession(api, code, {
    hostKey: saved?.hostKey ?? null,
    resume: saved?.resume ?? null,
    pairing: opts.pairing ?? null,
  });
  t.onConnected = (info) =>
    setDevices(
      devices.remember(
        store.get().devices,
        { code, name: info.hostName, os: info.hostOs, resume: info.resume, quality: null, hostKey: info.hostKey },
        Date.now(),
      ),
    );
  if (OS === "win" && api.terminalWindow) {
    const name = saved ? devices.deviceTitle(saved) : devices.fmtCode(code);
    void openTerminalWindow(t, tr("terminal.tab", { name }), api.terminalWindow);
    return;
  }
  t.onChange = store.terminalChanged;
  t.onPairing = (reason) => store.terminalNeedsPairing(t.id, reason);
  t.onTooLarge = () => store.showToast({ kind: "terminalInputTooLarge" });
  store.addTerminal(t);
}

async function openTerminalWindow(
  windowSession: TerminalSession,
  title: string,
  window: NonNullable<typeof api.terminalWindow>,
) {
  const id = windowSession.id;
  const output = (data: string) => window.write(id, { kind: "output", data });
  windowSession.onOutput = output;
  windowSession.onTooLarge = () => output(`\r\n${tr("terminal.tooLarge")}\r\n`);
  windowSession.onChange = () => {
    const state = windowSession.state;
    if (state.kind === "closed" && PAIRING_PROBLEMS.has(state.reason.kind)) {
      store.showTerminalPairing(windowSession.code, state.reason);
      window.write(id, { kind: "finish", message: null });
    } else if (state.kind === "closed" || state.kind === "exited") {
      const reason = state.kind === "closed" ? problemText(state.reason) : tr("terminal.exited", { code: state.code });
      window.write(id, { kind: "finish", message: `\r\n${reason}\r\n${tr("terminal.pressEnter")}` });
    }
  };
  let ready = false;
  store.changeTerminalWindows(1);
  try {
    await window.open(id, title, tr("terminal.connecting"), (event) => {
      switch (event.kind) {
        case "ready":
          ready = true;
          void windowSession.open(event.cols, event.rows);
          break;
        case "resize":
          windowSession.resize(event.cols, event.rows);
          break;
        case "input":
          windowSession.input(event.data);
          break;
      }
    });
  } catch (error) {
    if (!ready) store.showToast({ kind: "error", error });
  } finally {
    windowSession.dispose();
    store.changeTerminalWindows(-1);
  }
}

/** 关闭新建连接标签（正在连接就放弃） */
export function closeDraft() {
  const st = store.get();
  if (!st.draft || st.sessions.length + st.terminals.length === 0) return;
  pending = null;
  store.closeDraft();
}

/** 关闭标签：会话、终端标签 = 断开连接，新建连接标签 = 放弃输入 */
export function closeTab(view: string) {
  if (view === "new") closeDraft();
  else if (store.get().terminals.some((t) => t.id === view)) store.removeTerminal(view);
  else if (view !== "grid") store.remove(view);
}

/** 重新打开最近关闭的会话（Ctrl+Shift+T） */
export function reopenLast() {
  const r = store.get().recent[0];
  if (!r) return;
  store.newTab();
  void openSession(r.code, r.settings);
}

// ── 我的设备 ──

/** 读出保存的设备（打开控制台时） */
export async function loadDevices() {
  const list = await api.loadDevices().catch((e) => {
    console.warn("can't load the saved devices", e);
    return null;
  });
  // 读的时候控制台里可能已经记下了新连上的（很少见）：合在一起
  const now = store.get().devices;
  const merged = list ? devices.sortDevices([...now, ...list.filter((d) => !now.some((x) => x.code === d.code))]) : now;
  store.setDevices(merged.slice(0, devices.MAX_DEVICES), list !== null);
  if (list && now.length > 0) saveDevices();
}

/** 保存：一次只存一份，存的时候取最新的列表（连续几次变化只存最后一次，也不会旧的盖掉新的） */
let saving: Promise<void> = Promise.resolve();
let dirty = false;
/** 还没存完的次数 */
let unsaved = 0;

function saveDevices() {
  if (!store.get().devicesSaved) return;
  dirty = true;
  unsaved++;
  saving = saving.then(async () => {
    try {
      if (!dirty) return;
      dirty = false;
      await api.saveDevices(store.get().devices).catch((e) => console.warn("can't save the devices", e));
    } finally {
      unsaved--;
    }
  });
}

function setDevices(list: SavedDevice[]) {
  if (list === store.get().devices) return;
  store.setDevices(list);
  saveDevices();
}

/** 连上了：记下这台电脑（名字、系统、重连凭证、画质、鼠标模式、时间） */
export function rememberSession(s: RemoteSession) {
  const seen = {
    code: s.code,
    name: s.hostName,
    os: s.hostOs,
    resume: s.resumeToken,
    quality: s.settings,
    hostKey: s.hostKey,
    mouse: s.mouseMode,
    swapCtrlCommand: s.swapCtrlCommand,
  };
  setDevices(devices.remember(store.get().devices, seen, Date.now()));
}

/** 画质改了：下次用同样的画质连（只更新已经记下的） */
function rememberQuality(s: RemoteSession) {
  setDevices(devices.patchDevice(store.get().devices, s.code, { quality: s.settings }));
}

/** 输入偏好按设备记住（只更新已经记下的） */
function rememberInputSettings(s: RemoteSession) {
  setDevices(devices.patchDevice(store.get().devices, s.code, { mouse: s.mouseMode, swapCtrlCommand: s.swapCtrlCommand }));
}

export const renameDevice = (code: string, name: string) =>
  setDevices(devices.renameDevice(store.get().devices, code, name));
export const forgetDevice = (code: string) => setDevices(devices.forgetDevice(store.get().devices, code));
export const restoreDevice = (d: SavedDevice) => setDevices(devices.restoreDevice(store.get().devices, d));

/** 等正在保存的存完（关闭控制台之前） */
const devicesSaved = () => Promise.race([saving, new Promise((r) => setTimeout(r, 1500))]);

/** 键盘回到当前会话的远程画面（关掉主菜单之后等） */
export function focusActive() {
  const st = store.get();
  st.sessions.find((s) => s.id === st.view)?.focus();
}

/** 新建连接标签：清空输入 */
export function resetDraft() {
  store.patchDraft(emptyDraft());
}

// ── 关闭控制台 / 切换为被控端 ──

const activeSessions = () => activeCount(store.get());

/**
 * 窗口要关闭了（标题栏的关闭按钮、任务栏、Alt+F4、macOS 的红灯，见 App 里的 onCloseRequested）：
 * 关闭控制台 = 断开所有会话、回到被控端模式，有会话时先问一下。返回 true 表示直接关
 */
export function allowClose(): boolean {
  const n = activeSessions();
  if (n > 0) {
    store.setConfirm({ kind: "close", sessions: n });
    return false;
  }
  // 我的设备还没存完：存完再关
  if (unsaved > 0) {
    void devicesSaved().then(() => api.frame?.destroy());
    return false;
  }
  return true;
}

/** 切换为被控端（关闭控制台）。有会话时先问一下 */
export function requestToHost() {
  const n = activeSessions();
  if (n === 0) return void quit("toHost");
  store.setConfirm({ kind: "toHost", sessions: n });
}

/** 用户确认之后 */
export async function quit(kind: "close" | "toHost") {
  store.setConfirm(null);
  await devicesSaved();
  if (kind === "toHost" || !api.frame) await api.switchToHost();
  else await api.frame.destroy();
}

// ── 全屏 ──

// Keyboard Lock API：全屏时捕获 Win、Alt+Tab 等系统快捷键并发送给远端
type KeyboardLock = { lock?: (codes?: string[]) => Promise<void>; unlock?: () => void };
const keyboardApi = () => (navigator as Navigator & { keyboard?: KeyboardLock }).keyboard;

// macOS 桌面版只用窗口全屏：WKWebView 不支持键盘锁定，网页全屏没有用处，
// 而且 WebKit 会把网页挪进它自己的全屏窗口，再加上窗口全屏就成了两个全屏空间
const WEB_FULLSCREEN = !(api.frame && OS === "mac");

/** 进入 / 退出全屏（网页全屏 + 键盘锁定 + 窗口全屏）。可以重复调用 */
export async function applyFullscreen(on: boolean) {
  if (WEB_FULLSCREEN && on) {
    // 先进入网页全屏（Keyboard Lock 的前提），再让窗口全屏
    if (!document.fullscreenElement) await document.documentElement.requestFullscreen?.().catch(() => {});
    await keyboardApi()?.lock?.().catch(() => {});
  } else if (WEB_FULLSCREEN) {
    keyboardApi()?.unlock?.();
    if (document.fullscreenElement) await document.exitFullscreen().catch(() => {});
  }
  await api.setWindowFullscreen(on).catch(() => {});
}

export async function toggleFullscreen() {
  const next = !store.get().immersive;
  store.setImmersive(next);
  await applyFullscreen(next);
}

