import test from "node:test";
import assert from "node:assert/strict";
import {
  createUiTranslator,
  resolveUiLocale,
  UI_LOCALES,
  UI_MESSAGES,
  uiT,
} from "../src/lib/i18n.ts";
import {
  formatExtrasStatusMessage,
  INITIAL_EXTRAS_STATUS,
} from "../src/lib/bootstrapHydration.ts";

const EXPECTED_LOCALES = [
  "en",
  "de",
  "es",
  "fr",
  "it",
  "pl",
  "pt-BR",
  "ru",
  "tr",
  "zh-CN",
  "zh-TW",
];

function extractPlaceholders(str) {
  const found = new Set();
  for (const m of str.matchAll(/\{([a-zA-Z0-9_]+)\}/g)) {
    found.add(m[1]);
  }
  return [...found].sort();
}

test("all 11 locale tags exist and have exact key parity with en", () => {
  assert.deepEqual([...UI_LOCALES], EXPECTED_LOCALES);
  const enKeys = Object.keys(UI_MESSAGES.en).sort();
  assert.ok(enKeys.length > 200, `expected >200 UI keys, got ${enKeys.length}`);

  for (const tag of EXPECTED_LOCALES) {
    assert.ok(UI_MESSAGES[tag], `missing locale dictionary for ${tag}`);
    const keys = Object.keys(UI_MESSAGES[tag]).sort();
    assert.deepEqual(keys, enKeys, `key mismatch for locale ${tag}`);
  }
});

test("zero empty or whitespace-only translations across all 11 locales", () => {
  for (const tag of EXPECTED_LOCALES) {
    for (const [key, val] of Object.entries(UI_MESSAGES[tag])) {
      assert.equal(typeof val, "string", `${tag}.${key} must be a string`);
      assert.ok(val.trim().length > 0, `${tag}.${key} must not be empty or whitespace-only`);
    }
  }
});

test("placeholder variable sets match between en and every other locale", () => {
  for (const [key, enVal] of Object.entries(UI_MESSAGES.en)) {
    const expectedVars = extractPlaceholders(enVal);
    for (const tag of EXPECTED_LOCALES) {
      const actualVars = extractPlaceholders(UI_MESSAGES[tag][key]);
      assert.deepEqual(
        actualVars,
        expectedVars,
        `placeholder mismatch for ${tag}.${key}: expected ${JSON.stringify(expectedVars)}, got ${JSON.stringify(actualVars)}`
      );
    }
  }
});

test("resolveUiLocale handles auto, default, aliases, regional fallbacks, and unknown locales", () => {
  assert.equal(resolveUiLocale("auto", "zh-CN"), "zh-CN");
  assert.equal(resolveUiLocale("auto", "zh-TW"), "zh-TW");
  assert.equal(resolveUiLocale("auto", "zh-Hans"), "zh-CN");
  assert.equal(resolveUiLocale("auto", "zh-Hans-SG"), "zh-CN");
  assert.equal(resolveUiLocale("auto", "zh"), "zh-CN");
  assert.equal(resolveUiLocale("auto", "zh-Hant"), "zh-TW");
  assert.equal(resolveUiLocale("auto", "zh-HK"), "zh-TW");
  assert.equal(resolveUiLocale("auto", "zh-MO"), "zh-TW");
  assert.equal(resolveUiLocale("auto", "pt-BR"), "pt-BR");
  assert.equal(resolveUiLocale("auto", "pt-PT"), "pt-BR");
  assert.equal(resolveUiLocale("auto", "de-AT"), "de");
  assert.equal(resolveUiLocale("default", "fr-CA"), "fr");
  assert.equal(resolveUiLocale("auto", "ja-JP"), "en");
  assert.equal(resolveUiLocale("auto", ""), "en");
  assert.equal(resolveUiLocale("zh-CN", "en-US"), "zh-CN");
  assert.equal(resolveUiLocale("zh-TW", "en-US"), "zh-TW");
});

test("uiT interpolation and live zh-CN spot checks across all major sections", () => {
  assert.equal(uiT("en", "play.playBtn", { profile: "Series X" }), "PLAY (Series X)");
  assert.equal(uiT("zh-CN", "nav.play"), "开始游戏");
  assert.equal(uiT("zh-CN", "nav.graphics"), "图形设置");
  assert.equal(uiT("zh-CN", "nav.controls"), "控制设置");
  assert.equal(uiT("zh-CN", "nav.saves"), "存档与备份");
  assert.equal(uiT("zh-CN", "nav.doctor"), "系统检查");
  assert.equal(uiT("zh-CN", "nav.sdk"), "图形工具");
  assert.equal(uiT("zh-CN", "nav.benchmark"), "基准测试");
  assert.equal(uiT("zh-CN", "play.playBtn", { profile: "Series X" }), "开始游戏 (Series X)");
  assert.equal(uiT("zh-CN", "graphics.title"), "图形设置");
  assert.equal(uiT("zh-CN", "doctor.title"), "系统检查");
  assert.equal(uiT("zh-CN", "sdk.title"), "图形功能与着色器缓存");
  assert.equal(uiT("zh-TW", "nav.play"), "開始遊戲");
  assert.equal(uiT("zh-TW", "nav.benchmark"), "基準測試");

  const zhTranslator = createUiTranslator("zh-CN");
  assert.equal(
    formatExtrasStatusMessage(
      { ...INITIAL_EXTRAS_STATUS, hardware: "loading", sdk: "loading" },
      zhTranslator
    ),
    "正在检查硬件和SDK…"
  );
});
