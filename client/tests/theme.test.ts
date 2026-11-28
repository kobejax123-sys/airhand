import assert from "node:assert/strict";
import { test } from "node:test";
import { applyThemeToDoc, loadTheme, normalizeTheme, saveTheme, THEME_KEY } from "../src/lib/theme.ts";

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
