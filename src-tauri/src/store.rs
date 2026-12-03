use chrono::{Datelike, Days, Local, NaiveDate, TimeZone, Utc};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

const DATABASE_FILENAME: &str = "momentrace.sqlite3";

/// Sessions recorded before an application was marked as ignored stay in the
/// database so the rule can be undone, but no summary may count them. Every
/// aggregate below filters on this, keyed on the `s` alias for the session row.
const NOT_IGNORED: &str = "NOT EXISTS (SELECT 1 FROM app_rules ignore_rule WHERE ignore_rule.executable = s.executable AND ignore_rule.ignored = 1)";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub executable: String,
    pub display_name: String,
    pub process_path: String,
    pub category: String,
    pub ignored: bool,
    #[serde(skip_serializing)]
    pub continue_tracking_while_idle: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStatus {
    pub tracking: bool,
    pub paused: bool,
    pub idle_seconds: u64,
    pub current_app: Option<AppInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WidgetStatus {
    pub tracking: bool,
    pub paused: bool,
    pub idle_seconds: u64,
    pub current_app: Option<AppInfo>,
    pub current_app_seconds: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageItem {
    pub name: String,
    pub seconds: i64,
    pub color: Option<String>,
    pub executable: Option<String>,
    pub process_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaySummary {
    pub date: String,
    pub total_seconds: i64,
    pub categories: Vec<UsageItem>,
    pub applications: Vec<UsageItem>,
    pub hours: Vec<UsageItem>,
}

/// The first and last local dates that hold recorded usage. The dashboard uses
/// these to bound its date pickers so a stray year cannot silently widen the
/// selected window far beyond the data that exists.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedBounds {
    pub first_date: String,
    pub last_date: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RangeSummary {
    /// Recorded seconds inside the selected window, clipped once instead of
    /// summing per-day values so the headline total cannot drift away from the
    /// category and application breakdowns.
    pub total_seconds: i64,
    pub days: Vec<UsageItem>,
    pub categories: Vec<UsageItem>,
    pub applications: Vec<UsageItem>,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllSummary {
    pub total_seconds: i64,
    pub months: Vec<UsageItem>,
    pub categories: Vec<UsageItem>,
    pub applications: Vec<UsageItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Category {
    pub id: i64,
    pub name: String,
    pub color: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppRule {
    pub executable: String,
    pub display_name: String,
    pub process_path: String,
    pub category_id: Option<i64>,
    pub ignored: bool,
    #[serde(default)]
    pub continue_tracking_while_idle: bool,
    /// Includes retained history even for ignored applications, so the library
    /// can explain what is stored independently of what reports count.
    pub last_used_at: Option<i64>,
    pub total_seconds: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppRulePatch {
    pub display_name: Option<String>,
    pub category_id: Option<i64>,
    #[serde(default)]
    pub category_id_changed: bool,
    pub ignored: Option<bool>,
    pub continue_tracking_while_idle: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub idle_minutes: u32,
    pub launch_at_login: bool,
    pub show_widget: bool,
    pub font_family: String,
    /// A font face installed on this machine, used when `font_family` is
    /// `custom`. Empty means "use the template's own stack".
    pub font_name: String,
    pub widget_height: u32,
    pub widget_x_offset: i32,
    pub widget_y_offset: i32,
}

pub struct Store {
    connection: Mutex<Connection>,
    /// A dedicated read-only connection so summaries never contend with the
    /// tracker's per-second writes on the primary connection. Kept separate so
    /// long-running report queries cannot stall tracking.
    read_connection: Mutex<Connection>,
    /// Caches the resolved rule per executable so the once-per-second tracker
    /// poll does not re-run three statements while the foreground app is stable.
    /// Invalidated whenever rules or categories change.
    rules_cache: Mutex<std::collections::HashMap<String, AppInfo>>,
    /// Bumped on every invalidation; a loader that started before a change will
    /// re-read when racing against a concurrent rule update.
    rules_cache_generation: AtomicU64,
}

impl Store {
    pub fn open(data_dir: &Path) -> Result<Arc<Self>, String> {
        fs::create_dir_all(data_dir).map_err(|err| err.to_string())?;
        let mut connection =
            Connection::open(data_dir.join(DATABASE_FILENAME)).map_err(|err| err.to_string())?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|err| err.to_string())?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS categories (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, color TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS app_rules (executable TEXT PRIMARY KEY, display_name TEXT NOT NULL, process_path TEXT NOT NULL, category_id INTEGER, ignored INTEGER NOT NULL DEFAULT 0, continue_tracking_while_idle INTEGER NOT NULL DEFAULT 0, FOREIGN KEY(category_id) REFERENCES categories(id) ON DELETE SET NULL);
             CREATE TABLE IF NOT EXISTS sessions (id INTEGER PRIMARY KEY, executable TEXT NOT NULL, display_name TEXT NOT NULL, process_path TEXT NOT NULL, started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, CHECK(ended_at >= started_at));
             CREATE INDEX IF NOT EXISTS sessions_time ON sessions(started_at, ended_at);
             CREATE INDEX IF NOT EXISTS sessions_exec_start ON sessions(executable, started_at, ended_at);
             CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);"
        ).map_err(|err| err.to_string())?;
        if !column_exists(&connection, "app_rules", "continue_tracking_while_idle")? {
            connection
                .execute(
                    "ALTER TABLE app_rules ADD COLUMN continue_tracking_while_idle INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(|err| err.to_string())?;
        }
        let categories_initialized: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM settings WHERE key='category_defaults_initialized')",
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        if !categories_initialized {
            for (name, color) in [
                ("工作", "#6E8CFF"),
                ("学习", "#A77BFF"),
                ("沟通", "#46C2A6"),
                ("娱乐", "#FF8E72"),
                ("工具", "#E9BC5D"),
            ] {
                connection
                    .execute(
                        "INSERT OR IGNORE INTO categories(name, color) VALUES (?1, ?2)",
                        params![name, color],
                    )
                    .map_err(|err| err.to_string())?;
            }
            connection
                .execute(
                    "INSERT INTO settings(key, value) VALUES ('category_defaults_initialized', 'true')",
                    [],
                )
                .map_err(|err| err.to_string())?;
        }
        let reserved_category_id = connection
            .query_row(
                "SELECT id FROM categories WHERE name = '其他'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|err| err.to_string())?;
        if let Some(id) = reserved_category_id {
            let transaction = connection.transaction().map_err(|err| err.to_string())?;
            transaction
                .execute(
                    "UPDATE app_rules SET category_id = NULL WHERE category_id = ?1",
                    params![id],
                )
                .map_err(|err| err.to_string())?;
            transaction
                .execute("DELETE FROM categories WHERE id = ?1", params![id])
                .map_err(|err| err.to_string())?;
            transaction.commit().map_err(|err| err.to_string())?;
        }
        connection
            .execute(
                "INSERT OR IGNORE INTO settings(key, value) VALUES ('idle_minutes', '5')",
                [],
            )
            .map_err(|err| err.to_string())?;
        connection
            .execute(
                "INSERT OR IGNORE INTO settings(key, value) VALUES ('launch_at_login', 'false')",
                [],
            )
            .map_err(|err| err.to_string())?;
        connection
            .execute(
                "INSERT OR IGNORE INTO settings(key, value) VALUES ('show_widget', 'true')",
                [],
            )
            .map_err(|err| err.to_string())?;
        connection
            .execute(
                "INSERT OR IGNORE INTO settings(key, value) VALUES ('font_family', 'system')",
                [],
            )
            .map_err(|err| err.to_string())?;
        connection
            .execute(
                "INSERT OR IGNORE INTO settings(key, value) VALUES ('font_name', '')",
                [],
            )
            .map_err(|err| err.to_string())?;
        // The default is now the Windows interface font. Any legacy value that
        // is not an explicit installed-face choice is collapsed to it, so an
        // existing install follows the machine instead of a retired mode.
        connection
            .execute(
                "UPDATE settings SET value='system' WHERE key='font_family' AND value NOT IN ('system','custom')",
                [],
            )
            .map_err(|err| err.to_string())?;
        for (key, value) in [
            ("widget_height", "64"),
            ("widget_x_offset", "0"),
            ("widget_y_offset", "0"),
        ] {
            connection
                .execute(
                    "INSERT OR IGNORE INTO settings(key, value) VALUES (?1, ?2)",
                    params![key, value],
                )
                .map_err(|err| err.to_string())?;
        }
        Ok(Arc::new(Self {
            connection: Mutex::new(connection),
            read_connection: Mutex::new(Self::open_read_connection(data_dir)?),
            rules_cache: Mutex::new(std::collections::HashMap::new()),
            rules_cache_generation: AtomicU64::new(0),
        }))
    }

    fn open_read_connection(data_dir: &Path) -> Result<Connection, String> {
        let connection =
            Connection::open(data_dir.join(DATABASE_FILENAME)).map_err(|err| err.to_string())?;
        connection
            .execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;")
            .map_err(|err| err.to_string())?;
        Ok(connection)
    }

    pub fn rule_for(
        &self,
        executable: &str,
        display_name: &str,
        process_path: &str,
    ) -> Result<AppInfo, String> {
        if let Some(cached) = self.rules_cache.lock().get(executable) {
            if cached.process_path == process_path {
                return Ok(cached.clone());
            }
        }
        let generation = self.rules_cache_generation.load(Ordering::Acquire);
        let info = self.load_rule(executable, display_name, process_path)?;
        let mut cache = self.rules_cache.lock();
        if self.rules_cache_generation.load(Ordering::Acquire) == generation {
            cache.insert(executable.to_owned(), info.clone());
        }
        Ok(info)
    }

    fn load_rule(
        &self,
        executable: &str,
        display_name: &str,
        process_path: &str,
    ) -> Result<AppInfo, String> {
        let connection = self.connection.lock();
        let existing: Option<(String, String)> = connection
            .query_row(
                "SELECT display_name, process_path FROM app_rules WHERE executable = ?1",
                params![executable],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|err| err.to_string())?;
        match existing {
            Some((_, current_path)) if current_path == process_path => {}
            Some(_) => {
                connection
                    .execute(
                        "UPDATE app_rules SET process_path = ?1 WHERE executable = ?2",
                        params![process_path, executable],
                    )
                    .map_err(|err| err.to_string())?;
            }
            None => {
                connection
                    .execute(
                        "INSERT INTO app_rules(executable, display_name, process_path) VALUES (?1, ?2, ?3)",
                        params![executable, display_name, process_path],
                    )
                    .map_err(|err| err.to_string())?;
            }
        }
        connection.query_row(
            "SELECT r.display_name, r.process_path, r.ignored, COALESCE(c.name, '其他'), r.continue_tracking_while_idle FROM app_rules r LEFT JOIN categories c ON c.id = r.category_id WHERE r.executable = ?1",
            params![executable], |row| Ok(AppInfo { executable: executable.into(), display_name: row.get(0)?, process_path: row.get(1)?, ignored: row.get::<_, i64>(2)? != 0, category: row.get(3)?, continue_tracking_while_idle: row.get::<_, i64>(4)? != 0 })
        ).map_err(|err| err.to_string())
    }

    fn invalidate_rules_cache(&self) {
        self.rules_cache.lock().clear();
        self.rules_cache_generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn append_session(
        &self,
        app: &AppInfo,
        started_at: i64,
        ended_at: i64,
    ) -> Result<(), String> {
        if app.ignored || ended_at <= started_at {
            return Ok(());
        }
        let connection = self.connection.lock();
        let previous: Option<(i64, i64)> = connection.query_row(
            "SELECT id, ended_at FROM sessions WHERE executable=?1 AND display_name=?2 ORDER BY started_at DESC LIMIT 1", params![app.executable, app.display_name], |row| Ok((row.get(0)?, row.get(1)?))
        ).optional().map_err(|err| err.to_string())?;
        if let Some((id, previous_end)) = previous {
            if previous_end == started_at {
                return connection
                    .execute(
                        "UPDATE sessions SET ended_at=?1 WHERE id=?2",
                        params![ended_at, id],
                    )
                    .map(|_| ())
                    .map_err(|err| err.to_string());
            }
        }
        connection.execute("INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at) VALUES (?1, ?2, ?3, ?4, ?5)", params![app.executable, app.display_name, app.process_path, started_at, ended_at]).map(|_| ()).map_err(|err| err.to_string())
    }

    pub fn categories(&self) -> Result<Vec<Category>, String> {
        let connection = self.connection.lock();
        let mut statement = connection
            .prepare("SELECT id, name, color FROM categories ORDER BY id")
            .map_err(|err| err.to_string())?;
        let categories = statement
            .query_map([], |row| {
                Ok(Category {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    color: row.get(2)?,
                })
            })
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        Ok(categories)
    }

    pub fn create_category(&self, name: &str, color: &str) -> Result<Category, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 20 {
            return Err("分类名称需要包含 1 至 20 个字符".into());
        }
        if name == "其他" {
            return Err("“其他”是未分类应用的保留名称".into());
        }
        let color = normalize_color(color)?;
        let connection = self.connection.lock();
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM categories WHERE name = ?1 COLLATE NOCASE)",
                params![name],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        if exists {
            return Err("分类名称已存在".into());
        }
        connection
            .execute(
                "INSERT INTO categories(name, color) VALUES (?1, ?2)",
                params![name, color],
            )
            .map_err(|err| err.to_string())?;
        Ok(Category {
            id: connection.last_insert_rowid(),
            name: name.into(),
            color,
        })
    }

    pub fn delete_category(&self, id: i64) -> Result<(), String> {
        let mut connection = self.connection.lock();
        let transaction = connection.transaction().map_err(|err| err.to_string())?;
        let exists: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM categories WHERE id = ?1)",
                params![id],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        if !exists {
            return Err("分类不存在".into());
        }
        transaction
            .execute(
                "UPDATE app_rules SET category_id = NULL WHERE category_id = ?1",
                params![id],
            )
            .map_err(|err| err.to_string())?;
        transaction
            .execute("DELETE FROM categories WHERE id = ?1", params![id])
            .map_err(|err| err.to_string())?;
        transaction.commit().map_err(|err| err.to_string())?;
        drop(connection);
        self.invalidate_rules_cache();
        Ok(())
    }

    pub fn rules(&self) -> Result<Vec<AppRule>, String> {
        let connection = self.read_connection.lock();
        let mut statement = connection.prepare(
            "SELECT r.executable, r.display_name, r.process_path, r.category_id,
                    r.ignored, r.continue_tracking_while_idle, usage.last_used_at,
                    COALESCE(usage.total_ms / 1000, 0)
             FROM app_rules r
             LEFT JOIN (
                 SELECT executable, MAX(ended_at) AS last_used_at,
                        SUM(ended_at - started_at) AS total_ms
                 FROM sessions WHERE ended_at > started_at GROUP BY executable
             ) usage ON usage.executable = r.executable
             ORDER BY r.display_name COLLATE NOCASE, r.executable COLLATE NOCASE"
        ).map_err(|err| err.to_string())?;
        let rules = statement
            .query_map([], |row| {
                Ok(AppRule {
                    executable: row.get(0)?,
                    display_name: row.get(1)?,
                    process_path: row.get(2)?,
                    category_id: row.get(3)?,
                    ignored: row.get::<_, i64>(4)? != 0,
                    continue_tracking_while_idle: row.get::<_, i64>(5)? != 0,
                    last_used_at: row.get(6)?,
                    total_seconds: row.get(7)?,
                })
            })
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        Ok(rules)
    }

    pub fn icon_paths(&self, executable: &str) -> Result<Vec<String>, String> {
        let connection = self.connection.lock();
        let mut paths = Vec::new();
        let mut add_path = |path: String| {
            if !path.trim().is_empty() && !paths.iter().any(|value| value == &path) {
                paths.push(path);
            }
        };

        if let Some(path) = connection
            .query_row(
                "SELECT process_path FROM app_rules WHERE executable = ?1",
                params![executable],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|err| err.to_string())?
        {
            add_path(path);
        }

        let mut statement = connection
            .prepare_cached(
                "SELECT process_path FROM sessions WHERE executable = ?1 ORDER BY started_at DESC LIMIT 8",
            )
            .map_err(|err| err.to_string())?;
        let session_paths = statement
            .query_map(params![executable], |row| row.get::<_, String>(0))
            .map_err(|err| err.to_string())?;
        for path in session_paths {
            add_path(path.map_err(|err| err.to_string())?);
        }
        Ok(paths)
    }

    pub fn update_rule(&self, executable: &str, patch: &AppRulePatch) -> Result<(), String> {
        let connection = self.connection.lock();
        let current = connection
            .query_row(
                "SELECT display_name, category_id, ignored, continue_tracking_while_idle FROM app_rules WHERE executable = ?1",
                params![executable],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)? != 0,
                        row.get::<_, i64>(3)? != 0,
                    ))
                },
            )
            .map_err(|err| err.to_string())?;
        let display_name = patch.display_name.as_deref().unwrap_or(&current.0).trim();
        if display_name.is_empty() || display_name.chars().count() > 48 {
            return Err("应用名称需要包含 1 至 48 个字符".into());
        }
        let category_id = if patch.category_id_changed {
            patch.category_id
        } else {
            current.1
        };
        let ignored = patch.ignored.unwrap_or(current.2);
        let continue_tracking_while_idle = patch.continue_tracking_while_idle.unwrap_or(current.3);
        connection
            .execute(
                "UPDATE app_rules SET display_name=?1, category_id=?2, ignored=?3, continue_tracking_while_idle=?4 WHERE executable=?5",
                params![display_name, category_id, ignored as i64, continue_tracking_while_idle as i64, executable],
            )
            .map_err(|err| err.to_string())?;
        drop(connection);
        self.invalidate_rules_cache();
        Ok(())
    }

    pub fn settings(&self) -> Result<Settings, String> {
        let connection = self.connection.lock();
        let idle: String = connection
            .query_row(
                "SELECT value FROM settings WHERE key='idle_minutes'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        let autostart: String = connection
            .query_row(
                "SELECT value FROM settings WHERE key='launch_at_login'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        let show_widget: String = connection
            .query_row(
                "SELECT value FROM settings WHERE key='show_widget'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        let font_family: String = connection
            .query_row(
                "SELECT value FROM settings WHERE key='font_family'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        let font_name: String = connection
            .query_row(
                "SELECT value FROM settings WHERE key='font_name'",
                [],
                |row| row.get(0),
            )
            .unwrap_or_default();
        let widget_height: String = connection
            .query_row(
                "SELECT value FROM settings WHERE key='widget_height'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        let widget_x_offset: String = connection
            .query_row(
                "SELECT value FROM settings WHERE key='widget_x_offset'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        let widget_y_offset: String = connection
            .query_row(
                "SELECT value FROM settings WHERE key='widget_y_offset'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        Ok(Settings {
            // Clamped on read as well as on write: a value outside the range
            // would otherwise reach the tracker, and an idle limit of 0 pauses
            // recording on every tick.
            idle_minutes: idle.parse().unwrap_or(5).clamp(1, 120),
            launch_at_login: autostart == "true",
            show_widget: show_widget == "true",
            font_family: normalize_font_family(&font_family).into(),
            font_name: normalize_font_name(&font_name),
            widget_height: widget_height.parse().unwrap_or(64).clamp(48, 160),
            widget_x_offset: widget_x_offset.parse().unwrap_or(0).clamp(-1000, 1000),
            widget_y_offset: widget_y_offset.parse().unwrap_or(0).clamp(-1000, 1000),
        })
    }

    pub fn update_settings(&self, settings: &Settings) -> Result<(), String> {
        let mut connection = self.connection.lock();
        let tx = connection.transaction().map_err(|err| err.to_string())?;
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='idle_minutes'",
            params![settings.idle_minutes.clamp(1, 120).to_string()],
        )
        .map_err(|err| err.to_string())?;
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='launch_at_login'",
            params![settings.launch_at_login.to_string()],
        )
        .map_err(|err| err.to_string())?;
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='show_widget'",
            params![settings.show_widget.to_string()],
        )
        .map_err(|err| err.to_string())?;
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='font_family'",
            params![normalize_font_family(&settings.font_family)],
        )
        .map_err(|err| err.to_string())?;
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key='font_name'",
            params![normalize_font_name(&settings.font_name)],
        )
        .map_err(|err| err.to_string())?;
        for (key, value) in [
            (
                "widget_height",
                settings.widget_height.clamp(48, 160).to_string(),
            ),
            (
                "widget_x_offset",
                settings.widget_x_offset.clamp(-1000, 1000).to_string(),
            ),
            (
                "widget_y_offset",
                settings.widget_y_offset.clamp(-1000, 1000).to_string(),
            ),
        ] {
            tx.execute(
                "UPDATE settings SET value=?1 WHERE key=?2",
                params![value, key],
            )
            .map_err(|err| err.to_string())?;
        }
        tx.commit().map_err(|err| err.to_string())
    }

    fn range(date: &str) -> Result<(i64, i64), String> {
        let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|err| err.to_string())?;
        Self::date_range(date)
    }

    fn date_range(date: NaiveDate) -> Result<(i64, i64), String> {
        let next = date
            .checked_add_days(Days::new(1))
            .ok_or("Date is out of range")?;
        let start = date
            .and_hms_opt(0, 0, 0)
            .and_then(|value| Local.from_local_datetime(&value).single())
            .ok_or("Unable to determine local day start")?;
        let end = next
            .and_hms_opt(0, 0, 0)
            .and_then(|value| Local.from_local_datetime(&value).single())
            .ok_or("Unable to determine local day end")?;
        Ok((
            start.with_timezone(&Utc).timestamp_millis(),
            end.with_timezone(&Utc).timestamp_millis(),
        ))
    }

    fn overlapping_sessions(
        connection: &Connection,
        start: i64,
        end: i64,
    ) -> Result<Vec<(i64, i64)>, String> {
        let mut statement = connection
            .prepare_cached(&format!(
                "SELECT s.started_at, s.ended_at FROM sessions s WHERE s.ended_at>?1 AND s.started_at<?2 AND {NOT_IGNORED}"
            ))
            .map_err(|err| err.to_string())?;
        let sessions = statement
            .query_map(params![start, end], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        Ok(sessions)
    }

    /// Sums the milliseconds each session contributes to every bucket, then converts
    /// to seconds so the totals match the clipped per-bucket SQL they replace.
    /// Buckets must be sorted and non-overlapping, which lets each session skip
    /// straight to the first bucket it touches instead of scanning all of them.
    fn bucket_milliseconds(sessions: &[(i64, i64)], buckets: &[(i64, i64)]) -> Vec<i64> {
        let mut totals = vec![0_i64; buckets.len()];
        for &(session_start, session_end) in sessions {
            let first = buckets.partition_point(|bucket| bucket.1 <= session_start);
            for (index, &(start, end)) in buckets.iter().enumerate().skip(first) {
                if start >= session_end {
                    break;
                }
                totals[index] += session_end.min(end) - session_start.max(start);
            }
        }
        totals
    }

    fn bucket_usage(
        connection: &Connection,
        dates: impl IntoIterator<Item = NaiveDate>,
        label: &str,
    ) -> Result<Vec<UsageItem>, String> {
        let mut names = Vec::new();
        let mut buckets = Vec::new();
        for date in dates {
            names.push(date.format(label).to_string());
            buckets.push(Self::date_range(date)?);
        }
        let Some(window) = Self::bucket_window(&buckets) else {
            return Ok(Vec::new());
        };
        let sessions = Self::overlapping_sessions(connection, window.0, window.1)?;
        Ok(Self::bucket_milliseconds(&sessions, &buckets)
            .into_iter()
            .zip(names)
            .filter_map(|(milliseconds, name)| {
                let seconds = milliseconds / 1000;
                (seconds > 0).then_some(UsageItem {
                    name,
                    seconds,
                    color: None,
                    executable: None,
                    process_path: None,
                })
            })
            .collect())
    }

    fn bucket_window(buckets: &[(i64, i64)]) -> Option<(i64, i64)> {
        let start = buckets.iter().map(|value| value.0).min()?;
        let end = buckets.iter().map(|value| value.1).max()?;
        Some((start, end))
    }

    fn hour_usage(connection: &Connection, date: NaiveDate) -> Result<Vec<UsageItem>, String> {
        let (day_start, day_end) = Self::date_range(date)?;
        let mut buckets = Vec::new();
        let mut start = day_start;
        while start < day_end {
            let end = start.saturating_add(3_600_000).min(day_end);
            buckets.push((start, end));
            start = end;
        }
        let sessions = Self::overlapping_sessions(connection, day_start, day_end)?;
        let totals = Self::bucket_milliseconds(&sessions, &buckets);
        let mut items = Vec::with_capacity(buckets.len());
        for (&(start, _), milliseconds) in buckets.iter().zip(totals) {
            let name = Local
                .timestamp_millis_opt(start)
                .single()
                .ok_or("Unable to determine local hour")?
                .format("%H:00")
                .to_string();
            items.push(UsageItem {
                name,
                seconds: milliseconds / 1000,
                color: None,
                executable: None,
                process_path: None,
            });
        }
        Ok(items)
    }

    fn all_month_usage(connection: &Connection) -> Result<Vec<UsageItem>, String> {
        let (first, last): (Option<i64>, Option<i64>) = connection
            .query_row(
                &format!("SELECT MIN(s.started_at), MAX(s.ended_at) FROM sessions s WHERE {NOT_IGNORED}"),
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|err| err.to_string())?;
        let (Some(first), Some(last)) = (first, last) else {
            return Ok(Vec::new());
        };
        let first_date = Local
            .timestamp_millis_opt(first)
            .single()
            .ok_or("Unable to determine first recorded month")?
            .date_naive();
        let mut month = NaiveDate::from_ymd_opt(first_date.year(), first_date.month(), 1)
            .ok_or("Unable to determine first recorded month")?;
        let mut names = Vec::new();
        let mut buckets = Vec::new();
        loop {
            let next_month = if month.month() == 12 {
                NaiveDate::from_ymd_opt(month.year() + 1, 1, 1)
            } else {
                NaiveDate::from_ymd_opt(month.year(), month.month() + 1, 1)
            }
            .ok_or("Unable to determine next recorded month")?;
            let start = Self::date_range(month)?.0;
            if start >= last {
                break;
            }
            names.push(month.format("%Y/%m").to_string());
            buckets.push((start, Self::date_range(next_month)?.0));
            month = next_month;
        }
        let Some(window) = Self::bucket_window(&buckets) else {
            return Ok(Vec::new());
        };
        let sessions = Self::overlapping_sessions(connection, window.0, window.1)?;
        Ok(Self::bucket_milliseconds(&sessions, &buckets)
            .into_iter()
            .zip(names)
            .filter_map(|(milliseconds, name)| {
                let seconds = milliseconds / 1000;
                (seconds > 0).then_some(UsageItem {
                    name,
                    seconds,
                    color: None,
                    executable: None,
                    process_path: None,
                })
            })
            .collect())
    }

    fn grouped(
        connection: &Connection,
        sql: &str,
        values: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<UsageItem>, String> {
        let mut statement = connection.prepare(sql).map_err(|err| err.to_string())?;
        let items = statement
            .query_map(values, |row| {
                Ok(UsageItem {
                    name: row.get(0)?,
                    seconds: row.get(1)?,
                    color: row.get(2)?,
                    executable: None,
                    process_path: None,
                })
            })
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        Ok(items)
    }

    fn application_usage(
        connection: &Connection,
        sql: &str,
        values: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<UsageItem>, String> {
        let mut statement = connection.prepare(sql).map_err(|err| err.to_string())?;
        let items = statement
            .query_map(values, |row| {
                Ok(UsageItem {
                    name: row.get(0)?,
                    seconds: row.get(1)?,
                    color: None,
                    executable: row.get(2)?,
                    process_path: row.get(3)?,
                })
            })
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        Ok(items)
    }

    pub fn today_start_ms(&self) -> Result<i64, String> {
        Self::range(&today()).map(|(start, _)| start)
    }

    pub fn today_app_seconds(&self, executable: &str) -> Result<i64, String> {
        let (start, end) = Self::range(&today())?;
        self.read_connection.lock().query_row(
            "SELECT COALESCE(SUM(MAX(0, MIN(ended_at, ?3) - MAX(started_at, ?2))) / 1000, 0) FROM sessions WHERE executable=?1 AND ended_at>?2 AND started_at<?3",
            params![executable, start, end],
            |row| row.get(0),
        ).map_err(|err| err.to_string())
    }
    pub fn day_summary(&self, date: &str) -> Result<DaySummary, String> {
        let (start, end) = Self::range(date)?;
        let mut connection = self.read_connection.lock();
        let tx = connection.transaction().map_err(|err| err.to_string())?;
        let total: i64 = tx.query_row(&format!("SELECT COALESCE(SUM(MAX(0, MIN(s.ended_at, ?2) - MAX(s.started_at, ?1))) / 1000, 0) FROM sessions s WHERE s.ended_at>?1 AND s.started_at<?2 AND {NOT_IGNORED}"), params![start, end], |row| row.get(0)).map_err(|err| err.to_string())?;
        let categories = Self::grouped(&tx, &format!("SELECT COALESCE(c.name, '其他'), COALESCE(SUM(MAX(0, MIN(s.ended_at, ?2) - MAX(s.started_at, ?1))) / 1000,0), COALESCE(c.color, '#8391A5') FROM sessions s LEFT JOIN app_rules r ON r.executable=s.executable LEFT JOIN categories c ON c.id=r.category_id WHERE s.ended_at>?1 AND s.started_at<?2 AND {NOT_IGNORED} GROUP BY c.name, c.color ORDER BY 2 DESC, 1 COLLATE NOCASE"), &[&start, &end])?;
        let applications = Self::application_usage(&tx, &format!("SELECT COALESCE(r.display_name, s.display_name), COALESCE(SUM(MAX(0, MIN(s.ended_at, ?2) - MAX(s.started_at, ?1))) / 1000,0), s.executable, COALESCE(r.process_path, MAX(s.process_path)) FROM sessions s LEFT JOIN app_rules r ON r.executable=s.executable WHERE s.ended_at>?1 AND s.started_at<?2 AND {NOT_IGNORED} GROUP BY s.executable, r.display_name ORDER BY 2 DESC, 1 COLLATE NOCASE, s.executable COLLATE NOCASE"), &[&start, &end])?;
        let parsed_date =
            NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|err| err.to_string())?;
        let hours = Self::hour_usage(&tx, parsed_date)?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(DaySummary {
            date: date.into(),
            total_seconds: total,
            categories,
            applications,
            hours,
        })
    }

    pub fn range_summary(&self, start_date: &str, end_date: &str) -> Result<RangeSummary, String> {
        let first =
            NaiveDate::parse_from_str(start_date, "%Y-%m-%d").map_err(|err| err.to_string())?;
        let last =
            NaiveDate::parse_from_str(end_date, "%Y-%m-%d").map_err(|err| err.to_string())?;
        if last < first {
            return Err("End date must not be before start date".into());
        }
        let day_count = (last - first).num_days() + 1;
        if day_count > 3_660 {
            return Err("Date range must not exceed 10 years".into());
        }
        let end_exclusive = last
            .checked_add_days(Days::new(1))
            .ok_or("Date is out of range")?;
        let start = Self::date_range(first)?.0;
        let end = Self::date_range(end_exclusive)?.0;
        let label = if first.year() == last.year() {
            "%m/%d"
        } else {
            "%Y/%m/%d"
        };
        let mut connection = self.read_connection.lock();
        let tx = connection.transaction().map_err(|err| err.to_string())?;
        let total: i64 = tx.query_row(&format!("SELECT COALESCE(SUM(MAX(0, MIN(s.ended_at, ?2) - MAX(s.started_at, ?1))) / 1000, 0) FROM sessions s WHERE s.ended_at>?1 AND s.started_at<?2 AND {NOT_IGNORED}"), params![start, end], |row| row.get(0)).map_err(|err| err.to_string())?;
        let days = Self::bucket_usage(
            &tx,
            std::iter::successors(Some(first), |day| day.checked_add_days(Days::new(1)))
                .take_while(|day| *day <= last),
            label,
        )?;
        let categories = Self::grouped(&tx, &format!("SELECT COALESCE(c.name, '其他'), SUM(MAX(0, MIN(s.ended_at, ?2) - MAX(s.started_at, ?1))) / 1000, COALESCE(c.color, '#8391A5') FROM sessions s LEFT JOIN app_rules r ON r.executable=s.executable LEFT JOIN categories c ON c.id=r.category_id WHERE s.ended_at>?1 AND s.started_at<?2 AND {NOT_IGNORED} GROUP BY c.name,c.color ORDER BY 2 DESC, 1 COLLATE NOCASE"), &[&start, &end])?;
        let applications = Self::application_usage(&tx, &format!("SELECT COALESCE(r.display_name, s.display_name), SUM(MAX(0, MIN(s.ended_at, ?2) - MAX(s.started_at, ?1))) / 1000, s.executable, COALESCE(r.process_path, MAX(s.process_path)) FROM sessions s LEFT JOIN app_rules r ON r.executable=s.executable WHERE s.ended_at>?1 AND s.started_at<?2 AND {NOT_IGNORED} GROUP BY s.executable, r.display_name ORDER BY 2 DESC, 1 COLLATE NOCASE, s.executable COLLATE NOCASE"), &[&start, &end])?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(RangeSummary {
            total_seconds: total,
            days,
            categories,
            applications,
        })
    }

    /// The local dates of the earliest and latest recorded usage, or None when
    /// nothing has been recorded yet.
    pub fn recorded_bounds(&self) -> Result<Option<RecordedBounds>, String> {
        let (first, last): (Option<i64>, Option<i64>) = self
            .read_connection
            .lock()
            .query_row(
                &format!("SELECT MIN(s.started_at), MAX(s.ended_at) FROM sessions s WHERE {NOT_IGNORED}"),
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|err| err.to_string())?;
        let (Some(first), Some(last)) = (first, last) else {
            return Ok(None);
        };
        Ok(Some(RecordedBounds {
            first_date: local_date(first)?,
            last_date: local_date(last)?,
        }))
    }

    pub fn all_summary(&self) -> Result<AllSummary, String> {
        let mut connection = self.read_connection.lock();
        let tx = connection.transaction().map_err(|err| err.to_string())?;
        let total: i64 = tx
            .query_row(
                &format!("SELECT COALESCE(SUM(s.ended_at - s.started_at) / 1000, 0) FROM sessions s WHERE {NOT_IGNORED}"),
                [],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        let months = Self::all_month_usage(&tx)?;
        let categories = Self::grouped(&tx, &format!("SELECT COALESCE(c.name, '其他'), SUM(s.ended_at-s.started_at)/1000, COALESCE(c.color, '#8391A5') FROM sessions s LEFT JOIN app_rules r ON r.executable=s.executable LEFT JOIN categories c ON c.id=r.category_id WHERE {NOT_IGNORED} GROUP BY c.name,c.color ORDER BY 2 DESC, 1 COLLATE NOCASE"), &[])?;
        let applications = Self::application_usage(&tx, &format!("SELECT COALESCE(r.display_name, s.display_name), SUM(s.ended_at-s.started_at)/1000, s.executable, COALESCE(r.process_path, MAX(s.process_path)) FROM sessions s LEFT JOIN app_rules r ON r.executable=s.executable WHERE {NOT_IGNORED} GROUP BY s.executable, r.display_name ORDER BY 2 DESC, 1 COLLATE NOCASE, s.executable COLLATE NOCASE"), &[])?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(AllSummary {
            total_seconds: total,
            months,
            categories,
            applications,
        })
    }

    /// Only usage is removed. Keeping the rule preserves the user's name,
    /// category and tracking preferences when this application is used again.
    pub fn delete_app_history(&self, executable: &str) -> Result<usize, String> {
        let connection = self.connection.lock();
        connection
            .execute_batch("PRAGMA secure_delete = ON;")
            .map_err(|err| err.to_string())?;
        connection
            .execute("DELETE FROM sessions WHERE executable = ?1", params![executable])
            .map_err(|err| err.to_string())
    }

    pub fn clear(&self) -> Result<(), String> {
        let connection = self.connection.lock();
        // secure_delete zeroes freed pages so erased timestamps and paths are
        // not recoverable from the database file. Deleting app_rules also
        // removes recorded application names and full executable paths.
        connection
            .execute_batch(
                "PRAGMA secure_delete = ON;
                 DELETE FROM sessions;
                 DELETE FROM app_rules;",
            )
            .map_err(|err| err.to_string())?;
        drop(connection);
        self.invalidate_rules_cache();
        Ok(())
    }
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}
/// Formats a millisecond timestamp as the local calendar date it belongs to, so
/// bounds line up with the day buckets used by the summaries.
fn local_date(milliseconds: i64) -> Result<String, String> {
    Local
        .timestamp_millis_opt(milliseconds)
        .single()
        .ok_or_else(|| "Unable to determine local date".to_string())
        .map(|value| value.format("%Y-%m-%d").to_string())
}
pub fn today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

/// Two modes only: the shipped original (the Windows interface face) and a face
/// installed on this machine. Older values collapse into the original, which is
/// what they visually were.
fn normalize_font_family(value: &str) -> &'static str {
    match value {
        "custom" => "custom",
        _ => "system",
    }
}

/// Face names reach the stylesheet, so anything that could break out of a CSS
/// font stack (`"`, `;`, braces, controls) is rejected rather than escaped.
fn normalize_font_name(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return String::new();
    }
    if trimmed
        .chars()
        .any(|character| {
            character.is_control()
                || matches!(character, '"' | '\'' | '\\' | ';' | '{' | '}' | '<' | '>')
        })
    {
        return String::new();
    }
    trimmed.to_string()
}

