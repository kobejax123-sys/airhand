// 远程终端里的文字处理（见 terminal.ts）：不依赖 xterm，单独测试。

/**
 * 在 `at` 附近切开一段文字的位置：不把一个字符的代理对拆开（拆开的半个 JSON 里是孤立的代理，Rust 那边解不了，
 * 整条输入就丢了）。`at` 超过长度时是整段
 */
export function cut(s: string, at: number): number {
  if (at >= s.length) return s.length;
  if (at <= 0) return 0;
  const c = s.charCodeAt(at - 1);
  return c >= 0xd800 && c <= 0xdbff ? at - 1 : at;
}

/** 把一段输入按最多 `max` 个 UTF-16 单元切成几条（不拆开代理对） */
export function chunks(s: string, max: number): string[] {
  const out: string[] = [];
  for (let i = 0; i < s.length; ) {
    let end = cut(s, i + max);
    // `max` 是 1、又正好碰到代理对：至少整个字符一起发
    if (end <= i) end = Math.min(s.length, i + 2);
    out.push(s.slice(i, end));
    i = end;
  }
  return out;
}

/**
 * 独立窗口的输入里有没有按下 Alt+V。本机控制台按终端里的程序打开的模式编码：
 * * 平时是 `ESC v`；
 * * win32-input-mode：`ESC [ 键码 ; 扫描码 ; 字符 ; 按下 ; 修饰键 ; 次数 _`；
 * * kitty 键盘协议（Windows Terminal 1.25 起，Codex、Claude Code 会打开）：`ESC [ 字符 ; 修饰键 u`，
 *   字符后面可能有 `:别的键码`，修饰键后面可能有 `:事件`（1 是按下）和 `;文字`
 */
export function hasAltV(data: string): boolean {
  if (data.includes("\x1bv")) return true;
  for (const m of data.matchAll(/\x1b\[86;\d*;\d*;1;(\d+);\d*_/g)) {
    const mods = Number(m[1]);
    // 0x03：左右 Alt；0x1c：左右 Ctrl、Shift
    if (mods & 0x03 && !(mods & 0x1c)) return true;
  }
  for (const m of data.matchAll(/\x1b\[118(?::\d*)*;(\d+)(?::1)?(?:;[\d:]*)?u/g)) {
    // 值是修饰键加一。2：Alt；0xc0：Caps Lock、Num Lock，不管
    if (((Number(m[1]) - 1) & ~0xc0) === 2) return true;
  }
  return false;
}
