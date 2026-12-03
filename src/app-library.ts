export type AppLibraryFilter = "recent" | "all" | "ignored" | "uncategorized";

type LibraryRule = {
  executable: string;
  displayName: string;
  categoryId?: number | null;
  ignored: boolean;
  lastUsedAt: number | null;
  totalSeconds: number;
};

/** Today and the previous 89 local calendar days, not 90 fixed 24-hour blocks. */
export const recentAppCutoff = (now = Date.now()) => {
  const cutoff = new Date(now);
  cutoff.setHours(0, 0, 0, 0);
  cutoff.setDate(cutoff.getDate() - 89);
  return cutoff.getTime();
};

export const filterAppRules = <T extends LibraryRule>(
  rules: T[],
  filter: AppLibraryFilter,
  query: string,
  now = Date.now(),
): T[] => {
  const search = query.trim().toLocaleLowerCase();
  const cutoff = recentAppCutoff(now);
  return rules
    .filter((rule) => {
      // Searching the full library means a dormant/ignored app is never lost
      // behind the default view. The UI explicitly labels this behavior.
      if (search)
        return `${rule.displayName}\n${rule.executable}`
          .toLocaleLowerCase()
          .includes(search);
      if (filter === "ignored") return rule.ignored;
      if (filter === "uncategorized")
        return !rule.ignored && rule.categoryId == null;
      if (filter === "recent")
        return !rule.ignored && rule.lastUsedAt !== null && rule.lastUsedAt >= cutoff;
      return true;
    })
    .sort(
      (a, b) =>
        (b.lastUsedAt ?? -Infinity) - (a.lastUsedAt ?? -Infinity) ||
        b.totalSeconds - a.totalSeconds ||
        a.displayName.localeCompare(b.displayName, "zh-CN") ||
        a.executable.localeCompare(b.executable),
    );
};

export const formatLastUsed = (timestamp: number | null, now = Date.now()) => {
  if (timestamp === null) return "无使用记录";
  const used = new Date(timestamp);
  const current = new Date(now);
  const civilDay = (date: Date) =>
    Date.UTC(date.getFullYear(), date.getMonth(), date.getDate());
  const days = Math.round((civilDay(current) - civilDay(used)) / 86_400_000);
  if (days === 0) return "今天";
  if (days === 1) return "昨天";
  if (days > 1 && days < 30) return `${days}天前`;
  return `${used.getFullYear()}/${used.getMonth() + 1}/${used.getDate()}`;
};
