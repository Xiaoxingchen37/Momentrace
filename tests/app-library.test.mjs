import assert from "node:assert/strict";
import test from "node:test";
import { filterAppRules, formatLastUsed, recentAppCutoff } from "../src/app-library.ts";

const now = new Date(2026, 11, 2, 12).getTime();
const cutoff = recentAppCutoff(now);
const rule = (executable, patch = {}) => ({
  executable,
  displayName: executable,
  categoryId: null,
  ignored: false,
  lastUsedAt: now,
  totalSeconds: 10,
  ...patch,
});
const rules = [
  rule("recent.exe"),
  rule("edge.exe", { lastUsedAt: cutoff }),
  rule("old.exe", { lastUsedAt: cutoff - 1 }),
  rule("ignored.exe", { ignored: true }),
  rule("empty.exe", { lastUsedAt: null, totalSeconds: 0 }),
  rule("classified.exe", { categoryId: 1, lastUsedAt: now - 1 }),
];
const names = (items) => items.map((item) => item.executable);

test("recent view uses inclusive local calendar cutoff and excludes ignored/unused apps", () => {
  assert.deepEqual(names(filterAppRules(rules, "recent", "", now)), ["recent.exe", "classified.exe", "edge.exe"]);
  const expected = new Date(2026, 11, 2);
  expected.setDate(expected.getDate() - 89);
  assert.equal(cutoff, expected.getTime());
});
test("all, ignored and uncategorized retain distinct meanings", () => {
  assert.equal(filterAppRules(rules, "all", "", now).length, 6);
  assert.deepEqual(names(filterAppRules(rules, "ignored", "", now)), ["ignored.exe"]);
  assert.deepEqual(new Set(names(filterAppRules(rules, "uncategorized", "", now))), new Set(["recent.exe", "edge.exe", "old.exe", "empty.exe"]));
});
test("search always finds dormant/ignored apps across the full library and matches custom names", () => {
  assert.deepEqual(names(filterAppRules(rules, "recent", " OLD.EXE ", now)), ["old.exe"]);
  assert.deepEqual(names(filterAppRules(rules, "uncategorized", "ignored", now)), ["ignored.exe"]);
  assert.equal(filterAppRules([rule("editor.exe", { displayName: "我的编辑器" })], "recent", "编辑器", now).length, 1);
  assert.deepEqual(filterAppRules(rules, "all", "missing", now), []);
});
test("deleted histories disappear from recent but remain searchable with preferences intact", () => {
  const deleted = rule("deleted.exe", { lastUsedAt: null, totalSeconds: 0, categoryId: 7 });
  assert.equal(filterAppRules([deleted], "recent", "", now).length, 0);
  assert.equal(filterAppRules([deleted], "recent", "deleted", now)[0].categoryId, 7);
});
test("sorting is deterministic, recent first, and never mutates the source array", () => {
  const source = [rule("b.exe", { lastUsedAt: null, totalSeconds: 0 }), rule("a.exe", { lastUsedAt: null, totalSeconds: 0 }), rule("top.exe")];
  assert.deepEqual(names(filterAppRules(source, "all", "", now)), ["top.exe", "a.exe", "b.exe"]);
  assert.deepEqual(names(source), ["b.exe", "a.exe", "top.exe"]);
});
test("last-used labels use calendar days, not elapsed hours", () => {
  assert.equal(formatLastUsed(null, now), "无使用记录");
  assert.equal(formatLastUsed(now, now), "今天");
  assert.equal(formatLastUsed(new Date(2026, 11, 1, 23, 59).getTime(), now), "昨天");
  assert.equal(formatLastUsed(new Date(2026, 10, 29).getTime(), now), "3天前");
  assert.equal(formatLastUsed(new Date(2026, 6, 1).getTime(), now), "2026/7/1");
});
