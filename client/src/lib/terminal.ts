// 终端会话：连上对方的 PowerShell，不要画面和声音（见 ConnectOptions.terminal）。界面在 TerminalView
import { PAIRING_PROBLEMS, toProblem, type Backend, type Problem, type ResumeToken, type SessionEvent, type SessionInfo } from "./api";
import { DEFAULT_PRESET, presetSettings } from "./presets";

export type TerminalState =
  | { kind: "connecting" }
  | { kind: "open" }
  | { kind: "exited"; code: number }
  | { kind: "closed"; reason: Problem };

/** 一次输入（粘贴）最多这么多字节（UTF-8），和 airhand_link::controller::MAX_TERMINAL_INPUT 一致 */
const MAX_INPUT = 1 << 20;

/** 改窗口大小时最后一次改完这么久才告诉对方 */
const RESIZE_MS = 100;

let nextId = 1;

export class TerminalSession {
  readonly id = `term-${nextId++}`;
  hostName = "";
  state: TerminalState = { kind: "connecting" };
  onOutput: (data: string) => void = () => {};
  onChange: () => void = () => {};
  onConnected: (info: SessionInfo) => void = () => {};
  /** 连不上是因为要配对码（或者对方的身份变了）：交给新建连接页输入 */
  onPairing: (reason: Problem) => void = () => {};
  /** 一次输入超过 MAX_INPUT，没有发送 */
  onTooLarge: () => void = () => {};

  private sid: number | null = null;
  private disposed = false;
  /** 第几次 open：重新连接后，上一次连接迟到的事件和回复不算 */
  private gen = 0;
  private size = { cols: 0, rows: 0 };
  /** 对方现在知道的行列数 */
  private sent = { cols: 0, rows: 0 };
  private resizeTimer: ReturnType<typeof setTimeout> | undefined;

  readonly code: string;
  private readonly backend: Backend;
  private readonly opts: { hostKey: string | null; resume: ResumeToken | null; pairing: string | null };

  constructor(
    backend: Backend,
    code: string,
    opts: { hostKey: string | null; resume: ResumeToken | null; pairing: string | null },
  ) {
    this.backend = backend;
    this.code = code;
    this.opts = opts;
  }

  /** 连接；退出或断开后再调用就是重新连接 */
  async open(cols: number, rows: number): Promise<void> {
    const gen = ++this.gen;
    // 已退出的连接可能还没断（对方的 Bye 还在路上）：先断开
    if (this.sid !== null && this.state.kind !== "closed") void this.backend.command({ cmd: "disconnect", sid: this.sid });
    this.sid = null;
    this.size = { cols, rows };
    this.sent = { cols, rows };
    if (this.state.kind !== "connecting") this.setState({ kind: "connecting" });
    try {
      const info = await this.backend.connect(
        this.code,
        {
          ...this.opts,
          settings: presetSettings(DEFAULT_PRESET, "h264"),
          audio: false,
          terminal: { cols, rows },
        },
        null,
        (ev) => !this.disposed && gen === this.gen && this.event(ev),
        false,
      );
      if (this.disposed || gen !== this.gen) return void this.backend.command({ cmd: "disconnect", sid: info.sid });
      this.sid = info.sid;
      if (!this.hostName) this.hostName = info.hostName;
      this.onConnected(info);
      this.onChange();
    } catch (e) {
      if (this.disposed || gen !== this.gen || this.state.kind === "exited") return;
      const reason = toProblem(e);
      this.setState({ kind: "closed", reason });
      if (PAIRING_PROBLEMS.has(reason.kind)) this.onPairing(reason);
    }
  }

  input(data: string) {
    if (this.state.kind !== "open" || this.sid === null) return;
    // 太大的整条拒绝：控制端服务也会拒绝，但没有回复；再大还会撑断和控制端服务的连接
    if (data.length > MAX_INPUT || (data.length * 3 > MAX_INPUT && new TextEncoder().encode(data).length > MAX_INPUT)) {
      return this.onTooLarge();
    }
    void this.backend.command({ cmd: "terminalInput", sid: this.sid, data });
  }

  resize(cols: number, rows: number) {
    this.size = { cols, rows };
    clearTimeout(this.resizeTimer);
    this.resizeTimer = setTimeout(() => this.sendSize(), RESIZE_MS);
  }

  dispose() {
    if (this.disposed) return;
    this.disposed = true;
    clearTimeout(this.resizeTimer);
    if (this.sid !== null) void this.backend.command({ cmd: "disconnect", sid: this.sid });
  }

  private sendSize() {
    if (this.state.kind !== "open" || this.sid === null) return;
    const { cols, rows } = this.size;
    if (cols === this.sent.cols && rows === this.sent.rows) return;
    this.sent = { cols, rows };
    void this.backend.command({ cmd: "terminalResize", sid: this.sid, cols, rows });
  }

  private event(ev: SessionEvent) {
    switch (ev.type) {
      case "terminalOpened":
        this.hostName = ev.hostname;
        this.setState({ kind: "open" });
        // 连接期间窗口大小变过：补发
        this.sendSize();
        break;
      case "terminalOutput":
        this.onOutput(ev.data);
        break;
      case "terminalExited":
        this.setState({ kind: "exited", code: ev.code });
        break;
      case "closed":
        if (this.state.kind !== "exited") this.setState({ kind: "closed", reason: ev.reason });
        break;
    }
  }

  private setState(state: TerminalState) {
    this.state = state;
    this.onChange();
  }
}