fn normalize_color(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.len() == 7
        && value.starts_with('#')
        && value[1..]
            .bytes()
            .all(|character| character.is_ascii_hexdigit())
    {
        return Ok(value.to_ascii_uppercase());
    }
    Err("分类颜色必须是 #RRGGBB 格式".into())
}

fn column_exists(connection: &Connection, table: &str, column: &str) -> Result<bool, String> {
    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|err| err.to_string())?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| err.to_string())?;
    for name in columns {
        if name.map_err(|err| err.to_string())? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> (tempfile::TempDir, Arc<Store>) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        (directory, store)
    }

    fn local_ms(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> i64 {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, second)
            .single()
            .unwrap()
            .with_timezone(&Utc)
            .timestamp_millis()
    }

    fn insert_session(store: &Store, started_at: i64, ended_at: i64) {
        store.connection.lock().execute(
            "INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at) VALUES ('test.exe', 'Test', 'C:\\test.exe', ?1, ?2)",
            params![started_at, ended_at],
        ).unwrap();
    }

    fn insert_named_session(
        store: &Store,
        executable: &str,
        display_name: &str,
        started_at: i64,
        ended_at: i64,
    ) {
        store
            .connection
            .lock()
            .execute(
                "INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    executable,
                    display_name,
                    format!("C:\\{executable}"),
                    started_at,
                    ended_at
                ],
            )
            .unwrap();
    }

    fn mark_ignored(store: &Store, executable: &str, display_name: &str) {
        store
            .rule_for(executable, display_name, &format!("C:\\{executable}"))
            .unwrap();
        store
            .update_rule(
                executable,
                &AppRulePatch {
                    display_name: None,
                    category_id: None,
                    category_id_changed: false,
                    ignored: Some(true),
                    continue_tracking_while_idle: None,
                },
            )
            .unwrap();
    }

    fn insert_app_session(store: &Store, index: usize, started_at: i64, ended_at: i64) {
        let executable = format!("app-{index}.exe");
        let display_name = format!("App {index}");
        let process_path = format!("C:\\{executable}");
        store
            .connection
            .lock()
            .execute(
                "INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![executable, display_name, process_path, started_at, ended_at],
            )
            .unwrap();
    }

    #[test]
    fn font_family_setting_is_persisted_and_validated() {
        let (_directory, store) = test_store();
        let mut settings = store.settings().unwrap();
        assert_eq!(settings.font_family, "system");
        assert_eq!(settings.font_name, "");

        settings.font_family = "custom".into();
        settings.font_name = "MiSans".into();
        store.update_settings(&settings).unwrap();
        let saved = store.settings().unwrap();
        assert_eq!(saved.font_family, "custom");
        assert_eq!(saved.font_name, "MiSans");

        // A retired mode and an unsafe face both fall back to the original.
        settings.font_family = "serif".into();
        settings.font_name = "Bad\"; color: red".into();
        settings.widget_height = 999;
        settings.widget_x_offset = -5000;
        settings.widget_y_offset = 5000;
        store.update_settings(&settings).unwrap();
        let settings = store.settings().unwrap();
        assert_eq!(settings.font_family, "system");
        assert_eq!(settings.font_name, "");
        assert_eq!(settings.widget_height, 160);
        assert_eq!(settings.widget_x_offset, -1000);
        assert_eq!(settings.widget_y_offset, 1000);
    }

    #[test]
    fn rule_for_does_not_duplicate_unchanged_rules() {
        let (_directory, store) = test_store();
        store.rule_for("test.exe", "Test", "C:\\test.exe").unwrap();
        store.rule_for("test.exe", "Test", "C:\\test.exe").unwrap();
        let count: i64 = store
            .connection
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM app_rules WHERE executable = 'test.exe'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn library_usage_includes_ignored_history_and_empty_rules() {
        let (_directory, store) = test_store();
        store.rule_for("test.exe", "Test", r"C:\test.exe").unwrap();
        store.rule_for("empty.exe", "Empty", r"C:\empty.exe").unwrap();
        insert_named_session(&store, "test.exe", "Old name", 1_000, 2_500);
        insert_named_session(&store, "test.exe", "Test", 3_000, 4_500);
        mark_ignored(&store, "test.exe", "Test");

        let rules = store.rules().unwrap();
        let recorded = rules.iter().find(|rule| rule.executable == "test.exe").unwrap();
        assert!(recorded.ignored);
        assert_eq!(recorded.last_used_at, Some(4_500));
        assert_eq!(recorded.total_seconds, 3); // sum milliseconds before rounding
        let empty = rules.iter().find(|rule| rule.executable == "empty.exe").unwrap();
        assert_eq!(empty.last_used_at, None);
        assert_eq!(empty.total_seconds, 0);
        assert_eq!(store.all_summary().unwrap().total_seconds, 0);
    }

    #[test]
    fn deleting_app_history_preserves_rules_and_other_apps_and_updates_reports() {
        let (_directory, store) = test_store();
        let start = local_ms(2026, 7, 13, 10, 0, 0);
        store.rule_for("test.exe", "Test", r"C:\test.exe").unwrap();
        store.rule_for("other.exe", "Other", r"C:\other.exe").unwrap();
        let category = store.categories().unwrap()[0].id;
        store.update_rule("test.exe", &AppRulePatch {
            display_name: Some("My app".into()),
            category_id: Some(category),
            category_id_changed: true,
            ignored: Some(false),
            continue_tracking_while_idle: Some(true),
        }).unwrap();
        insert_named_session(&store, "test.exe", "Old name", start, start + 60_000);
        insert_named_session(&store, "test.exe", "My app", start + 120_000, start + 180_000);
        insert_named_session(&store, "other.exe", "Other", start + 60_000, start + 120_000);

        assert_eq!(store.delete_app_history("test.exe").unwrap(), 2);
        assert_eq!(store.delete_app_history("test.exe").unwrap(), 0);
        // Exact executable matching and bound parameters, not LIKE/SQL text.
        assert_eq!(store.delete_app_history("other.exe' OR 1=1 --").unwrap(), 0);
        let saved = store.rules().unwrap().into_iter().find(|rule| rule.executable == "test.exe").unwrap();
        assert_eq!(saved.display_name, "My app");
        assert_eq!(saved.process_path, r"C:\test.exe");
        assert_eq!(saved.category_id, Some(category));
        assert!(saved.continue_tracking_while_idle);
        assert!(!saved.ignored);
        assert_eq!(saved.last_used_at, None);
        assert_eq!(saved.total_seconds, 0);
        let day = store.day_summary("2026-07-13").unwrap();
        assert_eq!(day.total_seconds, 60);
        assert_eq!(day.applications.len(), 1);
        assert_eq!(day.applications[0].executable.as_deref(), Some("other.exe"));
        assert_eq!(store.range_summary("2026-07-13", "2026-07-13").unwrap().total_seconds, 60);
        assert_eq!(store.all_summary().unwrap().total_seconds, 60);
        assert_eq!(store.recorded_bounds().unwrap().unwrap().first_date, "2026-07-13");
        store.delete_app_history("other.exe").unwrap();
        assert!(store.recorded_bounds().unwrap().is_none());
    }

    #[test]
    fn deleting_ignored_history_keeps_the_ignore_policy() {
        let (directory, store) = test_store();
        insert_named_session(&store, "test.exe", "Test", 1_000, 5_000);
        mark_ignored(&store, "test.exe", "Test");
        assert_eq!(store.delete_app_history("test.exe").unwrap(), 1);
        let saved = store.rules().unwrap().remove(0);
        assert!(saved.ignored);
        assert_eq!(saved.last_used_at, None);
        assert_eq!(saved.total_seconds, 0);
        assert!(store.rule_for("test.exe", "Test", r"C:\test.exe").unwrap().ignored);

        drop(store);
        let reopened = Store::open(directory.path()).unwrap();
        let saved = reopened.rules().unwrap().remove(0);
        assert!(saved.ignored);
        assert_eq!(saved.last_used_at, None);
        assert_eq!(saved.total_seconds, 0);
        let count: i64 = reopened
            .connection
            .lock()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn clear_removes_sessions_and_rules_but_keeps_preferences() {
        let (_directory, store) = test_store();
        insert_session(
            &store,
            local_ms(2026, 7, 13, 10, 0, 0),
            local_ms(2026, 7, 13, 10, 5, 0),
        );
        store.rule_for("test.exe", "Test", "C:\\test.exe").unwrap();

        store.clear().unwrap();

        let session_count: i64 = store
            .connection
            .lock()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        let rule_count: i64 = store
            .connection
            .lock()
            .query_row("SELECT COUNT(*) FROM app_rules", [], |row| row.get(0))
            .unwrap();
        assert_eq!(session_count, 0);
        assert_eq!(rule_count, 0);

        // Preferences are user choices, not usage records, and must survive.
        assert_eq!(store.settings().unwrap().idle_minutes, 5);
        assert!(!store.categories().unwrap().is_empty());
    }

    #[test]
    fn clock_jump_reanchors_session_session_start() {
        // Regression for backward clock steps: calling append_session with a
        // reversed interval must be a no-op rather than corrupt data.
        let (_directory, store) = test_store();
        let app = AppInfo {
            executable: "test.exe".into(),
            display_name: "Test".into(),
            process_path: "C:\\test.exe".into(),
            category: "其他".into(),
            ignored: false,
            continue_tracking_while_idle: false,
        };
        store.append_session(&app, 5_000, 2_000).unwrap();
        let count: i64 = store
            .connection
            .lock()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn bucket_milliseconds_clips_sessions_to_each_bucket() {
        let buckets = [(0, 100), (100, 200), (200, 300)];

        assert_eq!(
            Store::bucket_milliseconds(&[(50, 250)], &buckets),
            [50, 100, 50]
        );
        assert_eq!(
            Store::bucket_milliseconds(&[(0, 10), (290, 300)], &buckets),
            [10, 0, 10]
        );
        assert_eq!(
            Store::bucket_milliseconds(&[(300, 400), (-50, 0)], &buckets),
            [0, 0, 0]
        );
    }

    #[test]
    fn bucketed_summaries_match_clipped_totals_across_boundaries() {
        let (_directory, store) = test_store();
        insert_session(
            &store,
            local_ms(2026, 6, 30, 23, 30, 0),
            local_ms(2026, 7, 1, 0, 30, 0),
        );
        insert_session(
            &store,
            local_ms(2026, 7, 2, 8, 0, 0),
            local_ms(2026, 7, 2, 9, 15, 0),
        );

        let range = store.range_summary("2026-06-30", "2026-07-02").unwrap();
        assert_eq!(
            range
                .days
                .iter()
                .map(|item| (item.name.as_str(), item.seconds))
                .collect::<Vec<_>>(),
            [("06/30", 1_800), ("07/01", 1_800), ("07/02", 4_500)]
        );

        let months = store.all_summary().unwrap().months;
        assert_eq!(
            months
                .iter()
                .map(|item| (item.name.as_str(), item.seconds))
                .collect::<Vec<_>>(),
            [("2026/06", 1_800), ("2026/07", 6_300)]
        );

        let hours = store.day_summary("2026-07-02").unwrap().hours;
        assert_eq!(hours.len(), 24);
        assert_eq!(
            hours
                .iter()
                .filter(|item| item.seconds > 0)
                .map(|item| (item.name.as_str(), item.seconds))
                .collect::<Vec<_>>(),
            [("08:00", 3_600), ("09:00", 900)]
        );
    }

    #[test]
    fn rule_cache_serves_repeats_but_refreshes_after_updates() {
        let (_directory, store) = test_store();
        store.rule_for("test.exe", "Test", "C:\\test.exe").unwrap();
        let category = store.create_category("影音", "#12ABEF").unwrap();

        // A repeat call for the same path is served from the cache.
        assert_eq!(
            store
                .rule_for("test.exe", "Test", "C:\\test.exe")
                .unwrap()
                .category,
            "其他"
        );

        store
            .update_rule(
                "test.exe",
                &AppRulePatch {
                    display_name: Some("Custom".into()),
                    category_id: Some(category.id),
                    category_id_changed: true,
                    ignored: Some(true),
                    continue_tracking_while_idle: None,
                },
            )
            .unwrap();
        let refreshed = store.rule_for("test.exe", "Test", "C:\\test.exe").unwrap();
        assert_eq!(refreshed.display_name, "Custom");
        assert_eq!(refreshed.category, "影音");
        assert!(refreshed.ignored);

        store.delete_category(category.id).unwrap();
        assert_eq!(
            store
                .rule_for("test.exe", "Test", "C:\\test.exe")
                .unwrap()
                .category,
            "其他"
        );

        // A moved executable bypasses the cache so the stored path is refreshed.
        let moved = store
            .rule_for("test.exe", "Test", "D:\\moved\\test.exe")
            .unwrap();
        assert_eq!(moved.process_path, "D:\\moved\\test.exe");
        assert_eq!(moved.display_name, "Custom");
    }

    #[test]
    fn summary_sums_milliseconds_before_converting_to_seconds() {
        let (_directory, store) = test_store();
        let start = local_ms(2026, 7, 13, 12, 0, 0);
        for index in 0..3 {
            let session_start = start + index as i64 * 1_000;
            store
                .connection
                .lock()
                .execute(
                    "INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at) VALUES ('test.exe', 'Test', 'C:\\test.exe', ?1, ?2)",
                    params![session_start, session_start + 400],
                )
                .unwrap();
        }
        assert_eq!(store.day_summary("2026-07-13").unwrap().total_seconds, 1);
    }

    #[test]
    fn day_summary_splits_sessions_across_hours() {
        let (_directory, store) = test_store();
        insert_session(
            &store,
            local_ms(2026, 7, 13, 10, 59, 0),
            local_ms(2026, 7, 13, 11, 1, 0),
        );

        let summary = store.day_summary("2026-07-13").unwrap();

        assert_eq!(summary.total_seconds, 120);
        assert_eq!(summary.hours.len(), 24);
        assert_eq!(
            summary
                .hours
                .iter()
                .filter(|item| item.seconds > 0)
                .map(|item| (item.name.as_str(), item.seconds))
                .collect::<Vec<_>>(),
            [("10:00", 60), ("11:00", 60)]
        );
    }

    #[test]
    fn application_summaries_are_not_truncated() {
        let (_directory, store) = test_store();
        let start = local_ms(2026, 7, 13, 12, 0, 0);
        for index in 0..12 {
            let app_start = start + index as i64 * 2_000;
            insert_app_session(&store, index, app_start, app_start + 1_000);
        }

        assert_eq!(
            store.day_summary("2026-07-13").unwrap().applications.len(),
            12
        );
        assert_eq!(
            store
                .range_summary("2026-07-13", "2026-07-13")
                .unwrap()
                .applications
                .len(),
            12
        );
        assert_eq!(store.all_summary().unwrap().applications.len(), 12);
    }

    #[test]
    fn all_summary_splits_sessions_across_months() {
        let (_directory, store) = test_store();
        insert_session(
            &store,
            local_ms(2026, 6, 30, 23, 59, 30),
            local_ms(2026, 7, 1, 0, 0, 30),
        );

        let summary = store.all_summary().unwrap();

        assert_eq!(
            summary
                .months
                .iter()
                .map(|item| (item.name.as_str(), item.seconds))
                .collect::<Vec<_>>(),
            [("2026/06", 30), ("2026/07", 30)]
        );
        assert_eq!(summary.applications[0].seconds, 60);
    }

    #[test]
    fn summaries_exclude_applications_marked_as_ignored() {
        let (_directory, store) = test_store();
        let kept = local_ms(2026, 7, 13, 9, 0, 0);
        let hidden = local_ms(2026, 7, 13, 14, 0, 0);
        insert_named_session(&store, "keep.exe", "Keep", kept, kept + 600_000);
        insert_named_session(&store, "hide.exe", "Hide", hidden, hidden + 300_000);
        mark_ignored(&store, "hide.exe", "Hide");

        let day = store.day_summary("2026-07-13").unwrap();
        assert_eq!(day.total_seconds, 600);
        assert_eq!(
            day.applications
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["Keep"]
        );
        assert_eq!(
            day.categories.iter().map(|item| item.seconds).sum::<i64>(),
            600
        );
        // The hourly chart is bucketed separately and must agree.
        assert_eq!(day.hours.iter().map(|item| item.seconds).sum::<i64>(), 600);
        assert!(day.hours.iter().all(|item| item.name != "14:00" || item.seconds == 0));

        let range = store.range_summary("2026-07-13", "2026-07-13").unwrap();
        assert_eq!(range.total_seconds, 600);
        assert_eq!(range.days.iter().map(|item| item.seconds).sum::<i64>(), 600);
        assert_eq!(range.applications.len(), 1);
        assert_eq!(
            range
                .categories
                .iter()
                .map(|item| item.seconds)
                .sum::<i64>(),
            600
        );

        let all = store.all_summary().unwrap();
        assert_eq!(all.total_seconds, 600);
        assert_eq!(all.months.iter().map(|item| item.seconds).sum::<i64>(), 600);
        assert_eq!(all.applications.len(), 1);
        assert_eq!(
            all.categories.iter().map(|item| item.seconds).sum::<i64>(),
            600
        );
    }

    #[test]
    fn clearing_the_ignore_flag_brings_the_history_back() {
        let (_directory, store) = test_store();
        let start = local_ms(2026, 7, 13, 9, 0, 0);
        insert_named_session(&store, "hide.exe", "Hide", start, start + 300_000);
        mark_ignored(&store, "hide.exe", "Hide");
        assert_eq!(store.day_summary("2026-07-13").unwrap().total_seconds, 0);

        store
            .update_rule(
                "hide.exe",
                &AppRulePatch {
                    display_name: None,
                    category_id: None,
                    category_id_changed: false,
                    ignored: Some(false),
                    continue_tracking_while_idle: None,
                },
            )
            .unwrap();

        assert_eq!(store.day_summary("2026-07-13").unwrap().total_seconds, 300);
    }

    #[test]
    fn recorded_bounds_skip_ignored_applications() {
        let (_directory, store) = test_store();
        let ignored = local_ms(2026, 7, 12, 10, 0, 0);
        let visible = local_ms(2026, 7, 20, 10, 0, 0);
        insert_named_session(&store, "hide.exe", "Hide", ignored, ignored + 60_000);
        insert_named_session(&store, "keep.exe", "Keep", visible, visible + 60_000);
        mark_ignored(&store, "hide.exe", "Hide");

        let bounds = store.recorded_bounds().unwrap().unwrap();
        assert_eq!(bounds.first_date, "2026-07-20");
        assert_eq!(bounds.last_date, "2026-07-20");
    }

    #[test]
    fn range_total_matches_breakdowns_and_ignores_days_outside_the_window() {
        let (_directory, store) = test_store();
        // Two days of usage plus a session that must stay out of the window.
        insert_session(
            &store,
            local_ms(2026, 7, 13, 9, 0, 0),
            local_ms(2026, 7, 13, 9, 30, 30),
        );
        insert_session(
            &store,
            local_ms(2026, 7, 14, 22, 0, 0),
            local_ms(2026, 7, 14, 22, 10, 30),
        );
        insert_session(
            &store,
            local_ms(2026, 7, 20, 10, 0, 0),
            local_ms(2026, 7, 20, 11, 0, 0),
        );

        let summary = store.range_summary("2026-07-13", "2026-07-14").unwrap();

        // The headline total is the clipped window sum, not a sum of per-day
        // values that each lose their sub-second remainder.
        assert_eq!(summary.total_seconds, 1_830 + 630);
        assert_eq!(
            summary.days.iter().map(|item| item.seconds).sum::<i64>(),
            1_830 + 630
        );
        assert_eq!(
            summary
                .categories
                .iter()
                .map(|item| item.seconds)
                .sum::<i64>(),
            summary.total_seconds
        );
        assert_eq!(
            summary
                .applications
                .iter()
                .map(|item| item.seconds)
                .sum::<i64>(),
            summary.total_seconds
        );
    }

    #[test]
    fn range_total_does_not_drift_when_days_have_sub_second_remainders() {
        let (_directory, store) = test_store();
        // 1.5s on each of two days: per-day flooring would report 2s total.
        for day in [13, 14] {
            let start = local_ms(2026, 7, day, 8, 0, 0);
            store
                .connection
                .lock()
                .execute(
                    "INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at) VALUES ('test.exe', 'Test', 'C:\\test.exe', ?1, ?2)",
                    params![start, start + 1_500],
                )
                .unwrap();
        }

        let summary = store.range_summary("2026-07-13", "2026-07-14").unwrap();

        assert_eq!(summary.days.iter().map(|item| item.seconds).sum::<i64>(), 2);
        assert_eq!(summary.total_seconds, 3);
        assert_eq!(summary.applications[0].seconds, 3);
    }

    #[test]
    fn all_summary_reports_total_matching_its_breakdowns() {
        let (_directory, store) = test_store();
        insert_session(
            &store,
            local_ms(2026, 6, 30, 23, 59, 30),
            local_ms(2026, 7, 1, 0, 0, 30),
        );
        insert_session(
            &store,
            local_ms(2026, 7, 5, 10, 0, 0),
            local_ms(2026, 7, 5, 10, 5, 0),
        );

        let summary = store.all_summary().unwrap();

        assert_eq!(summary.total_seconds, 60 + 300);
        assert_eq!(
            summary
                .applications
                .iter()
                .map(|item| item.seconds)
                .sum::<i64>(),
            summary.total_seconds
        );
    }

    #[test]
    fn recorded_bounds_report_the_local_dates_that_hold_usage() {
        let (_directory, store) = test_store();
        assert!(store.recorded_bounds().unwrap().is_none());

        insert_session(
            &store,
            local_ms(2026, 7, 12, 23, 59, 0),
            local_ms(2026, 7, 13, 0, 1, 0),
        );
        insert_session(
            &store,
            local_ms(2026, 7, 20, 8, 0, 0),
            local_ms(2026, 7, 20, 9, 0, 0),
        );

        let bounds = store.recorded_bounds().unwrap().unwrap();
        assert_eq!(bounds.first_date, "2026-07-12");
        assert_eq!(bounds.last_date, "2026-07-20");
    }

    #[test]
    fn range_summary_includes_both_dates_and_clips_boundaries() {
        let (_directory, store) = test_store();
        insert_session(
            &store,
            local_ms(2026, 7, 12, 23, 59, 30),
            local_ms(2026, 7, 13, 0, 0, 30),
        );
        insert_session(
            &store,
            local_ms(2026, 7, 14, 23, 59, 30),
            local_ms(2026, 7, 15, 0, 0, 30),
        );

        let summary = store.range_summary("2026-07-13", "2026-07-14").unwrap();

        assert_eq!(
            summary
                .days
                .iter()
                .map(|item| (item.name.as_str(), item.seconds))
                .collect::<Vec<_>>(),
            [("07/13", 30), ("07/14", 30)]
        );
        assert_eq!(summary.applications[0].seconds, 60);
        assert!(store.range_summary("2026-07-15", "2026-07-14").is_err());
    }

    #[test]
    fn rule_for_refreshes_path_without_losing_custom_name() {
        let (_directory, store) = test_store();
        store
            .rule_for("test.exe", "Test", "C:\\old\\test.exe")
            .unwrap();
        store
            .update_rule(
                "test.exe",
                &AppRulePatch {
                    display_name: Some("Custom".into()),
                    category_id: None,
                    category_id_changed: false,
                    ignored: None,
                    continue_tracking_while_idle: Some(true),
                },
            )
            .unwrap();

        let rule = store
            .rule_for("test.exe", "Test", "D:\\new\\test.exe")
            .unwrap();

        assert_eq!(rule.display_name, "Custom");
        assert_eq!(rule.process_path, "D:\\new\\test.exe");
        assert!(rule.continue_tracking_while_idle);
        store
            .update_rule(
                "test.exe",
                &AppRulePatch {
                    display_name: None,
                    category_id: None,
                    category_id_changed: false,
                    ignored: Some(true),
                    continue_tracking_while_idle: None,
                },
            )
            .unwrap();
        let saved = &store.rules().unwrap()[0];
        assert_eq!(saved.display_name, "Custom");
        assert!(saved.ignored);
        assert!(saved.continue_tracking_while_idle);
    }

    #[test]
    fn icon_paths_prefer_the_current_rule_path_and_keep_recent_fallbacks() {
        let (_directory, store) = test_store();
        let start = local_ms(2026, 7, 13, 12, 0, 0);
        store
            .rule_for("icon.exe", "Icon", "D:\\current\\icon.exe")
            .unwrap();
        {
            let connection = store.connection.lock();
            connection
                .execute(
                    "INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params!["icon.exe", "Icon", "C:\\old\\icon.exe", start, start + 1_000],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params!["icon.exe", "Icon", "E:\\recent\\icon.exe", start + 2_000, start + 3_000],
                )
                .unwrap();
        }

        assert_eq!(
            store.icon_paths("icon.exe").unwrap(),
            [
                "D:\\current\\icon.exe",
                "E:\\recent\\icon.exe",
                "C:\\old\\icon.exe",
            ]
        );
        let applications = store.all_summary().unwrap().applications;
        assert_eq!(
            applications[0].process_path.as_deref(),
            Some("D:\\current\\icon.exe")
        );
    }

    #[test]
    fn open_adds_idle_tracking_policy_to_existing_rule_schema() {
        let directory = tempfile::tempdir().unwrap();
        let connection = Connection::open(directory.path().join(DATABASE_FILENAME)).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE app_rules (
                    executable TEXT PRIMARY KEY,
                    display_name TEXT NOT NULL,
                    process_path TEXT NOT NULL,
                    category_id INTEGER,
                    ignored INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
        drop(connection);

        let store = Store::open(directory.path()).unwrap();
        let rule = store.rule_for("test.exe", "Test", "C:\\test.exe").unwrap();

        assert!(!rule.continue_tracking_while_idle);
    }

    #[test]
    fn categories_can_be_created_and_deleted_without_returning() {
        let (directory, store) = test_store();
        let category = store.create_category("影音", "#12abEF").unwrap();
        assert_eq!(category.color, "#12ABEF");
        assert!(store.create_category("影音", "#000000").is_err());
        assert!(store.create_category("无效颜色", "blue").is_err());
        assert!(store.create_category("其他", "#8391A5").is_err());

        store
            .rule_for("video.exe", "Video", "C:\\video.exe")
            .unwrap();
        store
            .update_rule(
                "video.exe",
                &AppRulePatch {
                    display_name: None,
                    category_id: Some(category.id),
                    category_id_changed: true,
                    ignored: None,
                    continue_tracking_while_idle: Some(true),
                },
            )
            .unwrap();
        store.delete_category(category.id).unwrap();
        let rule = &store.rules().unwrap()[0];
        assert_eq!(rule.category_id, None);
        assert!(rule.continue_tracking_while_idle);

        let default_id = store
            .categories()
            .unwrap()
            .into_iter()
            .find(|value| value.name == "工作")
            .unwrap()
            .id;
        store.delete_category(default_id).unwrap();
        {
            let connection = store.connection.lock();
            connection
                .execute(
                    "INSERT INTO categories(name, color) VALUES ('其他', '#8391A5')",
                    [],
                )
                .unwrap();
            let reserved_id = connection.last_insert_rowid();
            connection
                .execute(
                    "UPDATE app_rules SET category_id = ?1 WHERE executable = 'video.exe'",
                    params![reserved_id],
                )
                .unwrap();
            connection
                .execute_batch(
                    "INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at)
                     VALUES ('video.exe', 'Video', 'C:\\video.exe', 1000, 2000);
                     INSERT INTO sessions(executable, display_name, process_path, started_at, ended_at)
                     VALUES ('other.exe', 'Other', 'C:\\other.exe', 2000, 3000);",
                )
                .unwrap();
        }
        drop(store);

        let reopened = Store::open(directory.path()).unwrap();
        assert!(!reopened
            .categories()
            .unwrap()
            .iter()
            .any(|value| value.name == "工作"));
        assert!(!reopened
            .categories()
            .unwrap()
            .iter()
            .any(|value| value.name == "其他"));
        assert_eq!(reopened.rules().unwrap()[0].category_id, None);
        let summary = reopened.all_summary().unwrap();
        assert_eq!(summary.categories.len(), 1);
        assert_eq!(summary.categories[0].name, "其他");
        assert_eq!(summary.categories[0].seconds, 2);
    }

    #[test]
    fn append_session_does_not_merge_across_another_application() {
        let (_directory, store) = test_store();
        let first = AppInfo {
            executable: "a.exe".into(),
            display_name: "A".into(),
            process_path: "C:\\a.exe".into(),
            category: "其他".into(),
            ignored: false,
            continue_tracking_while_idle: false,
        };
        let other = AppInfo {
            executable: "b.exe".into(),
            display_name: "B".into(),
            process_path: "C:\\b.exe".into(),
            category: "其他".into(),
            ignored: false,
            continue_tracking_while_idle: false,
        };
        store.append_session(&first, 1_000, 2_000).unwrap();
        store.append_session(&other, 2_000, 2_500).unwrap();
        store.append_session(&first, 2_500, 3_000).unwrap();

        let count: i64 = store
            .connection
            .lock()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }
}
