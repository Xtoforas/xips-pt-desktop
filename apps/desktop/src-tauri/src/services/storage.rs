use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{
    params, Connection, OptionalExtension, Result as SqlResult, Transaction, TransactionBehavior,
};
use uuid::Uuid;

use crate::db::INITIAL_MIGRATION_SQL;
use crate::models::api::TournamentFormat;
use crate::models::{DEFAULT_GAME_VERSION, DEFAULT_SERVER_NAME, DEFAULT_SERVER_PROFILE_ID, DEFAULT_SERVER_URL};
use crate::models::local_state::{
    AddDiagnosticEventInput, AddWatchRootInput, DesktopPreferences, DesktopSnapshot,
    LocalDetectedFile, LocalDiagnosticEvent, LocalFormatRule, LocalServerProfile,
    LocalUploadAttempt, LocalUploadJob, LocalWatchRoot, SaveFormatRuleInput,
    SaveServerProfileInput, SessionUser, UpdatePreferencesInput,
};
use crate::services::league;
use crate::services::scanner::{self, FormatRuleMatch, ScanResult};

fn now_iso() -> String {
    let now = std::time::SystemTime::now();
    let datetime = chrono_like::to_iso_string(now);
    datetime
}

pub fn ensure_db(db_path: &Path) -> Result<(), String> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let connection = Connection::open(db_path).map_err(|error| error.to_string())?;
    migrate(&connection).map_err(|error| error.to_string())?;
    ensure_default_server_profile(&connection)?;
    Ok(())
}

/// True when `value` is the built-in XiPS server address, ignoring case,
/// surrounding whitespace, and trailing slashes.
pub fn is_default_server_url(value: &str) -> bool {
    value
        .trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(DEFAULT_SERVER_URL)
}

/// Id of the profile holding the default server URL (oldest first), if any.
fn find_default_profile_id(connection: &Connection) -> Result<Option<String>, String> {
    let mut statement = connection
        .prepare("SELECT profile_id, base_url FROM server_profiles ORDER BY created_at ASC")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(|error| error.to_string())?
        .collect::<SqlResult<Vec<(String, String)>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .find(|(_, base_url)| is_default_server_url(base_url))
        .map(|(profile_id, _)| profile_id))
}

/// Makes sure the built-in XiPS profile exists and that the selection points
/// at a real profile. Idempotent; never touches other profiles or their data.
/// Returns the default profile id.
pub fn ensure_default_server_profile(connection: &Connection) -> Result<String, String> {
    let default_id = match find_default_profile_id(connection)? {
        Some(profile_id) => profile_id,
        None => {
            let now = now_iso();
            connection
                .execute(
                    "
          INSERT INTO server_profiles (profile_id, profile_name, base_url, game_version, created_at, updated_at)
          VALUES (?1, ?2, ?3, ?4, ?5, ?5)
          ",
                    params![
                        DEFAULT_SERVER_PROFILE_ID,
                        DEFAULT_SERVER_NAME,
                        DEFAULT_SERVER_URL,
                        DEFAULT_GAME_VERSION,
                        now
                    ],
                )
                .map_err(|error| error.to_string())?;
            DEFAULT_SERVER_PROFILE_ID.to_string()
        }
    };
    let selected = load_setting(connection, "selected_profile_id")
        .map_err(|error| error.to_string())?;
    let selection_valid = !selected.is_empty()
        && connection
            .query_row(
                "SELECT 1 FROM server_profiles WHERE profile_id = ?1",
                params![selected],
                |_| Ok(()),
            )
            .is_ok();
    if !selection_valid {
        save_setting(connection, "selected_profile_id", &default_id)
            .map_err(|error| error.to_string())?;
    }
    Ok(default_id)
}

/// Validates a server address. Returns the normalized URL and an optional
/// warning to show the user.
pub fn validate_server_url(value: &str) -> Result<(String, Option<String>), String> {
    let normalized = normalize_base_url(value);
    let parsed = reqwest::Url::parse(&normalized)
        .map_err(|_| "Server address must start with http:// or https://.".to_string())?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err("Server address must start with http:// or https://.".to_string());
    }
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "Server address needs a host name.".to_string())?;
    let warning = if scheme == "http" && host != "localhost" && host != "127.0.0.1" {
        Some(
            "This server uses plain http, so your sign-in isn't encrypted in transit. Use https unless this is a local test server."
                .to_string(),
        )
    } else {
        None
    };
    Ok((normalized, warning))
}

pub fn open_db(db_path: &Path) -> Result<Connection, String> {
    Connection::open(db_path).map_err(|error| error.to_string())
}

/// Takes the write lock up front, so reads inside the transaction can't go stale before its writes.
fn begin_write(connection: &mut Connection) -> Result<Transaction<'_>, String> {
    connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())
}

