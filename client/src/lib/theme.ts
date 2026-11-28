// 界面主题：默认极光深色（aurora）、白色浅色（light）、纯黑深色（black）。
// 桌面版保存在 config.toml 的 theme 里（打开控制台时通过 window.__AIRHAND_THEME__ 注入），
// 网页版保存在 localStorage 里；同时作用于主窗口和弹出窗口。

export type Theme = "aurora" | "light" | "black";

export const THEMES: readonly Theme[] = ["aurora", "light", "black"];

export const THEME_KEY = "airhand.theme";

export function normalizeTheme(value: string | null | undefined): Theme {
  return THEMES.find((t) => t === value) ?? "aurora";
}

export function loadTheme(storage: Pick<Storage, "getItem"> | undefined = globalThis.localStorage): Theme {
  try {
    return normalizeTheme(storage?.getItem(THEME_KEY));
  } catch {
    return "aurora";
  }
}

/** 初始主题：桌面版优先读取由 Rust 注入的 config.toml 设置，否则回退到 localStorage */
export function initialTheme(): Theme {
  const injected = (globalThis as { __AIRHAND_THEME__?: unknown }).__AIRHAND_THEME__;
  if (typeof injected === "string" && THEMES.includes(injected as Theme)) return injected as Theme;
  return loadTheme();
}

export function saveTheme(theme: Theme, storage: Pick<Storage, "setItem"> | undefined = globalThis.localStorage) {
  try {
    storage?.setItem(THEME_KEY, theme);
  } catch {
    // 浏览器禁用存储时只在当前页面生效
  }
}

export function applyThemeToDoc(doc: Document | undefined, theme: Theme) {
  if (!doc) return;
  const scheme = theme === "light" ? "light" : "dark";
  doc.documentElement.dataset.theme = theme;
  doc.documentElement.style.colorScheme = scheme;
  const meta = doc.querySelector('meta[name="color-scheme"]');
  if (meta) meta.setAttribute("content", scheme);
}
