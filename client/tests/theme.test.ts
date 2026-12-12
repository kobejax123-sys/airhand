import assert from "node:assert/strict";
import { test } from "node:test";
import { initialEnhance, loadEnhance, normalizeEnhance } from "../src/lib/enhance.ts";
import { initialKeepResolution, loadKeepResolution } from "../src/lib/fit.ts";
import { applyThemeToDoc, initialTheme, loadTheme, normalizeTheme, saveTheme, THEME_KEY } from "../src/lib/theme.ts";

test("normalizeTheme 遇到无效值时回退到默认极光主题", () => {
  assert.equal(normalizeTheme("aurora"), "aurora");
  assert.equal(normalizeTheme("light"), "light");
  assert.equal(normalizeTheme("black"), "black");
  assert.equal(normalizeTheme("unknown"), "aurora");
  assert.equal(normalizeTheme(null), "aurora");
  assert.equal(normalizeTheme(undefined), "aurora");
});

test("loadTheme / saveTheme 从 localStorage 读写并容错异常", () => {
  const map = new Map<string, string>();
  const storage = {
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => void map.set(k, v),
  };
  assert.equal(loadTheme(storage), "aurora");
  saveTheme("light", storage);
  assert.equal(map.get(THEME_KEY), "light");
  assert.equal(loadTheme(storage), "light");
  saveTheme("black", storage);
  assert.equal(loadTheme(storage), "black");

  const broken = {
    getItem: () => { throw new Error("blocked"); },
    setItem: () => { throw new Error("blocked"); },
  };
  assert.equal(loadTheme(broken), "aurora");
  assert.doesNotThrow(() => saveTheme("light", broken));
});

test("applyThemeToDoc 同步设置 data-theme、colorScheme 和 meta 标签", () => {
  let metaContent = "dark";
  const doc = {
    documentElement: {
      dataset: {} as Record<string, string>,
      style: { colorScheme: "" },
    },
    querySelector: (sel: string) =>
      sel === 'meta[name="color-scheme"]'
        ? { setAttribute: (_name: string, val: string) => { metaContent = val; } }
        : null,
  } as unknown as Document;

  applyThemeToDoc(doc, "light");
  assert.equal(doc.documentElement.dataset.theme, "light");
  assert.equal(doc.documentElement.style.colorScheme, "light");
  assert.equal(metaContent, "light");

  applyThemeToDoc(doc, "black");
  assert.equal(doc.documentElement.dataset.theme, "black");
  assert.equal(doc.documentElement.style.colorScheme, "dark");
  assert.equal(metaContent, "dark");

  applyThemeToDoc(doc, "aurora");
  assert.equal(doc.documentElement.dataset.theme, "aurora");
  assert.equal(doc.documentElement.style.colorScheme, "dark");
  assert.equal(metaContent, "dark");
});

test("initialTheme 优先读取桌面端注入的主题，无注入或无效值时回退", () => {
  const g = globalThis as { __AIRHAND_THEME__?: unknown };
  const prev = g.__AIRHAND_THEME__;
  try {
    g.__AIRHAND_THEME__ = "black";
    assert.equal(initialTheme(), "black");
    g.__AIRHAND_THEME__ = "light";
    assert.equal(initialTheme(), "light");
    g.__AIRHAND_THEME__ = "invalid";
    assert.equal(initialTheme(), "aurora");
    delete g.__AIRHAND_THEME__;
    assert.equal(initialTheme(), "aurora");
  } finally {
    if (prev === undefined) delete g.__AIRHAND_THEME__;
    else g.__AIRHAND_THEME__ = prev;
  }
});

test("initialEnhance 优先读取桌面端注入的增强档位，无注入或无效值时回退", () => {
  assert.equal(normalizeEnhance("invalid"), "off");
  const g = globalThis as { __AIRHAND_ENHANCE__?: unknown };
  const prev = g.__AIRHAND_ENHANCE__;
  try {
    g.__AIRHAND_ENHANCE__ = "medium";
    assert.equal(initialEnhance(), "medium");
    g.__AIRHAND_ENHANCE__ = "high";
    assert.equal(initialEnhance(), "high");
    g.__AIRHAND_ENHANCE__ = "invalid";
    assert.equal(initialEnhance(), "off");
    delete g.__AIRHAND_ENHANCE__;
    assert.equal(initialEnhance(), "off");
    assert.equal(loadEnhance({ getItem: () => "low" }), "low");
  } finally {
    if (prev === undefined) delete g.__AIRHAND_ENHANCE__;
    else g.__AIRHAND_ENHANCE__ = prev;
  }
});

test("initialKeepResolution 优先读取桌面端注入的设置，无注入或无效值时回退", () => {
  const g = globalThis as { __AIRHAND_KEEP_RESOLUTION__?: unknown };
  const prev = g.__AIRHAND_KEEP_RESOLUTION__;
  try {
    g.__AIRHAND_KEEP_RESOLUTION__ = true;
    assert.equal(initialKeepResolution(), true);
    g.__AIRHAND_KEEP_RESOLUTION__ = false;
    assert.equal(initialKeepResolution(), false);
    g.__AIRHAND_KEEP_RESOLUTION__ = "invalid";
    assert.equal(initialKeepResolution(), false);
    delete g.__AIRHAND_KEEP_RESOLUTION__;
    assert.equal(initialKeepResolution(), false);
    assert.equal(loadKeepResolution({ getItem: () => "1" }), true);
    assert.equal(loadKeepResolution({ getItem: () => "0" }), false);
  } finally {
    if (prev === undefined) delete g.__AIRHAND_KEEP_RESOLUTION__;
    else g.__AIRHAND_KEEP_RESOLUTION__ = prev;
  }
});