fn migrate(connection: &Connection) -> SqlResult<()> {
    connection.execute_batch(INITIAL_MIGRATION_SQL)?;
    ensure_table_column(
        connection,
        "detected_files",
        "tournament_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_table_column(
        connection,
        "detected_files",
        "local_presence",
        "TEXT NOT NULL DEFAULT 'present'",
    )?;
    ensure_table_column(
        connection,
        "upload_jobs",
        "tournament_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_table_column(
        connection,
        "upload_jobs",
        "local_presence",
        "TEXT NOT NULL DEFAULT 'present'",
    )?;
    ensure_table_column(
        connection,
        "detected_files",
        "staged_path",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_table_column(
        connection,
        "detected_files",
        "team_count",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_table_column(
        connection,
        "detected_files",
        "source_modified_at",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_table_column(
        connection,
        "upload_jobs",
        "staged_path",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_table_column(
        connection,
        "upload_jobs",
        "team_count",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_table_column(
        connection,
        "upload_jobs",
        "source_modified_at",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_upload_job_column(connection, "server_status", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "remote_checksum", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "last_request_id", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "duplicate_reason", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "ignored_from_state", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "next_retry_after", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "queued_at", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "processing_at", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "parsed_at", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "refreshing_at", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "completed_at", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "failed_at", "TEXT NOT NULL DEFAULT ''")?;
    ensure_upload_job_column(connection, "upload_batch_id", "TEXT NOT NULL DEFAULT ''")?;
    ensure_table_column(
        connection,
        "server_profiles",
        "game_version",
        "TEXT NOT NULL DEFAULT 'ootp27'",
    )?;
    repair_cached_format_payloads(connection)?;
    Ok(())
}

/// The signed-in profile id and the polling interval: all the dispatcher needs per tick.
pub fn load_dispatcher_settings(db_path: &Path) -> Result<(String, u32), String> {
    let connection = open_db(db_path)?;
    Ok((
        load_setting(&connection, "auth_profile_id")?,
        load_preferences(&connection)?.polling_interval_seconds,
    ))
}

/// Tells whether any other connection has written to the database since the last check.
/// Must be kept open: SQLite's data_version only compares within one connection.
pub struct ChangeProbe {
    connection: Connection,
    last_version: Option<i64>,
}

impl ChangeProbe {
    pub fn open(db_path: &Path) -> Result<Self, String> {
        Ok(Self {
            connection: open_db(db_path)?,
            last_version: None,
        })
    }

    /// True on the first call, and whenever the version can't be read.
    pub fn changed(&mut self) -> bool {
        let version = self
            .connection
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .ok();
        let changed = version.is_none() || version != self.last_version;
        self.last_version = version;
        changed
    }
}

pub fn load_snapshot(db_path: &Path) -> Result<DesktopSnapshot, String> {
    let connection = open_db(db_path)?;
    let profiles = load_profiles(&connection)?;
    let selected_profile_id = load_setting(&connection, "selected_profile_id")?;
    let auth_profile_id = load_setting(&connection, "auth_profile_id")?;
    let auth_user = load_auth_user(&connection)?;
    let token_expires_at = auth_user
        .as_ref()
        .map(|_| load_setting(&connection, "token_expires_at"))
        .transpose()?
        .unwrap_or_default();
    let watch_roots = load_watch_roots(&connection)?;
    let format_rules = load_format_rules(&connection)?;
    let detected_files = load_detected_files(&connection)?;
    let upload_jobs = load_upload_jobs(&connection)?;
    let upload_attempts = load_upload_attempts(&connection)?;
    let preferences = load_preferences(&connection)?;
    let diagnostics = load_diagnostics(&connection)?;
    let cached_formats = load_cached_formats(&connection)?;

    Ok(DesktopSnapshot {
        profiles,
        selected_profile_id,
        auth_profile_id,
        auth_user,
        token_expires_at,
        watch_roots,
        format_rules,
        detected_files,
        upload_jobs,
        upload_attempts,
        preferences,
        diagnostics,
        cached_formats,
    })
}

pub fn save_server_profile(
    db_path: &Path,
    input: SaveServerProfileInput,
) -> Result<Option<String>, String> {
    let connection = open_db(db_path)?;
    let (base_url, warning) = validate_server_url(&input.base_url)?;
    if input.name.trim().is_empty() {
        return Err("Server name can't be empty.".to_string());
    }
    let profile_id = input.id.unwrap_or_else(|| Uuid::new_v4().to_string());
    let existing_url = connection
        .query_row(
            "SELECT base_url FROM server_profiles WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get::<_, String>(0),
        )
        .ok();
    if existing_url.is_some_and(|url| is_default_server_url(&url))
        && !is_default_server_url(&base_url)
    {
        return Err(
            "The built-in XiPS server's address can't be changed. Add a new server instead."
                .to_string(),
        );
    }
    let now = now_iso();
    let existing_created_at = connection
        .query_row(
            "SELECT created_at FROM server_profiles WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get::<_, String>(0),
        )
        .ok();
    let created_at = existing_created_at.unwrap_or_else(|| now.clone());
    let game_version = normalize_game_version(input.game_version.as_deref());
    connection
        .execute(
            "
      INSERT INTO server_profiles (profile_id, profile_name, base_url, game_version, created_at, updated_at)
      VALUES (?1, ?2, ?3, ?4, ?5, ?6)
      ON CONFLICT(profile_id) DO UPDATE SET
        profile_name = excluded.profile_name,
        base_url = excluded.base_url,
        game_version = excluded.game_version,
        updated_at = excluded.updated_at
      ",
            params![
                profile_id,
                input.name.trim(),
                base_url,
                game_version,
                created_at,
                now
            ],
        )
        .map_err(|error| error.to_string())?;
    save_setting(&connection, "selected_profile_id", &profile_id)
        .map_err(|error| error.to_string())?;
    Ok(warning)
}

pub fn delete_server_profile(db_path: &Path, profile_id: &str) -> Result<(), String> {
    let connection = open_db(db_path)?;
    let target_url = connection
        .query_row(
            "SELECT base_url FROM server_profiles WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get::<_, String>(0),
        )
        .ok();
    if target_url.is_some_and(|url| is_default_server_url(&url)) {
        return Err("The built-in XiPS server can't be removed.".to_string());
    }
    connection
        .execute(
            "DELETE FROM server_profiles WHERE profile_id = ?1",
            params![profile_id],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "DELETE FROM watch_roots WHERE profile_id = ?1",
            params![profile_id],
        )
        .map_err(|error| error.to_string())?;
    let selected_profile_id =
        load_setting(&connection, "selected_profile_id").map_err(|error| error.to_string())?;
    if selected_profile_id == profile_id {
        let default_id = ensure_default_server_profile(&connection)?;
        save_setting(&connection, "selected_profile_id", &default_id)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn use_default_server_profile(db_path: &Path) -> Result<(), String> {
    let connection = open_db(db_path)?;
    let default_id = ensure_default_server_profile(&connection)?;
    save_setting(&connection, "selected_profile_id", &default_id)
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn select_server_profile(db_path: &Path, profile_id: &str) -> Result<(), String> {
    let connection = open_db(db_path)?;
    save_setting(&connection, "selected_profile_id", profile_id)
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn add_watch_root(db_path: &Path, input: AddWatchRootInput) -> Result<(), String> {
    let connection = open_db(db_path)?;
    let watch_root_id = Uuid::new_v4().to_string();
    let now = now_iso();
    connection
    .execute(
      "
      INSERT INTO watch_roots (watch_root_id, profile_id, path, recursive, paused, created_at, updated_at)
      VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
      ",
      params![
        watch_root_id,
        input.profile_id,
        input.path.trim(),
        if input.recursive { 1 } else { 0 },
        now,
        now
      ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn save_format_rule(
    db_path: &Path,
    input: SaveFormatRuleInput,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    let format_rule_id = Uuid::new_v4().to_string();
    let now = now_iso();
    connection
        .execute(
            "
      INSERT INTO format_rules (
        format_rule_id,
        profile_id,
        watch_root_id,
        match_type,
        pattern,
        format_id,
        format_name,
        created_at,
        updated_at
      )
      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
      ",
            params![
                format_rule_id,
                input.profile_id,
                input.watch_root_id,
                input.match_type,
                input.pattern.trim(),
                input.format_id,
                input.format_name,
                now,
                now
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn delete_format_rule(db_path: &Path, format_rule_id: &str) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "DELETE FROM format_rules WHERE format_rule_id = ?1",
            params![format_rule_id],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn delete_watch_root(db_path: &Path, watch_root_id: &str) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "DELETE FROM watch_roots WHERE watch_root_id = ?1",
            params![watch_root_id],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn toggle_watch_root(
    db_path: &Path,
    watch_root_id: &str,
    paused: bool,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "UPDATE watch_roots SET paused = ?2, updated_at = ?3 WHERE watch_root_id = ?1",
            params![watch_root_id, if paused { 1 } else { 0 }, now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn update_preferences(
    db_path: &Path,
    input: UpdatePreferencesInput,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    save_setting(
        &connection,
        "preferences_json",
        &serde_json::to_string(&DesktopPreferences {
            launch_at_login: input.launch_at_login,
            close_to_tray: input.close_to_tray,
            polling_interval_seconds: input.polling_interval_seconds,
            diagnostics_retention_days: input.diagnostics_retention_days,
            dismiss_automation_rule_readiness: input.dismiss_automation_rule_readiness,
            dismiss_completed_readiness_card: input.dismiss_completed_readiness_card,
        })
        .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn assign_detected_file_format(
    db_path: &Path,
    detected_file_id: &str,
    format_id: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    let cached_formats = load_cached_formats(&connection)?;
    let detected_team_count = connection
        .query_row(
            "SELECT team_count FROM detected_files WHERE detected_file_id = ?1 LIMIT 1",
            params![detected_file_id],
            |result| result.get::<_, u32>(0),
        )
        .map_err(|error| error.to_string())?;
    ensure_format_matches_team_count(&cached_formats, format_id, detected_team_count)?;
    connection
        .execute(
            "
      UPDATE detected_files
      SET format_id = ?2,
          tournament_id = '',
          local_state = 'queued_local',
          updated_at = ?3
      WHERE detected_file_id = ?1
      ",
            params![detected_file_id, format_id, now_iso()],
        )
        .map_err(|error| error.to_string())?;

    let row = connection
        .query_row(
            "SELECT profile_id, path, team_count, checksum, source_modified_at FROM detected_files WHERE detected_file_id = ?1 LIMIT 1",
            params![detected_file_id],
            |result| {
                Ok((
                    result.get::<_, String>(0)?,
                    result.get::<_, String>(1)?,
                    result.get::<_, u32>(2)?,
                    result.get::<_, String>(3)?,
                    result.get::<_, String>(4)?,
                ))
            },
        )
        .map_err(|error| error.to_string())?;

    connection
        .execute(
            "
      UPDATE upload_jobs
      SET format_id = ?3,
          tournament_id = '',
          local_state = 'queued_local',
          updated_at = ?7
      WHERE profile_id = ?1
        AND path = ?2
        AND team_count = ?4
        AND checksum = ?5
        AND source_modified_at = ?6
      ",
            params![row.0, row.1, format_id, row.2, row.3, row.4, now_iso()],
        )
        .map_err(|error| error.to_string())?;

    Ok(())
}

pub fn assign_detected_file_tournament(
    db_path: &Path,
    detected_file_id: &str,
    tournament_id: &str,
) -> Result<(), String> {
    let normalized_tournament_id = tournament_id.trim();
    if normalized_tournament_id.len() < 3 || normalized_tournament_id.len() > 7 {
        return Err(String::from("tournament_id_invalid"));
    }
    if !normalized_tournament_id
        .chars()
        .all(|value| value.is_ascii_digit())
    {
        return Err(String::from("tournament_id_invalid"));
    }

    let connection = open_db(db_path)?;
    let cached_formats = load_cached_formats(&connection)?;
    let detected_team_count = connection
        .query_row(
            "SELECT team_count FROM detected_files WHERE detected_file_id = ?1 LIMIT 1",
            params![detected_file_id],
            |result| result.get::<_, u32>(0),
        )
        .map_err(|error| error.to_string())?;
    let matched_format = match_format_for_tournament_id(
        &cached_formats,
        normalized_tournament_id,
        detected_team_count,
    )?;

    connection
        .execute(
            "
      UPDATE detected_files
      SET format_id = ?2,
          tournament_id = ?3,
          local_state = 'queued_local',
          updated_at = ?4
      WHERE detected_file_id = ?1
      ",
            params![
                detected_file_id,
                matched_format.id,
                normalized_tournament_id,
                now_iso()
            ],
        )
        .map_err(|error| error.to_string())?;

    let row = connection
        .query_row(
            "SELECT profile_id, path, team_count, checksum, source_modified_at FROM detected_files WHERE detected_file_id = ?1 LIMIT 1",
            params![detected_file_id],
            |result| {
                Ok((
                    result.get::<_, String>(0)?,
                    result.get::<_, String>(1)?,
                    result.get::<_, u32>(2)?,
                    result.get::<_, String>(3)?,
                    result.get::<_, String>(4)?,
                ))
            },
        )
        .map_err(|error| error.to_string())?;

    connection
        .execute(
            "
      UPDATE upload_jobs
      SET format_id = ?3,
          tournament_id = ?4,
          local_state = 'queued_local',
          updated_at = ?8
      WHERE profile_id = ?1
        AND path = ?2
        AND team_count = ?5
        AND checksum = ?6
        AND source_modified_at = ?7
      ",
            params![
                row.0,
                row.1,
                matched_format.id,
                normalized_tournament_id,
                row.2,
                row.3,
                row.4,
                now_iso()
            ],
        )
        .map_err(|error| error.to_string())?;

    Ok(())
}

fn match_format_for_tournament_id(
    formats: &[TournamentFormat],
    tournament_id: &str,
    team_count: u32,
) -> Result<TournamentFormat, String> {
    // Event formats match an exact tournament id; when one exists the prefix
    // rules are skipped so e.g. 1010006 does not fall into the 101 prefix.
    let exact_formats = formats
        .iter()
        .filter(|format| !format.tournament_id.is_empty() && format.tournament_id == tournament_id)
        .collect::<Vec<&TournamentFormat>>();
    if !exact_formats.is_empty() {
        let mut accepted = exact_formats
            .into_iter()
            .filter(|format| format_matches_team_count(format, team_count));
        let first = accepted
            .next()
            .ok_or_else(|| String::from("tournament_id_format_not_found"))?;
        if accepted.next().is_some() {
            return Err(String::from("tournament_id_prefix_ambiguous"));
        }
        return Ok(first.clone());
    }

    let matched_formats = formats
        .iter()
        .filter(|format| {
            !format.tournament_id_prefix.is_empty()
                && tournament_id.len() == format.tournament_id_prefix.len() + 4
                && tournament_id.starts_with(&format.tournament_id_prefix)
                && format_matches_team_count(format, team_count)
        })
        .cloned()
        .collect::<Vec<TournamentFormat>>();

    if matched_formats.is_empty() {
        return Err(String::from("tournament_id_format_not_found"));
    }
    if matched_formats.len() > 1 {
        return Err(String::from("tournament_id_prefix_ambiguous"));
    }
    Ok(matched_formats[0].clone())
}

fn format_matches_team_count(format: &TournamentFormat, team_count: u32) -> bool {
    team_count == 0 || format.teams_per_tournament == 0 || team_count <= format.teams_per_tournament
}

fn find_format_by_id<'a>(
    formats: &'a [TournamentFormat],
    format_id: &str,
) -> Option<&'a TournamentFormat> {
    formats.iter().find(|format| format.id == format_id)
}

fn format_assignment_matches_team_count(
    formats: &[TournamentFormat],
    format_id: &str,
    team_count: u32,
) -> bool {
    if league::parse_league_format_id(format_id).is_some() {
        return league::league_team_count_ok(team_count);
    }
    format_id.is_empty()
        || team_count == 0
        || find_format_by_id(formats, format_id)
            .map(|format| format_matches_team_count(format, team_count))
            .unwrap_or(false)
}

fn ensure_format_matches_team_count(
    formats: &[TournamentFormat],
    format_id: &str,
    team_count: u32,
) -> Result<(), String> {
    if league::parse_league_format_id(format_id).is_some() {
        return if league::league_team_count_ok(team_count) {
            Ok(())
        } else {
            Err(String::from("league_team_count_mismatch"))
        };
    }
    let Some(format) = find_format_by_id(formats, format_id) else {
        return Err(String::from("format_not_found"));
    };
    if format_matches_team_count(format, team_count) {
        return Ok(());
    }
    Err(String::from("format_team_count_mismatch"))
}

pub fn list_watch_roots_for_profile(
    db_path: &Path,
    profile_id: &str,
) -> Result<Vec<LocalWatchRoot>, String> {
    let connection = open_db(db_path)?;
    let watch_roots = load_watch_roots(&connection)?;
    Ok(watch_roots
        .into_iter()
        .filter(|root| root.profile_id == profile_id)
        .collect())
}

pub fn rescan_active_watch_roots(db_path: &Path) -> Result<usize, String> {
    let connection = open_db(db_path)?;
    let watch_roots = load_watch_roots(&connection)?;
    let active_profile_ids = watch_roots
        .iter()
        .filter(|root| !root.paused)
        .map(|root| root.profile_id.clone())
        .collect::<std::collections::BTreeSet<String>>();
    drop(connection);

    let mut total_detected = 0usize;
    for profile_id in active_profile_ids {
        let watch_roots = list_watch_roots_for_profile(db_path, &profile_id)?;
        let format_rules = list_format_rule_matches_for_profile(db_path, &profile_id)?;
        let scanned = scanner::scan_watch_roots(&watch_roots, &format_rules)?;
        total_detected += scanned.len();
        save_scan_results(db_path, &profile_id, &scanned)?;
    }
    Ok(total_detected)
}

pub fn list_format_rule_matches_for_profile(
    db_path: &Path,
    profile_id: &str,
) -> Result<Vec<FormatRuleMatch>, String> {
    let connection = open_db(db_path)?;
    let rules = load_format_rules(&connection)?;
    Ok(rules
        .into_iter()
        .filter(|rule| rule.profile_id == profile_id)
        .map(|rule| FormatRuleMatch {
            watch_root_id: rule.watch_root_id,
            match_type: rule.match_type,
            pattern: rule.pattern,
            format_id: rule.format_id,
        })
        .collect())
}

pub fn save_scan_results(
    db_path: &Path,
    profile_id: &str,
    rows: &[ScanResult],
) -> Result<(), String> {
    // Copy files before opening the transaction, so a slow disk never holds the write lock.
    let staged_paths = rows
        .iter()
        .map(|row| stage_scan_file(db_path, profile_id, row))
        .collect::<Result<Vec<String>, String>>()?;

    let mut connection = open_db(db_path)?;
    let connection = begin_write(&mut connection)?;
    let cached_formats = load_cached_formats(&connection)?;
    connection
        .execute(
            "UPDATE detected_files SET local_presence = 'missing' WHERE profile_id = ?1",
            params![profile_id],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "UPDATE upload_jobs SET local_presence = 'missing' WHERE profile_id = ?1",
            params![profile_id],
        )
        .map_err(|error| error.to_string())?;

    for (row, staged_path) in rows.iter().zip(staged_paths) {
        let now = now_iso();
        let existing_detected =
            load_detected_file_by_path_and_profile(&connection, profile_id, &row.path)?;
        let existing_upload_job = load_upload_job_by_content(
            &connection,
            profile_id,
            &row.path,
            &row.file_kind,
            &row.checksum,
            &row.source_modified_at,
        )?;

        let inferred_tournament_assignment = if row.file_kind == "stats_export" {
            infer_tournament_assignment_from_filename(
                &cached_formats,
                &row.filename,
                row.team_count,
            )
            .filter(|(format_id, _)| row.format_id.is_empty() || row.format_id == *format_id)
        } else {
            None
        };
        // Tournament matching keeps precedence; league inference only fills the gap.
        let inferred_tournament_assignment = inferred_tournament_assignment.or_else(|| {
            if row.file_kind != "stats_export" {
                return None;
            }
            league::league_format_id_from_filename(&row.filename)
                .filter(|_| league::league_team_count_ok(row.team_count))
                .map(|format_id| (format_id, String::new()))
                .filter(|(format_id, _)| row.format_id.is_empty() || row.format_id == *format_id)
        });
        let row_format_id = if format_assignment_matches_team_count(
            &cached_formats,
            &row.format_id,
            row.team_count,
        ) {
            row.format_id.clone()
        } else {
            String::new()
        };
        let existing_detected_matches_source = existing_detected.as_ref().is_some_and(|detected| {
            same_file_instance(
                &row.checksum,
                &detected.checksum,
                &row.source_modified_at,
                &detected.source_modified_at,
            )
        });
        let existing_upload_format_id = existing_upload_job
            .as_ref()
            .filter(|job| {
                format_assignment_matches_team_count(
                    &cached_formats,
                    &job.format_id,
                    row.team_count,
                )
            })
            .map(|job| job.format_id.clone())
            .unwrap_or_default();
        let existing_detected_format_id = existing_detected
            .as_ref()
            .filter(|detected| {
                existing_detected_matches_source
                    && format_assignment_matches_team_count(
                        &cached_formats,
                        &detected.format_id,
                        row.team_count,
                    )
            })
            .map(|detected| detected.format_id.clone())
            .unwrap_or_default();
        let effective_format_id = if !row_format_id.is_empty() {
            row_format_id
        } else if let Some((format_id, _)) = &inferred_tournament_assignment {
            format_id.clone()
        } else if !existing_upload_format_id.is_empty() {
            existing_upload_format_id.clone()
        } else if !existing_detected_format_id.is_empty() {
            existing_detected_format_id.clone()
        } else {
            String::new()
        };
        let effective_tournament_id =
            if let Some((_, tournament_id)) = &inferred_tournament_assignment {
                tournament_id.clone()
            } else if !existing_upload_format_id.is_empty() {
                existing_upload_job
                    .as_ref()
                    .map(|job| job.tournament_id.clone())
                    .unwrap_or_default()
            } else if !existing_detected_format_id.is_empty() {
                existing_detected
                    .as_ref()
                    .map(|detected| detected.tournament_id.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            };
        let detected_state = derive_detected_file_state(
            &row.file_kind,
            &effective_format_id,
            existing_upload_job.as_ref(),
            &row.validation_error,
        );

        if let Some(detected) = existing_detected {
            connection
                .execute(
                    "
          UPDATE detected_files
          SET watch_root_id = ?2,
              path = ?3,
              staged_path = ?4,
              filename = ?5,
              file_kind = ?6,
              checksum = ?7,
              team_count = ?8,
              source_modified_at = ?9,
              local_state = ?10,
              local_presence = 'present',
              format_id = ?11,
              tournament_id = ?12,
              updated_at = ?13
          WHERE detected_file_id = ?1
          ",
                    params![
                        detected.id,
                        row.watch_root_id,
                        row.path,
                        staged_path,
                        row.filename,
                        row.file_kind,
                        row.checksum,
                        row.team_count,
                        row.source_modified_at,
                        detected_state,
                        effective_format_id,
                        effective_tournament_id,
                        now
                    ],
                )
                .map_err(|error| error.to_string())?;
        } else {
            let detected_file_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "
          INSERT INTO detected_files (
            detected_file_id,
            profile_id,
            watch_root_id,
            path,
            staged_path,
            filename,
            file_kind,
            checksum,
            team_count,
            source_modified_at,
            local_state,
            local_presence,
            format_id,
            tournament_id,
            created_at,
            updated_at
          )
          VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'present', ?11, ?12, ?13, ?14, ?15)
          ",
                    params![
                        detected_file_id,
                        profile_id,
                        row.watch_root_id,
                        row.path,
                        staged_path,
                        row.filename,
                        row.file_kind,
                        row.checksum,
                        row.team_count,
                        row.source_modified_at,
                        detected_state,
                        effective_format_id,
                        effective_tournament_id,
                        now,
                        now
                    ],
                )
                .map_err(|error| error.to_string())?;
        }

        if row.file_kind == "unknown" {
            continue;
        }

        if let Some(job) = existing_upload_job {
            let next_local_state = derive_existing_upload_local_state(
                &job.local_state,
                &row.file_kind,
                &effective_format_id,
                &job.upload_id,
                &row.validation_error,
            );
            let next_format_id = if !effective_format_id.is_empty() {
                effective_format_id.clone()
            } else {
                job.format_id.clone()
            };
            let next_tournament_id = if !effective_tournament_id.is_empty() {
                effective_tournament_id.clone()
            } else {
                job.tournament_id.clone()
            };
            connection
                .execute(
                    "
          UPDATE upload_jobs
          SET filename = ?2,
              path = ?3,
              staged_path = ?4,
              file_kind = ?5,
              local_presence = 'present',
              local_state = ?6,
              team_count = ?7,
              source_modified_at = ?8,
              format_id = ?9,
              tournament_id = ?10,
              error = ?11,
              updated_at = CASE WHEN ?12 = 1 THEN ?13 ELSE updated_at END
          WHERE upload_job_id = ?1
          ",
                    params![
                        job.id,
                        row.filename,
                        row.path,
                        staged_path,
                        row.file_kind,
                        next_local_state,
                        row.team_count,
                        row.source_modified_at,
                        next_format_id,
                        next_tournament_id,
                        if !row.validation_error.is_empty() {
                            row.validation_error.clone()
                        } else {
                            job.error.clone()
                        },
                        if next_local_state != job.local_state
                            || job.staged_path != staged_path
                            || job.team_count != row.team_count
                            || job.source_modified_at != row.source_modified_at
                            || (!row.validation_error.is_empty()
                                && row.validation_error != job.error)
                        {
                            1
                        } else {
                            0
                        },
                        now
                    ],
                )
                .map_err(|error| error.to_string())?;
            continue;
        }

        let upload_job_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "
          INSERT INTO upload_jobs (
            upload_job_id,
            profile_id,
            filename,
            path,
            staged_path,
            file_kind,
            local_presence,
            local_state,
            lifecycle_phase,
            checksum,
            team_count,
            source_modified_at,
            format_id,
            tournament_id,
            upload_id,
            server_status,
            remote_checksum,
            last_request_id,
            duplicate_reason,
            next_retry_after,
            queued_at,
            processing_at,
            parsed_at,
            refreshing_at,
            completed_at,
            failed_at,
            error,
            retries,
            created_at,
            updated_at
          )
          VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, 'present', ?7, NULL, ?8, ?9, ?10, ?11, ?12, '',
            '', '', '', '', '', '', '', '', '', '', '',
            ?13, 0, ?14, ?15
          )
          ",
                params![
                    upload_job_id,
                    profile_id,
                    row.filename,
                    row.path,
                    staged_path,
                    row.file_kind,
                    derive_scan_validation_local_state(row, &effective_format_id),
                    row.checksum,
                    row.team_count,
                    row.source_modified_at,
                    effective_format_id,
                    effective_tournament_id,
                    row.validation_error,
                    now,
                    now
                ],
            )
            .map_err(|error| error.to_string())?;
    }

    connection.commit().map_err(|error| error.to_string())
}

pub fn add_diagnostic_event(
    db_path: &Path,
    event: AddDiagnosticEventInput,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    insert_diagnostic_event(
        &connection,
        &event.level,
        &event.category,
        &event.message,
        &event.detail,
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn cache_formats(db_path: &Path, formats: &[TournamentFormat]) -> Result<(), String> {
    let mut connection = open_db(db_path)?;
    let connection = begin_write(&mut connection)?;
    connection
        .execute("DELETE FROM cached_formats", [])
        .map_err(|error| error.to_string())?;
    let cached_at = now_iso();
    for format in formats {
        let payload_json = serde_json::to_string(format).map_err(|error| error.to_string())?;
        connection
      .execute(
        "INSERT INTO cached_formats (format_id, payload_json, cached_at) VALUES (?1, ?2, ?3)",
        params![format.id, payload_json, cached_at],
      )
      .map_err(|error| error.to_string())?;
    }
    connection.commit().map_err(|error| error.to_string())
}

/// Deletes diagnostic events older than the retention setting and returns how many went.
/// Only the newest 100 are ever shown or exported, so older ones are dead weight.
pub fn prune_diagnostic_events(db_path: &Path) -> Result<usize, String> {
    let connection = open_db(db_path)?;
    let retention_days = load_preferences(&connection)?.diagnostics_retention_days.max(1);
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(u64::from(retention_days) * 86_400))
        .unwrap_or(std::time::UNIX_EPOCH);
    connection
        .execute(
            "DELETE FROM diagnostic_events WHERE created_at < ?1",
            params![chrono_like::to_iso_string(cutoff)],
        )
        .map_err(|error| error.to_string())
}

pub fn write_diagnostic_event(
    db_path: &Path,
    level: &str,
    category: &str,
    message: &str,
    detail: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    insert_diagnostic_event(&connection, level, category, message, detail)
        .map_err(|error| error.to_string())
}

pub fn save_auth_session(
    db_path: &Path,
    profile_id: &str,
    user: &SessionUser,
    access_token: &str,
    expires_at: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    let now = now_iso();
    connection
        .execute("DELETE FROM auth_state", [])
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "
      INSERT INTO auth_state (
        auth_state_id,
        user_id,
        discord_id,
        display_name,
        role,
        token_expires_at,
        created_at,
        updated_at
      )
      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
      ",
            params![
                Uuid::new_v4().to_string(),
                user.user_id,
                user.discord_id,
                user.display_name,
                user.role,
                expires_at,
                now,
                now
            ],
        )
        .map_err(|error| error.to_string())?;
    save_setting(&connection, "auth_profile_id", profile_id).map_err(|error| error.to_string())?;
    save_setting(&connection, "auth_bearer_token", access_token)
        .map_err(|error| error.to_string())?;
    save_setting(&connection, "token_expires_at", expires_at).map_err(|error| error.to_string())?;
    connection
        .execute(
            "
      UPDATE upload_jobs
      SET local_state = 'queued_local',
          error = '',
          next_retry_after = '',
          updated_at = ?2
      WHERE profile_id = ?1
        AND local_state = 'auth_blocked'
      ",
            params![profile_id, now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn clear_auth_session(db_path: &Path) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute("DELETE FROM auth_state", [])
        .map_err(|error| error.to_string())?;
    save_setting(&connection, "auth_profile_id", "").map_err(|error| error.to_string())?;
    save_setting(&connection, "auth_bearer_token", "").map_err(|error| error.to_string())?;
    save_setting(&connection, "token_expires_at", "").map_err(|error| error.to_string())?;
    Ok(())
}

pub fn load_access_token_for_profile(db_path: &Path, profile_id: &str) -> Result<String, String> {
    let connection = open_db(db_path)?;
    let auth_profile_id = load_setting(&connection, "auth_profile_id")?;
    if auth_profile_id != profile_id {
        return Err(String::from("authentication_required"));
    }
    let access_token = load_setting(&connection, "auth_bearer_token")?;
    if access_token.is_empty() {
        return Err(String::from("authentication_required"));
    }
    Ok(access_token)
}

pub fn mark_all_profile_jobs_auth_blocked(
    db_path: &Path,
    profile_id: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "
      UPDATE upload_jobs
      SET local_state = 'auth_blocked',
          updated_at = ?2
      WHERE profile_id = ?1
        AND local_state NOT IN ('complete', 'duplicate_skipped_local', 'failed_terminal', 'ignored')
      ",
            params![profile_id, now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn load_profile_base_url(db_path: &Path, profile_id: &str) -> Result<PathBuf, String> {
    let connection = open_db(db_path)?;
    let base_url = connection
        .query_row(
            "SELECT base_url FROM server_profiles WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| error.to_string())?;
    Ok(PathBuf::from(base_url))
}

pub fn load_profile_game_version(db_path: &Path, profile_id: &str) -> Result<String, String> {
    let connection = open_db(db_path)?;
    let game_version = connection
        .query_row(
            "SELECT game_version FROM server_profiles WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| error.to_string())?;
    Ok(normalize_game_version(Some(&game_version)))
}

fn normalize_game_version(value: Option<&str>) -> String {
    let trimmed = value.unwrap_or_default().trim();
    if trimmed.is_empty() {
        crate::models::DEFAULT_GAME_VERSION.to_string()
    } else {
        trimmed.to_string()
    }
}

fn derive_new_upload_local_state(file_kind: &str, format_id: &str) -> String {
    if file_kind == "stats_export" && format_id.is_empty() {
        String::from("awaiting_format_assignment")
    } else {
        String::from("queued_local")
    }
}

fn derive_scan_validation_local_state(row: &ScanResult, format_id: &str) -> String {
    if !row.validation_error.is_empty() {
        String::from("failed_terminal")
    } else {
        derive_new_upload_local_state(&row.file_kind, format_id)
    }
}

fn stage_scan_file(db_path: &Path, profile_id: &str, row: &ScanResult) -> Result<String, String> {
    let stage_root = db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("staged_uploads")
        .join(profile_id);
    fs::create_dir_all(&stage_root).map_err(|error| error.to_string())?;
    let staged_filename = format!("{}_{}", row.checksum, sanitize_filename(&row.filename));
    let staged_path = stage_root.join(staged_filename);
    let source_path = PathBuf::from(&row.path);
    let should_copy = if staged_path.exists() {
        let staged_metadata = staged_path.metadata().map_err(|error| error.to_string())?;
        let source_metadata = source_path.metadata().map_err(|error| error.to_string())?;
        staged_metadata.len() != source_metadata.len()
    } else {
        true
    };
    if should_copy {
        fs::copy(&source_path, &staged_path).map_err(|error| error.to_string())?;
    }
    Ok(staged_path.to_string_lossy().into_owned())
}

fn sanitize_filename(filename: &str) -> String {
    filename
        .chars()
        .map(|value| {
            if value.is_ascii_alphanumeric() || matches!(value, '.' | '_' | '-') {
                value
            } else {
                '_'
            }
        })
        .collect()
}

fn infer_tournament_assignment_from_filename(
    formats: &[TournamentFormat],
    filename: &str,
    team_count: u32,
) -> Option<(String, String)> {
    let stem = filename
        .rsplit_once('.')
        .map_or(filename, |(stem, _)| stem);
    let candidates = extract_bounded_digit_runs(filename)
        .into_iter()
        .filter(|value| {
            let is_event_id = formats
                .iter()
                .any(|format| !format.tournament_id.is_empty() && format.tournament_id == *value);
            if value.len() < 5 {
                // Short runs only count as an Event id when they are the whole stem.
                is_event_id && value == stem
            } else {
                (5..=7).contains(&value.len()) || is_event_id
            }
        })
        .collect::<Vec<String>>();
    for candidate in candidates {
        if let Ok(format) = match_format_for_tournament_id(formats, &candidate, team_count) {
            return Some((format.id, candidate));
        }
    }
    None
}

fn extract_bounded_digit_runs(value: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut current = String::new();
    for ch in value.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            runs.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

fn same_source_file(left: &str, right: &str) -> bool {
    !left.is_empty() && left == right
}

fn same_file_instance(
    left_checksum: &str,
    right_checksum: &str,
    left_source_modified_at: &str,
    right_source_modified_at: &str,
) -> bool {
    left_checksum == right_checksum
        && same_source_file(left_source_modified_at, right_source_modified_at)
}

fn derive_existing_upload_local_state(
    current_state: &str,
    file_kind: &str,
    format_id: &str,
    upload_id: &str,
    validation_error: &str,
) -> String {
    if !upload_id.is_empty() {
        return current_state.to_string();
    }
    if !validation_error.is_empty() {
        return String::from("failed_terminal");
    }
    match current_state {
        "complete" | "duplicate_skipped_local" | "failed_terminal" | "ignored" => {
            current_state.to_string()
        }
        _ => derive_new_upload_local_state(file_kind, format_id),
    }
}

fn derive_detected_file_state(
    file_kind: &str,
    format_id: &str,
    existing_upload_job: Option<&LocalUploadJob>,
    validation_error: &str,
) -> String {
    if file_kind == "unknown" {
        return String::from("ignored");
    }
    if !validation_error.is_empty() {
        return String::from("ignored");
    }
    if let Some(job) = existing_upload_job {
        if !job.upload_id.is_empty()
            || matches!(
                job.local_state.as_str(),
                "complete" | "duplicate_skipped_local" | "failed_terminal" | "ignored"
            )
        {
            return String::from("ignored");
        }
    }
    derive_new_upload_local_state(file_kind, format_id)
}

pub fn list_pending_upload_jobs_for_profile(
    db_path: &Path,
    profile_id: &str,
) -> Result<Vec<LocalUploadJob>, String> {
    let connection = open_db(db_path)?;
    query_upload_jobs(
        &connection,
        "profile_id = ?1
        AND local_presence = 'present'
        AND local_state IN ('queued_local', 'failed_retryable')
        AND (next_retry_after = '' OR next_retry_after <= ?2)",
        params![profile_id, now_iso()],
    )
}

pub fn list_active_upload_jobs_for_profile(
    db_path: &Path,
    profile_id: &str,
) -> Result<Vec<LocalUploadJob>, String> {
    let connection = open_db(db_path)?;
    query_upload_jobs(
        &connection,
        "profile_id = ?1
        AND upload_id <> ''
        AND local_state NOT IN ('complete', 'duplicate_skipped_local', 'failed_terminal', 'ignored')",
        params![profile_id],
    )
}

pub fn list_pending_upload_batch_ids_for_profile(
    db_path: &Path,
    profile_id: &str,
) -> Result<Vec<String>, String> {
    let connection = open_db(db_path)?;
    let mut statement = connection
        .prepare(
            "
      SELECT DISTINCT upload_batch_id
      FROM upload_jobs
      WHERE profile_id = ?1
        AND upload_batch_id <> ''
        AND upload_id <> ''
        AND local_state NOT IN ('complete', 'duplicate_skipped_local', 'failed_terminal')
      ORDER BY upload_batch_id ASC
      ",
        )
        .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map(params![profile_id], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?;
    mapped
        .collect::<SqlResult<Vec<String>>>()
        .map_err(|error| error.to_string())
}

pub fn set_upload_job_batch_id(
    db_path: &Path,
    upload_job_id: &str,
    upload_batch_id: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "
      UPDATE upload_jobs
      SET upload_batch_id = ?2,
          updated_at = ?3
      WHERE upload_job_id = ?1
      ",
            params![upload_job_id, upload_batch_id.trim(), now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn clear_upload_batch_id_for_profile_batch(
    db_path: &Path,
    profile_id: &str,
    upload_batch_id: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "
      UPDATE upload_jobs
      SET upload_batch_id = '',
          updated_at = ?3
      WHERE profile_id = ?1
        AND upload_batch_id = ?2
      ",
            params![profile_id, upload_batch_id.trim(), now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn load_upload_job_by_id(
    db_path: &Path,
    upload_job_id: &str,
) -> Result<LocalUploadJob, String> {
    let connection = open_db(db_path)?;
    find_upload_job(&connection, upload_job_id)?
        .ok_or_else(|| String::from("upload_job_not_found"))
}

fn find_upload_job(
    connection: &Connection,
    upload_job_id: &str,
) -> Result<Option<LocalUploadJob>, String> {
    let jobs = query_upload_jobs(connection, "upload_job_id = ?1", params![upload_job_id])?;
    Ok(jobs.into_iter().next())
}

pub fn retry_upload_job(db_path: &Path, upload_job_id: &str) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "
      UPDATE upload_jobs
      SET local_state = 'queued_local',
          error = '',
          next_retry_after = '',
          updated_at = ?2
      WHERE upload_job_id = ?1
      ",
            params![upload_job_id, now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn dismiss_duplicate_upload_job(
    db_path: &Path,
    upload_job_id: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "
      UPDATE upload_jobs
      SET local_state = 'complete',
          updated_at = ?2
      WHERE upload_job_id = ?1
      ",
            params![upload_job_id, now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Ignores every listed job that can still be ignored, in one transaction, and returns how
/// many changed. Jobs that moved on since they were selected are skipped.
pub fn ignore_upload_jobs(db_path: &Path, upload_job_ids: &[String]) -> Result<usize, String> {
    let mut connection = open_db(db_path)?;
    let transaction = begin_write(&mut connection)?;
    let now = now_iso();
    let mut ignored = 0;
    {
        let mut statement = transaction
            .prepare(
                "
      UPDATE upload_jobs
      SET ignored_from_state = local_state,
          local_state = 'ignored',
          updated_at = ?2
      WHERE upload_job_id = ?1
        AND local_state IN (
          'detected', 'queued_local', 'uploading', 'uploaded_waiting_server', 'server_queued',
          'server_processing', 'server_refresh_pending', 'server_refreshing',
          'awaiting_format_assignment', 'failed_retryable', 'failed_terminal', 'auth_blocked'
        )
      ",
            )
            .map_err(|error| error.to_string())?;
        for upload_job_id in upload_job_ids {
            ignored += statement
                .execute(params![upload_job_id, now])
                .map_err(|error| error.to_string())?;
        }
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(ignored)
}

pub fn ignore_upload_job(db_path: &Path, upload_job_id: &str) -> Result<(), String> {
    if ignore_upload_jobs(db_path, &[upload_job_id.to_string()])? == 0 {
        return Err(String::from("ignorable_upload_job_required"));
    }
    Ok(())
}

pub fn restore_ignored_upload_job(
    db_path: &Path,
    upload_job_id: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    let job = load_upload_job_by_id(db_path, upload_job_id)?;
    if job.local_state != "ignored" || job.ignored_from_state.is_empty() {
        return Err(String::from("ignored_upload_job_required"));
    }

    connection
        .execute(
            "
      UPDATE upload_jobs
      SET local_state = ignored_from_state,
          ignored_from_state = '',
          updated_at = ?2
      WHERE upload_job_id = ?1
      ",
            params![upload_job_id, now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn remove_awaiting_upload_job(db_path: &Path, upload_job_id: &str) -> Result<(), String> {
    remove_local_upload_job(
        db_path,
        upload_job_id,
        &["awaiting_format_assignment"],
        "awaiting_upload_job_required",
    )
}

pub fn dismiss_working_upload_job(db_path: &Path, upload_job_id: &str) -> Result<(), String> {
    remove_local_upload_job(
        db_path,
        upload_job_id,
        &["detected", "queued_local"],
        "dismissable_working_upload_job_required",
    )
}

fn remove_local_upload_job(
    db_path: &Path,
    upload_job_id: &str,
    allowed_states: &[&str],
    state_error: &str,
) -> Result<(), String> {
    let mut connection = open_db(db_path)?;
    let transaction = begin_write(&mut connection)?;
    let job = find_upload_job(&transaction, upload_job_id)?
        .ok_or_else(|| String::from("upload_job_not_found"))?;
    if !allowed_states.contains(&job.local_state.as_str()) || !job.upload_id.is_empty() {
        return Err(String::from(state_error));
    }
    let staged_path = delete_upload_job_rows(&transaction, &job)?;
    transaction.commit().map_err(|error| error.to_string())?;
    staged_path.map_or(Ok(()), |path| remove_staged_file(&path))
}

/// Dismisses every listed job that can still be dismissed, in one transaction, and returns how
/// many changed. Duplicates are marked complete; jobs that never reached the server are removed
/// along with their staged copy. Jobs that moved on since they were selected are skipped.
pub fn dismiss_upload_jobs(db_path: &Path, upload_job_ids: &[String]) -> Result<usize, String> {
    let mut connection = open_db(db_path)?;
    let transaction = begin_write(&mut connection)?;
    let now = now_iso();
    let mut dismissed = 0;
    let mut staged_paths = Vec::new();
    for upload_job_id in upload_job_ids {
        let Some(job) = find_upload_job(&transaction, upload_job_id)? else {
            continue;
        };
        match job.local_state.as_str() {
            "duplicate_skipped_local" => {
                transaction
                    .execute(
                        "UPDATE upload_jobs SET local_state = 'complete', updated_at = ?2 WHERE upload_job_id = ?1",
                        params![upload_job_id, now],
                    )
                    .map_err(|error| error.to_string())?;
            }
            "awaiting_format_assignment" | "detected" | "queued_local"
                if job.upload_id.is_empty() =>
            {
                staged_paths.extend(delete_upload_job_rows(&transaction, &job)?);
            }
            _ => continue,
        }
        dismissed += 1;
    }
    transaction.commit().map_err(|error| error.to_string())?;

    // The rows are gone by now, so one locked file must not stop the rest from being cleaned up.
    for path in staged_paths {
        if let Err(error) = remove_staged_file(&path) {
            insert_diagnostic_event(
                &connection,
                "warn",
                "queue",
                "Could not remove staged copy",
                &format!("path={},reason={}", path, error),
            )
            .map_err(|error| error.to_string())?;
        }
    }
    Ok(dismissed)
}

/// Deletes a job with its attempts and detected file, returning the staged copy to remove
/// once the deletion is committed.
fn delete_upload_job_rows(
    connection: &Connection,
    job: &LocalUploadJob,
) -> Result<Option<String>, String> {
    // Same rule as same_file_instance: an empty source_modified_at never matches.
    let detected_file = connection
        .query_row(
            "
      SELECT detected_file_id, staged_path
      FROM detected_files
      WHERE profile_id = ?1
        AND path = ?2
        AND checksum = ?3
        AND source_modified_at = ?4
        AND source_modified_at <> ''
      ORDER BY updated_at DESC
      LIMIT 1
      ",
            params![job.profile_id, job.path, job.checksum, job.source_modified_at],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "DELETE FROM upload_attempts WHERE upload_job_id = ?1",
            params![job.id],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "DELETE FROM upload_jobs WHERE upload_job_id = ?1",
            params![job.id],
        )
        .map_err(|error| error.to_string())?;
    if let Some((detected_file_id, _)) = &detected_file {
        connection
            .execute(
                "DELETE FROM detected_files WHERE detected_file_id = ?1",
                params![detected_file_id],
            )
            .map_err(|error| error.to_string())?;
    }
    let staged_path = if job.staged_path.is_empty() {
        detected_file.map(|(_, path)| path).unwrap_or_default()
    } else {
        job.staged_path.clone()
    };
    Ok((!staged_path.is_empty()).then_some(staged_path))
}

fn remove_staged_file(path: &str) -> Result<(), String> {
    let staged = Path::new(path);
    if staged.exists() {
        fs::remove_file(staged).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn update_upload_job_metadata(
    db_path: &Path,
    upload_job_id: &str,
    local_state: &str,
    lifecycle_phase: Option<&str>,
    upload_id: Option<&str>,
    server_status: &str,
    remote_checksum: &str,
    last_request_id: &str,
    duplicate_reason: &str,
    next_retry_after: &str,
    queued_at: &str,
    processing_at: &str,
    parsed_at: &str,
    refreshing_at: &str,
    completed_at: &str,
    failed_at: &str,
    error: &str,
    retries: u32,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    connection
        .execute(
            "
      UPDATE upload_jobs
      SET local_state = ?2,
          lifecycle_phase = ?3,
          upload_id = COALESCE(?4, upload_id),
          server_status = CASE WHEN ?5 = '' THEN server_status ELSE ?5 END,
          remote_checksum = CASE WHEN ?6 = '' THEN remote_checksum ELSE ?6 END,
          last_request_id = CASE WHEN ?7 = '' THEN last_request_id ELSE ?7 END,
          duplicate_reason = CASE WHEN ?8 = '' THEN duplicate_reason ELSE ?8 END,
          next_retry_after = ?9,
          queued_at = CASE WHEN ?10 = '' THEN queued_at ELSE ?10 END,
          processing_at = CASE WHEN ?11 = '' THEN processing_at ELSE ?11 END,
          parsed_at = CASE WHEN ?12 = '' THEN parsed_at ELSE ?12 END,
          refreshing_at = CASE WHEN ?13 = '' THEN refreshing_at ELSE ?13 END,
          completed_at = CASE WHEN ?14 = '' THEN completed_at ELSE ?14 END,
          failed_at = CASE WHEN ?15 = '' THEN failed_at ELSE ?15 END,
          error = ?16,
          retries = ?17,
          updated_at = ?18
      WHERE upload_job_id = ?1
      ",
            params![
                upload_job_id,
                local_state,
                lifecycle_phase,
                upload_id,
                server_status,
                remote_checksum,
                last_request_id,
                duplicate_reason,
                next_retry_after,
                queued_at,
                processing_at,
                parsed_at,
                refreshing_at,
                completed_at,
                failed_at,
                error,
                retries,
                now_iso()
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn append_upload_attempt(
    db_path: &Path,
    upload_job_id: &str,
    attempt_number: u32,
    status: &str,
    detail: &str,
) -> Result<(), String> {
    let connection = open_db(db_path)?;
    let now = now_iso();
    connection
        .execute(
            "
      INSERT INTO upload_attempts (
        upload_attempt_id,
        upload_job_id,
        attempt_number,
        status,
        detail,
        created_at,
        updated_at
      )
      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
      ",
            params![
                Uuid::new_v4().to_string(),
                upload_job_id,
                attempt_number,
                status,
                detail,
                now,
                now
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn repair_stale_upload_jobs(db_path: &Path) -> Result<usize, String> {
    let connection = open_db(db_path)?;
    let repaired_uploading = connection
    .execute(
      "
      UPDATE upload_jobs
      SET local_state = 'queued_local',
          error = '',
          next_retry_after = '',
          updated_at = ?1
      WHERE upload_id = ''
        AND local_state IN ('uploading', 'uploaded_waiting_server', 'server_queued', 'server_processing', 'server_refresh_pending', 'server_refreshing')
      ",
      params![now_iso()],
    )
    .map_err(|error| error.to_string())?;
    let repaired_auth_blocked = connection
        .execute(
            "
      UPDATE upload_jobs
      SET local_state = 'queued_local',
          updated_at = ?1
      WHERE local_state = 'auth_blocked'
        AND profile_id = (
          SELECT setting_value
          FROM app_settings
          WHERE setting_key = 'auth_profile_id'
        )
      ",
            params![now_iso()],
        )
        .map_err(|error| error.to_string())?;
    Ok(repaired_uploading + repaired_auth_blocked)
}

fn load_profiles(connection: &Connection) -> Result<Vec<LocalServerProfile>, String> {
    let mut statement = connection
        .prepare(
            "
      SELECT profile_id, profile_name, base_url, game_version, created_at, updated_at
      FROM server_profiles
      ORDER BY updated_at DESC, profile_name ASC
      ",
        )
        .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map([], |row| {
            let base_url: String = row.get(2)?;
            Ok(LocalServerProfile {
                id: row.get(0)?,
                name: row.get(1)?,
                is_default: is_default_server_url(&base_url),
                base_url,
                game_version: normalize_game_version(Some(&row.get::<_, String>(3)?)),
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })
        .map_err(|error| error.to_string())?;
    let rows = mapped
        .collect::<SqlResult<Vec<LocalServerProfile>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

fn load_watch_roots(connection: &Connection) -> Result<Vec<LocalWatchRoot>, String> {
    let mut statement = connection
        .prepare(
            "
      SELECT watch_root_id, profile_id, path, recursive, paused, created_at, updated_at
      FROM watch_roots
      ORDER BY updated_at DESC
      ",
        )
        .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map([], |row| {
            Ok(LocalWatchRoot {
                id: row.get(0)?,
                profile_id: row.get(1)?,
                path: row.get(2)?,
                recursive: row.get::<_, i64>(3)? == 1,
                paused: row.get::<_, i64>(4)? == 1,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        })
        .map_err(|error| error.to_string())?;
    let rows = mapped
        .collect::<SqlResult<Vec<LocalWatchRoot>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

fn load_format_rules(connection: &Connection) -> Result<Vec<LocalFormatRule>, String> {
    let mut statement = connection
    .prepare(
      "
      SELECT format_rule_id, profile_id, watch_root_id, match_type, pattern, format_id, format_name, created_at, updated_at
      FROM format_rules
      ORDER BY updated_at DESC
      ",
    )
    .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map([], |row| {
            Ok(LocalFormatRule {
                id: row.get(0)?,
                profile_id: row.get(1)?,
                watch_root_id: row.get(2)?,
                match_type: row.get(3)?,
                pattern: row.get(4)?,
                format_id: row.get(5)?,
                format_name: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })
        .map_err(|error| error.to_string())?;
    let rows = mapped
        .collect::<SqlResult<Vec<LocalFormatRule>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

fn load_detected_file_by_path_and_profile(
    connection: &Connection,
    profile_id: &str,
    path: &str,
) -> Result<Option<LocalDetectedFile>, String> {
    let rows = query_detected_files(
        connection,
        "profile_id = ?1 AND path = ?2",
        params![profile_id, path],
    )?;
    Ok(rows.into_iter().next())
}

fn load_upload_job_by_content(
    connection: &Connection,
    profile_id: &str,
    path: &str,
    file_kind: &str,
    checksum: &str,
    source_modified_at: &str,
) -> Result<Option<LocalUploadJob>, String> {
    // Same rule as same_file_instance: an empty source_modified_at never matches.
    let rows = query_upload_jobs(
        connection,
        "profile_id = ?1
        AND path = ?2
        AND file_kind = ?3
        AND checksum = ?4
        AND source_modified_at = ?5
        AND source_modified_at <> ''",
        params![profile_id, path, file_kind, checksum, source_modified_at],
    )?;
    Ok(rows.into_iter().next())
}

fn load_detected_files(connection: &Connection) -> Result<Vec<LocalDetectedFile>, String> {
    query_detected_files(connection, "1 = 1", [])
}

/// Like `query_upload_jobs`: `filter` is trusted SQL, values go through `params`.
fn query_detected_files(
    connection: &Connection,
    filter: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<LocalDetectedFile>, String> {
    let mut statement = connection
    .prepare(&format!(
      "
      SELECT detected_file_id, profile_id, watch_root_id, path, staged_path, filename, file_kind, checksum, team_count, source_modified_at, local_state, local_presence, format_id, tournament_id, created_at, updated_at
      FROM detected_files
      WHERE {filter}
      ORDER BY updated_at DESC
      "
    ))
    .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map(params, |row| {
            Ok(LocalDetectedFile {
                id: row.get(0)?,
                profile_id: row.get(1)?,
                watch_root_id: row.get(2)?,
                path: row.get(3)?,
                staged_path: row.get(4)?,
                filename: row.get(5)?,
                file_kind: row.get(6)?,
                checksum: row.get(7)?,
                team_count: row.get(8)?,
                source_modified_at: row.get(9)?,
                local_state: row.get(10)?,
                local_presence: row.get(11)?,
                format_id: row.get(12)?,
                tournament_id: row.get(13)?,
                created_at: row.get(14)?,
                updated_at: row.get(15)?,
            })
        })
        .map_err(|error| error.to_string())?;
    let rows = mapped
        .collect::<SqlResult<Vec<LocalDetectedFile>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

fn load_upload_jobs(connection: &Connection) -> Result<Vec<LocalUploadJob>, String> {
    query_upload_jobs(connection, "1 = 1", [])
}

/// Loads the upload jobs matching `filter`, newest first. `filter` is a trusted SQL
/// condition written in this file; values always go through `params`.
fn query_upload_jobs(
    connection: &Connection,
    filter: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<LocalUploadJob>, String> {
    let mut statement = connection
    .prepare(&format!(
      "
      SELECT upload_job_id, profile_id, filename, path, staged_path, file_kind, local_presence, local_state, lifecycle_phase, checksum, team_count, source_modified_at, format_id, tournament_id, upload_id,
             error, retries, created_at, updated_at, server_status, remote_checksum, last_request_id, duplicate_reason,
             ignored_from_state, next_retry_after, queued_at, processing_at, parsed_at, refreshing_at, completed_at, failed_at
      FROM upload_jobs
      WHERE {filter}
      ORDER BY updated_at DESC
      "
    ))
    .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map(params, |row| {
            Ok(LocalUploadJob {
                id: row.get(0)?,
                profile_id: row.get(1)?,
                filename: row.get(2)?,
                path: row.get(3)?,
                staged_path: row.get(4)?,
                file_kind: row.get(5)?,
                local_presence: row.get(6)?,
                local_state: row.get(7)?,
                lifecycle_phase: row.get(8)?,
                checksum: row.get(9)?,
                team_count: row.get(10)?,
                source_modified_at: row.get(11)?,
                format_id: row.get(12)?,
                tournament_id: row.get(13)?,
                upload_id: row.get(14)?,
                error: row.get(15)?,
                retries: row.get(16)?,
                created_at: row.get(17)?,
                updated_at: row.get(18)?,
                server_status: row.get(19)?,
                remote_checksum: row.get(20)?,
                last_request_id: row.get(21)?,
                duplicate_reason: row.get(22)?,
                ignored_from_state: row.get(23)?,
                next_retry_after: row.get(24)?,
                queued_at: row.get(25)?,
                processing_at: row.get(26)?,
                parsed_at: row.get(27)?,
                refreshing_at: row.get(28)?,
                completed_at: row.get(29)?,
                failed_at: row.get(30)?,
            })
        })
        .map_err(|error| error.to_string())?;
    let rows = mapped
        .collect::<SqlResult<Vec<LocalUploadJob>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

fn load_upload_attempts(connection: &Connection) -> Result<Vec<LocalUploadAttempt>, String> {
    let mut statement = connection
    .prepare(
      "
      SELECT upload_attempt_id, upload_job_id, attempt_number, status, detail, created_at, updated_at
      FROM upload_attempts
      ORDER BY updated_at DESC
      ",
    )
    .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map([], |row| {
            Ok(LocalUploadAttempt {
                id: row.get(0)?,
                upload_job_id: row.get(1)?,
                attempt_number: row.get(2)?,
                status: row.get(3)?,
                detail: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        })
        .map_err(|error| error.to_string())?;
    let rows = mapped
        .collect::<SqlResult<Vec<LocalUploadAttempt>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

fn load_diagnostics(connection: &Connection) -> Result<Vec<LocalDiagnosticEvent>, String> {
    let mut statement = connection
        .prepare(
            "
      SELECT event_id, level, category, message, detail, created_at
      FROM diagnostic_events
      ORDER BY created_at DESC
      LIMIT 100
      ",
        )
        .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map([], |row| {
            Ok(LocalDiagnosticEvent {
                id: row.get(0)?,
                level: row.get(1)?,
                category: row.get(2)?,
                message: row.get(3)?,
                detail: row.get(4)?,
                created_at: row.get(5)?,
            })
        })
        .map_err(|error| error.to_string())?;
    let rows = mapped
        .collect::<SqlResult<Vec<LocalDiagnosticEvent>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

fn load_auth_user(connection: &Connection) -> Result<Option<SessionUser>, String> {
    let row = connection
        .query_row(
            "
      SELECT user_id, discord_id, display_name, role
      FROM auth_state
      ORDER BY updated_at DESC
      LIMIT 1
      ",
            [],
            |row| {
                Ok(SessionUser {
                    user_id: row.get(0)?,
                    discord_id: row.get(1)?,
                    display_name: row.get(2)?,
                    role: row.get(3)?,
                })
            },
        )
        .ok();
    Ok(row)
}

fn load_cached_formats(connection: &Connection) -> Result<Vec<TournamentFormat>, String> {
    let mut statement = connection
        .prepare("SELECT payload_json FROM cached_formats ORDER BY format_id ASC")
        .map_err(|error| error.to_string())?;
    let mapped = statement
        .query_map([], |row| {
            let payload_json: String = row.get(0)?;
            let parsed =
                serde_json::from_str::<TournamentFormat>(&payload_json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        payload_json.len(),
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
            Ok(parsed)
        })
        .map_err(|error| error.to_string())?;
    let rows = mapped
        .collect::<SqlResult<Vec<TournamentFormat>>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

fn repair_cached_format_payloads(connection: &Connection) -> SqlResult<()> {
    let mut statement = connection
        .prepare("SELECT format_id, payload_json FROM cached_formats ORDER BY format_id ASC")?;
    let mapped = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let rows = mapped.collect::<SqlResult<Vec<(String, String)>>>()?;

    for (format_id, payload_json) in rows {
        let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&payload_json) else {
            continue;
        };
        let Some(object) = parsed.as_object_mut() else {
            continue;
        };
        if object.contains_key("tournamentIdPrefix") {
            continue;
        }
        object.insert(
            String::from("tournamentIdPrefix"),
            serde_json::Value::String(String::new()),
        );
        let next_payload = serde_json::to_string(&parsed)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        connection.execute(
            "UPDATE cached_formats SET payload_json = ?2 WHERE format_id = ?1",
            params![format_id, next_payload],
        )?;
    }

    Ok(())
}

fn load_setting(connection: &Connection, key: &str) -> Result<String, String> {
    let value = connection
        .query_row(
            "SELECT setting_value FROM app_settings WHERE setting_key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();
    Ok(value)
}

fn load_preferences(connection: &Connection) -> Result<DesktopPreferences, String> {
    let raw = load_setting(connection, "preferences_json")?;
    if raw.is_empty() {
        return Ok(DesktopPreferences {
            launch_at_login: false,
            close_to_tray: true,
            polling_interval_seconds: 5,
            diagnostics_retention_days: 14,
            dismiss_automation_rule_readiness: false,
            dismiss_completed_readiness_card: false,
        });
    }
    serde_json::from_str::<DesktopPreferences>(&raw).map_err(|error| error.to_string())
}

fn save_setting(connection: &Connection, key: &str, value: &str) -> SqlResult<()> {
    connection.execute(
        "
    INSERT INTO app_settings (setting_key, setting_value)
    VALUES (?1, ?2)
    ON CONFLICT(setting_key) DO UPDATE SET setting_value = excluded.setting_value
    ",
        params![key, value],
    )?;
    Ok(())
}

fn normalize_base_url(value: &str) -> String {
    value.trim_end_matches('/').trim().to_string()
}

fn insert_diagnostic_event(
    connection: &Connection,
    level: &str,
    category: &str,
    message: &str,
    detail: &str,
) -> SqlResult<()> {
    connection.execute(
        "
    INSERT INTO diagnostic_events (event_id, level, category, message, detail, created_at)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6)
    ",
        params![
            Uuid::new_v4().to_string(),
            level,
            category,
            message,
            detail,
            now_iso()
        ],
    )?;
    Ok(())
}

fn ensure_table_column(
    connection: &Connection,
    table_name: &str,
    column_name: &str,
    column_sql: &str,
) -> SqlResult<()> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table_name})"))?;
    let mapped = statement.query_map([], |row| row.get::<_, String>(1))?;
    let columns = mapped.collect::<SqlResult<Vec<String>>>()?;
    if columns.iter().any(|column| column == column_name) {
        return Ok(());
    }
    connection.execute(
        &format!("ALTER TABLE {table_name} ADD COLUMN {column_name} {column_sql}"),
        [],
    )?;
    Ok(())
}

fn ensure_upload_job_column(
    connection: &Connection,
    column_name: &str,
    column_sql: &str,
) -> SqlResult<()> {
    ensure_table_column(connection, "upload_jobs", column_name, column_sql)
}

#[cfg(test)]
mod tests {
    use super::{
        cache_formats, clear_upload_batch_id_for_profile_batch, ensure_db,
        list_pending_upload_batch_ids_for_profile, load_profile_game_version, load_snapshot,
        match_format_for_tournament_id, open_db, select_server_profile, validate_server_url,
    };
    use crate::models::local_state::{
        AddWatchRootInput, DesktopSnapshot, SaveServerProfileInput,
    };
    use crate::models::api::TournamentFormat;
    use crate::services::scanner::ScanResult;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use uuid::Uuid;

    // Mutations return nothing; these wrappers hand tests the state each one left behind.
    fn save_server_profile(
        db_path: &Path,
        input: SaveServerProfileInput,
    ) -> Result<(DesktopSnapshot, Option<String>), String> {
        let warning = super::save_server_profile(db_path, input)?;
        Ok((load_snapshot(db_path)?, warning))
    }

    fn use_default_server_profile(db_path: &Path) -> Result<DesktopSnapshot, String> {
        super::use_default_server_profile(db_path)?;
        load_snapshot(db_path)
    }

    fn delete_server_profile(
        db_path: &Path,
        profile_id: &str,
    ) -> Result<DesktopSnapshot, String> {
        super::delete_server_profile(db_path, profile_id)?;
        load_snapshot(db_path)
    }

    fn add_watch_root(
        db_path: &Path,
        input: AddWatchRootInput,
    ) -> Result<DesktopSnapshot, String> {
        super::add_watch_root(db_path, input)?;
        load_snapshot(db_path)
    }

    fn save_scan_results(
        db_path: &Path,
        profile_id: &str,
        rows: &[ScanResult],
    ) -> Result<DesktopSnapshot, String> {
        super::save_scan_results(db_path, profile_id, rows)?;
        load_snapshot(db_path)
    }

    fn assign_detected_file_format(
        db_path: &Path,
        detected_file_id: &str,
        format_id: &str,
    ) -> Result<DesktopSnapshot, String> {
        super::assign_detected_file_format(db_path, detected_file_id, format_id)?;
        load_snapshot(db_path)
    }

    fn assign_detected_file_tournament(
        db_path: &Path,
        detected_file_id: &str,
        tournament_id: &str,
    ) -> Result<DesktopSnapshot, String> {
        super::assign_detected_file_tournament(db_path, detected_file_id, tournament_id)?;
        load_snapshot(db_path)
    }

    fn format(id: &str, prefix: &str) -> TournamentFormat {
        TournamentFormat {
            id: String::from(id),
            name: String::from(id),
            game_version: String::from("ootp27"),
            format_type: String::from("Quick"),
            tournament_id_prefix: String::from(prefix),
            tournament_id: String::new(),
            is_draft: false,
            categories: Vec::new(),
            run_environment: String::from("2026"),
            park_key: String::from("Test Park"),
            mode: String::from("Best of 5"),
            cap_value: String::new(),
            variant_limit_value: String::new(),
            ovr_min: None,
            ovr_max: None,
            teams_per_tournament: 0,
            is_slots_tournament: false,
            slot_counts: crate::models::api::SlotCounts::default(),
            era_restrictions: Vec::new(),
            card_type_restrictions: Vec::new(),
        }
    }

    fn temp_db_path(test_name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("xips-pt-desktop-{test_name}-{}", Uuid::new_v4()))
            .join("state.sqlite3")
    }

    fn write_fixture_file(root: &Path, filename: &str, contents: &str) -> PathBuf {
        fs::create_dir_all(root).expect("fixture directory should exist");
        let path = root.join(filename);
        fs::write(&path, contents).expect("fixture file should be written");
        path
    }

    #[test]
    fn server_profile_game_version_defaults_and_round_trips() {
        let db_path = temp_db_path("profile-game-version");
        ensure_db(&db_path).expect("db should initialize");

        let snapshot = save_server_profile(
            &db_path,
            SaveServerProfileInput {
                id: Some(String::from("profile-default")),
                name: String::from("Default"),
                base_url: String::from("https://example.test"),
                game_version: None,
            },
        )
        .expect("profile without game version should save")
        .0;
        let default_profile = snapshot
            .profiles
            .iter()
            .find(|profile| profile.id == "profile-default")
            .expect("saved profile should be listed");
        assert_eq!(default_profile.game_version, "ootp27");
        assert_eq!(
            load_profile_game_version(&db_path, "profile-default").expect("lookup should succeed"),
            "ootp27"
        );

        let snapshot = save_server_profile(
            &db_path,
            SaveServerProfileInput {
                id: Some(String::from("profile-28")),
                name: String::from("Next"),
                base_url: String::from("https://example.test"),
                game_version: Some(String::from(" ootp28 ")),
            },
        )
        .expect("profile with explicit game version should save")
        .0;
        let next_profile = snapshot
            .profiles
            .iter()
            .find(|profile| profile.id == "profile-28")
            .expect("saved profile should be listed");
        assert_eq!(next_profile.game_version, "ootp28");
        assert_eq!(
            load_profile_game_version(&db_path, "profile-28").expect("lookup should succeed"),
            "ootp28"
        );
    }

    fn profile_input(id: Option<&str>, name: &str, url: &str) -> SaveServerProfileInput {
        SaveServerProfileInput {
            id: id.map(String::from),
            name: String::from(name),
            base_url: String::from(url),
            game_version: None,
        }
    }

    #[test]
    fn fresh_db_gets_selected_default_profile() {
        let db_path = temp_db_path("default-fresh");
        ensure_db(&db_path).expect("db should initialize");
        let snapshot = load_snapshot(&db_path).expect("snapshot should load");
        assert_eq!(snapshot.profiles.len(), 1);
        assert!(snapshot.profiles[0].is_default);
        assert_eq!(snapshot.profiles[0].id, "xips-default");
        assert_eq!(snapshot.selected_profile_id, "xips-default");

        ensure_db(&db_path).expect("second init should succeed");
        let snapshot = load_snapshot(&db_path).expect("snapshot should load");
        assert_eq!(snapshot.profiles.len(), 1);
    }

    #[test]
    fn existing_default_url_profile_is_adopted() {
        let db_path = temp_db_path("default-adopt");
        ensure_db(&db_path).expect("db should initialize");
        let connection = open_db(&db_path).expect("open");
        connection
            .execute("DELETE FROM server_profiles", [])
            .expect("clear");
        drop(connection);
        save_server_profile(
            &db_path,
            profile_input(Some("custom-id"), "My XiPS", "https://xips.xtoforas.com/"),
        )
        .expect("save");
        ensure_db(&db_path).expect("rerun");
        let snapshot = load_snapshot(&db_path).expect("snapshot");
        assert_eq!(snapshot.profiles.len(), 1);
        assert_eq!(snapshot.profiles[0].id, "custom-id");
        assert_eq!(snapshot.profiles[0].name, "My XiPS");
        assert!(snapshot.profiles[0].is_default);
    }

    #[test]
    fn selected_custom_profile_survives_rerun() {
        let db_path = temp_db_path("default-custom-selected");
        ensure_db(&db_path).expect("db should initialize");
        save_server_profile(
            &db_path,
            profile_input(Some("local"), "Local", "http://localhost:8080"),
        )
        .expect("save");
        add_watch_root(
            &db_path,
            AddWatchRootInput {
                profile_id: String::from("local"),
                path: String::from("C:/data"),
                recursive: true,
            },
        )
        .expect("watch root");
        ensure_db(&db_path).expect("rerun");
        let snapshot = load_snapshot(&db_path).expect("snapshot");
        assert_eq!(snapshot.selected_profile_id, "local");
        assert_eq!(snapshot.profiles.len(), 2);
        assert_eq!(snapshot.watch_roots.len(), 1);
    }

    #[test]
    fn missing_selection_falls_back_to_default() {
        let db_path = temp_db_path("default-missing-selection");
        ensure_db(&db_path).expect("db should initialize");
        select_server_profile(&db_path, "gone").expect("select");
        ensure_db(&db_path).expect("rerun");
        let snapshot = load_snapshot(&db_path).expect("snapshot");
        assert_eq!(snapshot.selected_profile_id, "xips-default");
    }

    #[test]
    fn delete_guards_default_and_reselects_default() {
        let db_path = temp_db_path("default-delete");
        ensure_db(&db_path).expect("db should initialize");
        assert!(delete_server_profile(&db_path, "xips-default").is_err());
        assert_eq!(load_snapshot(&db_path).expect("snapshot").profiles.len(), 1);

        save_server_profile(
            &db_path,
            profile_input(Some("local"), "Local", "http://localhost:8080"),
        )
        .expect("save");
        add_watch_root(
            &db_path,
            AddWatchRootInput {
                profile_id: String::from("local"),
                path: String::from("C:/data"),
                recursive: true,
            },
        )
        .expect("watch root");
        let snapshot = delete_server_profile(&db_path, "local").expect("delete custom");
        assert!(snapshot.watch_roots.is_empty());
        assert_eq!(snapshot.selected_profile_id, "xips-default");
        assert_eq!(snapshot.profiles.len(), 1);
    }

    #[test]
    fn use_default_server_selects_default() {
        let db_path = temp_db_path("default-use");
        ensure_db(&db_path).expect("db should initialize");
        save_server_profile(
            &db_path,
            profile_input(Some("local"), "Local", "http://localhost:8080"),
        )
        .expect("save");
        let snapshot = use_default_server_profile(&db_path).expect("use default");
        assert_eq!(snapshot.selected_profile_id, "xips-default");
    }

    #[test]
    fn save_rejects_default_url_change_and_bad_input() {
        let db_path = temp_db_path("default-save-guard");
        ensure_db(&db_path).expect("db should initialize");
        assert!(save_server_profile(
            &db_path,
            profile_input(Some("xips-default"), "XiPS", "https://other.test")
        )
        .is_err());
        assert!(save_server_profile(
            &db_path,
            profile_input(Some("xips-default"), "Renamed", "https://xips.xtoforas.com/")
        )
        .is_ok());
        assert!(save_server_profile(&db_path, profile_input(None, "  ", "https://x.test")).is_err());
    }

    #[test]
    fn validate_server_url_rules() {
        assert!(validate_server_url("ftp://x.test").is_err());
        assert!(validate_server_url("not a url").is_err());
        assert_eq!(
            validate_server_url("http://localhost:8080/").expect("ok"),
            (String::from("http://localhost:8080"), None)
        );
        assert!(validate_server_url("http://127.0.0.1:8080").expect("ok").1.is_none());
        assert!(validate_server_url("http://staging.example.com").expect("ok").1.is_some());
        assert!(validate_server_url("https://x.test").expect("ok").1.is_none());
    }

    fn scan_result(path: &Path, source_modified_at: &str) -> ScanResult {
        scan_result_with_checksum(path, source_modified_at, "checksum-1")
    }

    fn scan_result_with_checksum(
        path: &Path,
        source_modified_at: &str,
        checksum: &str,
    ) -> ScanResult {
        ScanResult {
            watch_root_id: String::from("root-1"),
            path: path.to_string_lossy().into_owned(),
            filename: path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_string(),
            file_kind: String::from("stats_export"),
            checksum: checksum.to_string(),
            team_count: 16,
            source_modified_at: source_modified_at.to_string(),
            format_id: String::new(),
            validation_error: String::new(),
        }
    }

    #[test]
    fn matches_format_using_prefix_and_fixed_suffix_length() {
        let formats = vec![format("fmt-1", "12"), format("fmt-2", "345")];
        let matched =
            match_format_for_tournament_id(&formats, "3456789", 0).expect("format should match");
        assert_eq!(matched.id, "fmt-2");
    }

    #[test]
    fn rejects_when_no_prefix_matches_tournament_id() {
        let formats = vec![format("fmt-1", "12")];
        let error =
            match_format_for_tournament_id(&formats, "99999", 0).expect_err("match should fail");
        assert_eq!(error, "tournament_id_format_not_found");
    }

    #[test]
    fn rejects_when_multiple_formats_share_same_prefix() {
        let formats = vec![format("fmt-1", "12"), format("fmt-2", "12")];
        let error = match_format_for_tournament_id(&formats, "120001", 0)
            .expect_err("match should be ambiguous");
        assert_eq!(error, "tournament_id_prefix_ambiguous");
    }

    #[test]
    fn allows_prefix_match_when_export_has_fewer_teams_than_format() {
        let mut format = format("fmt-1", "12");
        format.teams_per_tournament = 16;
        let matched = match_format_for_tournament_id(&[format], "120001", 15)
            .expect("match should allow fewer detected teams");
        assert_eq!(matched.id, "fmt-1");
    }

    #[test]
    fn rejects_prefix_match_when_export_has_more_teams_than_format() {
        let mut format = format("fmt-1", "12");
        format.teams_per_tournament = 16;
        let error =
            match_format_for_tournament_id(&[format], "120001", 17).expect_err("match should fail");
        assert_eq!(error, "tournament_id_format_not_found");
    }

    #[test]
    fn auto_assigns_prefix_match_when_export_has_fewer_teams_than_format() {
        let db_path = temp_db_path("auto-assigns-prefix-match-fewer-teams");
        let fixture_root = db_path
            .parent()
            .expect("db path should have parent")
            .join("watch");
        let csv_path = write_fixture_file(
            &fixture_root,
            "120001.csv",
            "POS,CID,VLvl,PA,IP,ERA+,FRM,ARM\nCF,1,1,10,2,100,0,0\n",
        );

        ensure_db(&db_path).expect("db should initialize");
        let mut cached_format = format("fmt-1", "12");
        cached_format.teams_per_tournament = 16;
        cache_formats(&db_path, &[cached_format]).expect("formats should cache");

        let mut scan = scan_result(&csv_path, "1000");
        scan.team_count = 15;
        let snapshot =
            save_scan_results(&db_path, "profile-1", &[scan]).expect("scan should succeed");
        let detected = snapshot
            .detected_files
            .first()
            .expect("detected file should exist");
        let upload_job = snapshot
            .upload_jobs
            .first()
            .expect("upload job should exist");

        assert_eq!(detected.format_id, "fmt-1");
        assert_eq!(detected.tournament_id, "120001");
        assert_eq!(upload_job.format_id, "fmt-1");
        assert_eq!(upload_job.tournament_id, "120001");
        assert_eq!(upload_job.local_state, "queued_local");

        if let Some(parent) = db_path.parent() {
            if parent.exists() {
                fs::remove_dir_all(parent).expect("temporary directory should be removed");
            }
        }
    }

    fn remove_test_dir(db_path: &Path) {
        if let Some(parent) = db_path.parent() {
            if parent.exists() {
                fs::remove_dir_all(parent).expect("temporary directory should be removed");
            }
        }
    }

    /// Seeds one queued job per filename and returns the job ids in the same order.
    fn seed_queued_jobs(test_name: &str, filenames: &[&str]) -> (PathBuf, Vec<String>) {
        let db_path = temp_db_path(test_name);
        ensure_db(&db_path).expect("db should initialize");
        let watch = db_path.parent().expect("parent").join("watch");
        let rows = filenames
            .iter()
            .map(|filename| {
                let csv_path = write_fixture_file(&watch, filename, "POS,CID\n");
                scan_result_with_checksum(&csv_path, "1000", filename)
            })
            .collect::<Vec<ScanResult>>();
        let snapshot = save_scan_results(&db_path, "profile-1", &rows).expect("scan should save");
        let ids = filenames
            .iter()
            .map(|filename| {
                snapshot
                    .upload_jobs
                    .iter()
                    .find(|job| job.checksum == *filename)
                    .expect("job should exist")
                    .id
                    .clone()
            })
            .collect();
        (db_path, ids)
    }

    fn set_job_state(db_path: &Path, upload_job_id: &str, local_state: &str, upload_id: &str) {
        open_db(db_path)
            .expect("db should open")
            .execute(
                "UPDATE upload_jobs SET local_state = ?2, upload_id = ?3 WHERE upload_job_id = ?1",
                rusqlite::params![upload_job_id, local_state, upload_id],
            )
            .expect("job state should update");
    }

    #[test]
    fn bulk_ignore_skips_jobs_that_finished_and_stays_restorable() {
        let (db_path, ids) = seed_queued_jobs("bulk-ignore", &["a.csv", "b.csv", "c.csv", "d.csv"]);
        set_job_state(&db_path, &ids[0], "failed_terminal", "");
        set_job_state(&db_path, &ids[1], "complete", "upload-1");
        set_job_state(&db_path, &ids[2], "queued_local", "");

        let mut selected = ids[..3].to_vec();
        selected.push(String::from("missing"));
        assert_eq!(super::ignore_upload_jobs(&db_path, &selected), Ok(2));

        let state_of = |id: &str| {
            super::load_upload_job_by_id(&db_path, id)
                .expect("job should load")
                .local_state
        };
        assert_eq!(state_of(&ids[0]), "ignored");
        assert_eq!(state_of(&ids[1]), "complete");
        assert_eq!(state_of(&ids[2]), "ignored");
        assert_ne!(state_of(&ids[3]), "ignored");

        super::restore_ignored_upload_job(&db_path, &ids[0]).expect("restore should succeed");
        assert_eq!(state_of(&ids[0]), "failed_terminal");
        assert_eq!(
            super::ignore_upload_job(&db_path, &ids[1]),
            Err(String::from("ignorable_upload_job_required"))
        );
        remove_test_dir(&db_path);
    }

    #[test]
    fn bulk_dismiss_removes_local_jobs_and_keeps_uploaded_ones() {
        let (db_path, ids) =
            seed_queued_jobs("bulk-dismiss", &["a.csv", "b.csv", "c.csv", "d.csv", "e.csv"]);
        set_job_state(&db_path, &ids[0], "queued_local", "");
        set_job_state(&db_path, &ids[1], "duplicate_skipped_local", "upload-1");
        set_job_state(&db_path, &ids[2], "queued_local", "upload-2");
        let staged_paths = ids
            .iter()
            .map(|id| {
                let job = super::load_upload_job_by_id(&db_path, id).expect("job should load");
                PathBuf::from(job.staged_path)
            })
            .collect::<Vec<PathBuf>>();
        assert!(staged_paths.iter().all(|path| path.exists()));
        // A staged copy that can't be deleted as a file must not block the others.
        fs::remove_file(&staged_paths[0]).expect("staged copy should be removed");
        fs::create_dir(&staged_paths[0]).expect("directory should take its place");

        assert_eq!(super::dismiss_upload_jobs(&db_path, &ids[..4]), Ok(3));

        let snapshot = load_snapshot(&db_path).expect("snapshot should load");
        let state_of = |id: &str| {
            snapshot
                .upload_jobs
                .iter()
                .find(|job| job.id == id)
                .map(|job| job.local_state.as_str())
        };
        assert_eq!(state_of(&ids[0]), None);
        assert_eq!(state_of(&ids[1]), Some("complete"));
        assert_eq!(state_of(&ids[2]), Some("queued_local"));
        assert_eq!(state_of(&ids[3]), None);
        assert!(state_of(&ids[4]).is_some());
        assert_eq!(snapshot.detected_files.len(), 3);
        assert!(!staged_paths[3].exists());
        assert!(staged_paths[4].exists());
        assert!(snapshot
            .diagnostics
            .iter()
            .any(|event| event.message == "Could not remove staged copy"));
        remove_test_dir(&db_path);
    }

    #[test]
    fn change_probe_reports_only_new_writes() {
        let db_path = temp_db_path("change-probe");
        ensure_db(&db_path).expect("db should initialize");
        let mut probe = super::ChangeProbe::open(&db_path).expect("probe should open");
        assert!(probe.changed());
        assert!(!probe.changed());
        load_snapshot(&db_path).expect("snapshot should load");
        assert!(!probe.changed());
        super::write_diagnostic_event(&db_path, "info", "queue", "message", "detail")
            .expect("event should save");
        assert!(probe.changed());
        assert!(!probe.changed());
        drop(probe);
        remove_test_dir(&db_path);
    }

    #[test]
    fn prune_keeps_events_inside_the_retention_window() {
        let db_path = temp_db_path("prune-diagnostics");
        ensure_db(&db_path).expect("db should initialize");
        let connection = open_db(&db_path).expect("db should open");
        let insert = |id: &str, created_at: &str| {
            connection
                .execute(
                    "INSERT INTO diagnostic_events (event_id, level, category, message, detail, created_at)
                     VALUES (?1, 'info', 'queue', 'message', '', ?2)",
                    rusqlite::params![id, created_at],
                )
                .expect("event should insert");
        };
        insert("old", "2000-01-01T00:00:00.000Z");
        insert("new", &super::now_iso());

        assert_eq!(super::prune_diagnostic_events(&db_path), Ok(1));

        let ids = load_snapshot(&db_path)
            .expect("snapshot should load")
            .diagnostics
            .into_iter()
            .map(|event| event.id)
            .collect::<Vec<String>>();
        assert_eq!(ids, vec![String::from("new")]);
        drop(connection);
        remove_test_dir(&db_path);
    }

    fn league_fixture(test_name: &str, filename: &str) -> (PathBuf, PathBuf) {
        let db_path = temp_db_path(test_name);
        let fixture_root = db_path
            .parent()
            .expect("db path should have parent")
            .join("watch");
        let csv_path = write_fixture_file(
            &fixture_root,
            filename,
            "POS,CID,VLvl,PA,IP,ERA+,FRM,ARM\nCF,1,1,10,2,100,0,0\n",
        );
        ensure_db(&db_path).expect("db should initialize");
        (db_path, csv_path)
    }

    #[test]
    fn auto_assigns_league_export_and_keeps_it_on_rescan() {
        let (db_path, csv_path) = league_fixture("auto-assigns-league", "2050.403.csv");

        let mut scan = scan_result(&csv_path, "1000");
        scan.team_count = 30;
        let snapshot =
            save_scan_results(&db_path, "profile-1", &[scan.clone()]).expect("scan should succeed");
        let job = snapshot.upload_jobs.first().expect("upload job should exist");
        assert_eq!(job.format_id, "2050.403");
        assert_eq!(job.tournament_id, "");
        assert_eq!(job.local_state, "queued_local");

        let snapshot =
            save_scan_results(&db_path, "profile-1", &[scan]).expect("rescan should succeed");
        let job = snapshot.upload_jobs.first().expect("upload job should exist");
        assert_eq!(job.format_id, "2050.403");
        assert_eq!(job.local_state, "queued_local");
        assert_eq!(
            snapshot.detected_files.first().expect("detected file").format_id,
            "2050.403"
        );

        remove_test_dir(&db_path);
    }

    #[test]
    fn league_export_with_too_many_teams_stays_awaiting_assignment() {
        let (db_path, csv_path) = league_fixture("league-too-many-teams", "2050.403.csv");

        let mut scan = scan_result(&csv_path, "1000");
        scan.team_count = 40;
        let snapshot =
            save_scan_results(&db_path, "profile-1", &[scan]).expect("scan should succeed");
        let job = snapshot.upload_jobs.first().expect("upload job should exist");
        assert_eq!(job.format_id, "");
        assert_eq!(job.local_state, "awaiting_format_assignment");

        remove_test_dir(&db_path);
    }

    #[test]
    fn tournament_filename_keeps_tournament_format_over_league_rule() {
        let (db_path, csv_path) = league_fixture("tournament-over-league", "120001.csv");
        cache_formats(&db_path, &[format("fmt-1", "12")]).expect("formats should cache");

        let snapshot = save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "1000")])
            .expect("scan should succeed");
        let job = snapshot.upload_jobs.first().expect("upload job should exist");
        assert_eq!(job.format_id, "fmt-1");
        assert_eq!(job.tournament_id, "120001");

        remove_test_dir(&db_path);
    }

    fn event_format(id: &str, tournament_id: &str, teams: u32) -> TournamentFormat {
        let mut event = format(id, "");
        event.format_type = String::from("Event");
        event.tournament_id = String::from(tournament_id);
        event.teams_per_tournament = teams;
        event
    }

    #[test]
    fn short_event_filename_matches_exact_event_format() {
        let (db_path, csv_path) = league_fixture("event-713", "713.csv");
        cache_formats(&db_path, &[event_format("event-713", "713", 128)])
            .expect("formats should cache");
        let snapshot = save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "1000")])
            .expect("scan should succeed");
        let job = snapshot.upload_jobs.first().expect("upload job should exist");
        assert_eq!(job.format_id, "event-713");
        assert_eq!(job.tournament_id, "713");
        remove_test_dir(&db_path);
    }

    #[test]
    fn exact_event_id_beats_prefix_format() {
        let (db_path, csv_path) = league_fixture("event-over-prefix", "1010006.csv");
        let mut iron = format("iron-quick", "101");
        iron.teams_per_tournament = 16;
        cache_formats(&db_path, &[iron, event_format("event-p7", "1010006", 128)])
            .expect("formats should cache");
        let snapshot = save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "1000")])
            .expect("scan should succeed");
        let job = snapshot.upload_jobs.first().expect("upload job should exist");
        assert_eq!(job.format_id, "event-p7");
        assert_eq!(job.tournament_id, "1010006");
        remove_test_dir(&db_path);
    }

    #[test]
    fn league_filename_ignores_short_event_id_inside_name() {
        let (db_path, csv_path) = league_fixture("league-vs-event", "2050.403.csv");
        cache_formats(&db_path, &[event_format("event-403", "403", 128)])
            .expect("formats should cache");
        let mut scan = scan_result(&csv_path, "1000");
        scan.team_count = 30;
        let snapshot =
            save_scan_results(&db_path, "profile-1", &[scan]).expect("scan should succeed");
        let job = snapshot.upload_jobs.first().expect("upload job should exist");
        assert_eq!(job.format_id, "2050.403");
        assert_eq!(job.tournament_id, "");
        remove_test_dir(&db_path);
    }

    #[test]
    fn event_match_checks_team_count_and_skips_prefix_logic() {
        let formats = vec![format("iron", "101"), event_format("event-p7", "1010006", 16)];
        let error = match_format_for_tournament_id(&formats, "1010006", 20)
            .expect_err("too many teams for the event");
        assert_eq!(error, "tournament_id_format_not_found");
        let matched = match_format_for_tournament_id(&formats, "1010006", 16).expect("match");
        assert_eq!(matched.id, "event-p7");
    }

    #[test]
    fn manual_tournament_assignment_accepts_event_id() {
        let (db_path, csv_path) = league_fixture("manual-event", "sortable_stats.csv");
        cache_formats(&db_path, &[event_format("event-713", "713", 128)])
            .expect("formats should cache");
        let snapshot = save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "1000")])
            .expect("scan should succeed");
        let id = snapshot.detected_files[0].id.clone();
        let snapshot = assign_detected_file_tournament(&db_path, &id, "713")
            .expect("manual assignment should succeed");
        assert_eq!(snapshot.detected_files[0].format_id, "event-713");
        assert_eq!(snapshot.detected_files[0].tournament_id, "713");
        remove_test_dir(&db_path);
    }

    #[test]
    fn manual_league_assignment_checks_team_count() {
        assert!(super::ensure_format_matches_team_count(&[], "2050.403", 30).is_ok());
        assert_eq!(
            super::ensure_format_matches_team_count(&[], "2050.403", 40),
            Err(String::from("league_team_count_mismatch"))
        );
    }

    #[test]
    fn refreshed_timestamp_does_not_reuse_previous_assignment() {
        let db_path = temp_db_path("refreshed-timestamp");
        let fixture_root = db_path
            .parent()
            .expect("db path should have parent")
            .join("watch");
        let csv_path = write_fixture_file(
            &fixture_root,
            "sortable_stats.csv",
            "POS,CID,VLvl,PA,IP,ERA+,FRM,ARM\nCF,1,1,10,2,100,0,0\n",
        );

        ensure_db(&db_path).expect("db should initialize");
        let mut cached_format = format("fmt-old", "12");
        cached_format.teams_per_tournament = 16;
        cache_formats(&db_path, &[cached_format]).expect("formats should cache");
        let first_snapshot =
            save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "1000")])
                .expect("first scan should succeed");
        let detected_file_id = first_snapshot
            .detected_files
            .first()
            .expect("detected file should exist")
            .id
            .clone();

        assign_detected_file_format(&db_path, &detected_file_id, "fmt-old")
            .expect("manual assignment should succeed");
        save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "2000")])
            .expect("second scan should succeed");

        let snapshot = load_snapshot(&db_path).expect("snapshot should load");
        let refreshed_job = snapshot
            .upload_jobs
            .iter()
            .find(|job| job.source_modified_at == "2000")
            .expect("refreshed upload job should exist");
        let original_job = snapshot
            .upload_jobs
            .iter()
            .find(|job| job.source_modified_at == "1000")
            .expect("original upload job should remain");

        assert_eq!(refreshed_job.format_id, "");
        assert_eq!(refreshed_job.tournament_id, "");
        assert_eq!(original_job.format_id, "fmt-old");
        assert_eq!(snapshot.detected_files.len(), 1);
        assert_eq!(snapshot.detected_files[0].source_modified_at, "2000");
        assert_eq!(snapshot.detected_files[0].format_id, "");

        if let Some(parent) = db_path.parent() {
            if parent.exists() {
                fs::remove_dir_all(parent).expect("temporary directory should be removed");
            }
        }
    }

    #[test]
    fn changed_checksum_with_same_timestamp_does_not_reuse_previous_assignment() {
        let db_path = temp_db_path("changed-checksum-same-timestamp");
        let fixture_root = db_path
            .parent()
            .expect("db path should have parent")
            .join("watch");
        let csv_path = write_fixture_file(
            &fixture_root,
            "sortable_stats.csv",
            "POS,CID,VLvl,PA,IP,ERA+,FRM,ARM\nCF,1,1,10,2,100,0,0\n",
        );

        ensure_db(&db_path).expect("db should initialize");
        let mut cached_format = format("fmt-old", "12");
        cached_format.teams_per_tournament = 16;
        cache_formats(&db_path, &[cached_format]).expect("formats should cache");
        let first_snapshot = save_scan_results(
            &db_path,
            "profile-1",
            &[scan_result_with_checksum(&csv_path, "1000", "checksum-1")],
        )
        .expect("first scan should succeed");
        let detected_file_id = first_snapshot
            .detected_files
            .first()
            .expect("detected file should exist")
            .id
            .clone();

        assign_detected_file_format(&db_path, &detected_file_id, "fmt-old")
            .expect("manual assignment should succeed");
        save_scan_results(
            &db_path,
            "profile-1",
            &[scan_result_with_checksum(&csv_path, "1000", "checksum-2")],
        )
        .expect("second scan should succeed");

        let snapshot = load_snapshot(&db_path).expect("snapshot should load");
        let refreshed_job = snapshot
            .upload_jobs
            .iter()
            .find(|job| job.checksum == "checksum-2")
            .expect("new upload job should exist");
        let original_job = snapshot
            .upload_jobs
            .iter()
            .find(|job| job.checksum == "checksum-1")
            .expect("original upload job should remain");

        assert_eq!(refreshed_job.format_id, "");
        assert_eq!(refreshed_job.tournament_id, "");
        assert_eq!(refreshed_job.local_state, "awaiting_format_assignment");
        assert_eq!(original_job.format_id, "fmt-old");
        assert_eq!(snapshot.detected_files.len(), 1);
        assert_eq!(snapshot.detected_files[0].checksum, "checksum-2");
        assert_eq!(snapshot.detected_files[0].format_id, "");

        if let Some(parent) = db_path.parent() {
            if parent.exists() {
                fs::remove_dir_all(parent).expect("temporary directory should be removed");
            }
        }
    }

    #[test]
    fn unchanged_rescan_preserves_upload_job_updated_at() {
        let db_path = temp_db_path("unchanged-rescan-updated-at");
        let fixture_root = db_path
            .parent()
            .expect("db path should have parent")
            .join("watch");
        let csv_path = write_fixture_file(
            &fixture_root,
            "sortable_stats.csv",
            "POS,CID,VLvl,PA,IP,ERA+,FRM,ARM\nCF,1,1,10,2,100,0,0\n",
        );

        ensure_db(&db_path).expect("db should initialize");
        let first_snapshot =
            save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "1000")])
                .expect("first scan should succeed");
        let first_updated_at = first_snapshot
            .upload_jobs
            .first()
            .expect("upload job should exist")
            .updated_at
            .clone();

        std::thread::sleep(Duration::from_millis(5));

        save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "1000")])
            .expect("second scan should succeed");

        let snapshot = load_snapshot(&db_path).expect("snapshot should load");
        let unchanged_job = snapshot
            .upload_jobs
            .first()
            .expect("upload job should still exist");

        assert_eq!(unchanged_job.updated_at, first_updated_at);
        assert_eq!(unchanged_job.source_modified_at, "1000");
        assert_eq!(unchanged_job.local_presence, "present");

        if let Some(parent) = db_path.parent() {
            if parent.exists() {
                fs::remove_dir_all(parent).expect("temporary directory should be removed");
            }
        }
    }

    #[test]
    fn tracks_pending_upload_batch_ids_until_batch_release() {
        let db_path = temp_db_path("pending-upload-batches");
        let fixture_root = db_path
            .parent()
            .expect("db path should have parent")
            .join("watch");
        let csv_path = write_fixture_file(
            &fixture_root,
            "sortable_stats.csv",
            "POS,CID,VLvl,PA,IP,ERA+,FRM,ARM\nCF,1,1,10,2,100,0,0\n",
        );

        ensure_db(&db_path).expect("db should initialize");
        let snapshot = save_scan_results(&db_path, "profile-1", &[scan_result(&csv_path, "1000")])
            .expect("scan should succeed");
        let upload_job_id = snapshot
            .upload_jobs
            .first()
            .expect("upload job should exist")
            .id
            .clone();

        let connection = super::open_db(&db_path).expect("db should open");
        connection
            .execute(
                "
          UPDATE upload_jobs
          SET upload_id = 'upload-1',
              local_state = 'uploaded_waiting_server',
              upload_batch_id = 'batch-1'
          WHERE upload_job_id = ?1
          ",
                rusqlite::params![upload_job_id],
            )
            .expect("upload job should update");

        assert_eq!(
            list_pending_upload_batch_ids_for_profile(&db_path, "profile-1")
                .expect("batch ids should load"),
            vec![String::from("batch-1")]
        );

        clear_upload_batch_id_for_profile_batch(&db_path, "profile-1", "batch-1")
            .expect("batch id should clear");
        assert!(
            list_pending_upload_batch_ids_for_profile(&db_path, "profile-1")
                .expect("batch ids should reload")
                .is_empty()
        );

        // Windows cannot delete the directory while the connection holds the db file open.
        drop(connection);
        if let Some(parent) = db_path.parent() {
            if parent.exists() {
                fs::remove_dir_all(parent).expect("temporary directory should be removed");
            }
        }
    }
}

mod chrono_like {
    pub fn to_iso_string(time: std::time::SystemTime) -> String {
        let duration = time
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_else(|_| std::time::Duration::from_secs(0));
        let secs = duration.as_secs() as i64;
        let nanos = duration.subsec_nanos();
        let datetime = time_format::DateTime::from_unix(secs, nanos);
        datetime.to_iso_string()
    }

    mod time_format {
        pub struct DateTime {
            year: i32,
            month: u32,
            day: u32,
            hour: u32,
            minute: u32,
            second: u32,
            millis: u32,
        }

        impl DateTime {
            pub fn from_unix(secs: i64, nanos: u32) -> Self {
                let days = secs.div_euclid(86_400);
                let seconds_of_day = secs.rem_euclid(86_400) as u32;
                let (year, month, day) = civil_from_days(days);
                Self {
                    year,
                    month,
                    day,
                    hour: seconds_of_day / 3_600,
                    minute: (seconds_of_day % 3_600) / 60,
                    second: seconds_of_day % 60,
                    millis: nanos / 1_000_000,
                }
            }

            pub fn to_iso_string(&self) -> String {
                format!(
                    "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
                    self.year,
                    self.month,
                    self.day,
                    self.hour,
                    self.minute,
                    self.second,
                    self.millis
                )
            }
        }

        fn civil_from_days(days_since_epoch: i64) -> (i32, u32, u32) {
            let z = days_since_epoch + 719_468;
            let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
            let year = yoe as i32 + era as i32 * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let day = doy - (153 * mp + 2) / 5 + 1;
            let month = mp + if mp < 10 { 3 } else { -9 };
            let year = year + if month <= 2 { 1 } else { 0 };
            (year, month as u32, day as u32)
        }
    }
}
