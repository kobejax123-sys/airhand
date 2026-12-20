// 终端会话（terminal.ts）和终端标签（store.ts）
import assert from "node:assert/strict";
import { test } from "node:test";
import fs from "node:fs";
import vm from "node:vm";
import { stripTypeScriptTypes } from "node:module";

/** 去掉 import / export 和类型，放进沙箱里跑 */
function load(file: string, sandbox: object, exports: string[]) {
  const source = fs.readFileSync(new URL(`../src/lib/${file}`, import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "")
    + exports.map((e) => `\nglobalThis.${e} = ${e};`).join("");
  vm.runInNewContext(js, sandbox);
}

const plain = (v: unknown) => JSON.parse(JSON.stringify(v));
const tick = () => new Promise((r) => setTimeout(r, 0));

/** 假的 Backend：记下 connect 和命令；connect 按 fail 决定成功还是抛出 */
function terminalHarness(fail?: unknown) {
  const connects: any[] = [];
  const commands: any[] = [];
  const timers: { fn: () => void; ms: number; live: boolean }[] = [];
  let onEvent: (ev: any) => void = () => {};
  const backend = {
    connect: async (code: string, opts: any, view: any, cb: any, clipboard: boolean) => {
      connects.push({ code, opts, view, clipboard });
      onEvent = cb;
      if (fail) throw fail;
      return { sid: 7, hostName: "pc", resume: [1], hostKey: "k", safetyCode: "1", pairing: null };
    },
    command: async (c: any) => void commands.push(c),
  };
  const sandbox: any = {
    console,
    TextEncoder,
    toProblem: (e: any) => e,
    PAIRING_PROBLEMS: new Set(["pairingRequired", "pairingFailed", "pairingUnavailable", "hostKeyChanged"]),
    presetSettings: () => ({ fps: 30, bitrateKbps: 1000, maxShort: 0, adaptive: true, codec: "h264" }),
    DEFAULT_PRESET: "balanced",
    setTimeout: (fn: () => void, ms: number) => {
      const t = { fn, ms, live: true };
      timers.push(t);
      return t;
    },
    clearTimeout: (t: any) => {
      if (t) t.live = false;
    },
  };
  load("terminal.ts", sandbox, ["TerminalSession"]);
  const term = new sandbox.TerminalSession(backend, "123456", { hostKey: null, resume: null, pairing: null });
  const fire = () => {
    for (const t of timers.splice(0)) if (t.live) t.fn();
  };
  return { term, connects, commands, timers, fire, emit: (ev: any) => onEvent(ev) };
}

test("open 发带 terminal 的 connect，不绑定画面", async () => {
  const h = terminalHarness();
  assert.match(h.term.id, /^term-/);
  assert.equal(h.term.state.kind, "connecting");
  await h.term.open(80, 24);
  assert.equal(h.connects.length, 1);
  assert.equal(h.connects[0].code, "123456");
  assert.deepEqual(plain(h.connects[0].opts.terminal), { cols: 80, rows: 24 });
  assert.equal(h.connects[0].view, null);
  assert.equal(h.connects[0].clipboard, false);
});

test("terminalOpened 后进入 open，输入发 terminalInput", async () => {
  const h = terminalHarness();
  let output = "";
  h.term.onOutput = (d: string) => (output += d);
  await h.term.open(80, 24);
  h.term.input("ignored");
  assert.equal(h.commands.length, 0);
  h.emit({ type: "terminalOpened", hostname: "office-pc", os: "windows", version: "0.4.6" });
  assert.equal(h.term.state.kind, "open");
  assert.equal(h.term.hostName, "office-pc");
  h.term.input("dir\r");
  assert.deepEqual(plain(h.commands), [{ cmd: "terminalInput", sid: 7, data: "dir\r" }]);
  h.emit({ type: "terminalOutput", data: "PS C:\\> " });
  assert.equal(output, "PS C:\\> ");
});

test("改大小防抖 100 ms，只发最后一次", async () => {
  const h = terminalHarness();
  await h.term.open(80, 24);
  h.emit({ type: "terminalOpened", hostname: "pc", os: "windows", version: "0.4.6" });
  h.term.resize(100, 30);
  h.term.resize(110, 32);
  h.term.resize(120, 40);
  assert.equal(h.commands.length, 0);
  assert.ok(h.timers.every((t) => t.ms === 100));
  h.fire();
  assert.deepEqual(plain(h.commands), [{ cmd: "terminalResize", sid: 7, cols: 120, rows: 40 }]);
});

test("terminalExited 之后的 closed 不覆盖退出码", async () => {
  const h = terminalHarness();
  await h.term.open(80, 24);
  h.emit({ type: "terminalOpened", hostname: "pc", os: "windows", version: "0.4.6" });
  h.emit({ type: "terminalExited", code: 0 });
  h.emit({ type: "closed", reason: { kind: "remoteClosed" }, retry: false });
  assert.deepEqual(plain(h.term.state), { kind: "exited", code: 0 });
  h.term.input("x");
  assert.equal(h.commands.length, 0);
});

test("connect 失败进入 closed 并带原因", async () => {
  const h = terminalHarness({ kind: "terminalDisabled" });
  await h.term.open(80, 24);
  assert.equal(h.term.state.kind, "closed");
  assert.equal(h.term.state.reason.kind, "terminalDisabled");
});

test("connect 因配对失败时交给新建连接页输入配对码", async () => {
  const h = terminalHarness({ kind: "pairingRequired" });
  const asked: any[] = [];
  h.term.onPairing = (p: any) => asked.push(p);
  await h.term.open(80, 24);
  assert.deepEqual(plain(asked), [{ kind: "pairingRequired" }]);

  const other = terminalHarness({ kind: "terminalDisabled" });
  let called = false;
  other.term.onPairing = () => (called = true);
  await other.term.open(80, 24);
  assert.equal(called, false);
  assert.equal(other.term.state.reason.kind, "terminalDisabled");
});

test("超过 1 MiB 的输入不发送并提示", async () => {
  const h = terminalHarness();
  let rejected = 0;
  h.term.onTooLarge = () => rejected++;
  await h.term.open(80, 24);
  h.emit({ type: "terminalOpened", hostname: "pc", os: "windows", version: "0.4.6" });
  h.term.input("x".repeat(1 << 20));
  assert.equal(h.commands.length, 1);
  h.term.input("x".repeat((1 << 20) + 1));
  // 字符数不到 1 MiB、UTF-8 字节数超过
  h.term.input("汉".repeat(400_000));
  assert.equal(h.commands.length, 1);
  assert.equal(rejected, 2);
});

/** 在沙箱里载入 store.ts，界面和保存相关的依赖换成空的 */
function storeHarness() {
  const sandbox: any = {
    console,
    useCallback: (f: unknown) => f,
    useSyncExternalStore: () => undefined,
    api: {},
    fmtCode: (c: string) => c,
    ENHANCE_KEY: "e",
    initialEnhance: () => "off",
    KEEP_RESOLUTION_KEY: "k",
    initialKeepResolution: () => false,
    syncPopoutThemes: () => {},
    DEFAULT_PRESET: "balanced",
    applyThemeToDoc: () => {},
    initialTheme: () => "aurora",
    saveTheme: () => {},
    setTimeout,
    clearTimeout,
  };
  load("store.ts", sandbox, ["store", "tabOrder", "activeCount"]);
  const session = (id: string) => ({
    id, code: id, hostName: id, settings: {}, disposed: false, state: "live",
    dispose() { this.disposed = true; }, setVisible() {}, setForeground() {},
  });
  const terminal = (id: string, kind = "open") => ({
    id, code: "123456", state: { kind }, disposed: false, dispose() { this.disposed = true; },
  });
  return { store: sandbox.store, tabOrder: sandbox.tabOrder, activeCount: sandbox.activeCount, session, terminal };
}

test("终端标签排在会话之后、新建标签之前，关闭后切到相邻标签", () => {
  const { store, tabOrder, session, terminal } = storeHarness();
  store.add(session("s1"));
  const t1 = terminal("term-1");
  const t2 = terminal("term-2");
  store.addTerminal(t1);
  assert.equal(store.get().view, "term-1");
  store.addTerminal(t2);
  store.newTab();
  assert.deepEqual(plain(tabOrder()), ["s1", "term-1", "term-2", "new"]);
  store.setView("term-1");
  store.removeTerminal("term-1");
  assert.ok(t1.disposed);
  assert.equal(store.get().view, "term-2");
  store.removeTerminal("term-2");
  assert.equal(store.get().view, "new");
  assert.deepEqual(plain(tabOrder()), ["s1", "new"]);
});

test("只开着终端时可以关闭新建标签，关掉最后一个终端后新建标签回来", () => {
  const { store, tabOrder, terminal } = storeHarness();
  store.addTerminal(terminal("term-1"));
  store.newTab();
  store.closeDraft();
  assert.equal(store.get().draft, null);
  assert.equal(store.get().view, "term-1");
  assert.deepEqual(plain(tabOrder()), ["term-1"]);
  store.removeTerminal("term-1");
  assert.equal(store.get().view, "new");
  assert.deepEqual(plain(tabOrder()), ["new"]);
});

test("配对失败的终端标签换回填好控制码的新建连接页", () => {
  const { store, tabOrder, session, terminal } = storeHarness();
  store.add(session("s1"));
  const t = terminal("term-1");
  store.addTerminal(t);
  store.terminalNeedsPairing("term-1", { kind: "pairingRequired" });
  assert.ok(t.disposed);
  assert.deepEqual(plain(tabOrder()), ["s1", "new"]);
  const st = store.get();
  assert.equal(st.view, "new");
  assert.equal(st.draft.digits.join(""), "123456");
  assert.equal(st.draft.error.kind, "pairingRequired");
});

test("关闭控制台前的确认把连接中和已打开的终端算进去", () => {
  const { store, activeCount, terminal } = storeHarness();
  store.addTerminal(terminal("term-1", "open"));
  store.addTerminal(terminal("term-2", "connecting"));
  store.addTerminal(terminal("term-3", "exited"));
  store.addTerminal(terminal("term-4", "closed"));
  assert.equal(activeCount(store.get()), 2);
});
