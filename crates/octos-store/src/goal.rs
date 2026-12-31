//! Minimal persistent goal + cron storage (`goals` SQLite table) and 5-field UTC cron matcher.

use chrono::{Datelike, Timelike};
use eyre::{Result, bail};
use octos_ui_protocol::{GoalRecord, GoalStatus};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::{Store, ms_to_utc, now_ms};

pub const DEFAULT_GOAL_MAX_TURNS: u32 = 10;

#[derive(Debug, Default, Clone)]
pub struct GoalPatch<'a> {
    pub title: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub status: Option<GoalStatus>,
    pub max_turns: Option<u32>,
    pub interval_secs: Option<Option<u64>>,
    pub cron_expr: Option<Option<&'a str>>,
    pub delivery_channel_id: Option<Option<&'a str>>,
    pub delivery_chat_id: Option<Option<&'a str>>,
}

/// Validate a standard 5-field cron expression (`min hour dom month dow`).
pub fn validate_cron_expr(expr: &str) -> Result<()> {
    parse_cron(expr).map(|_| ())
}

/// Check whether `expr` matches `now_ms_val` (UTC) and has not already fired in the same minute.
pub fn cron_is_due(expr: &str, last_run_at_ms: Option<i64>, now_ms_val: i64) -> bool {
    if last_run_at_ms.is_some_and(|prev| prev / 60_000 >= now_ms_val / 60_000) {
        return false;
    }
    let Ok(m) = parse_cron(expr) else {
        return false;
    };
    let dt = ms_to_utc(now_ms_val);
    let vals = [
        dt.minute(),
        dt.hour(),
        dt.day(),
        dt.month(),
        dt.weekday().num_days_from_sunday(),
    ];
    m.iter()
        .zip(vals)
        .all(|(&mask, v)| v < 64 && (mask & (1u64 << v)) != 0)
}

fn parse_cron(expr: &str) -> Result<[u64; 5]> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        bail!("cron expression must have 5 fields (min hour dom month dow), got `{expr}`");
    }
    let bounds = [(0u32, 59u32), (0, 23), (1, 31), (1, 12), (0, 7)];
    let mut masks = [0u64; 5];
    for (idx, (&part, &(min, max))) in parts.iter().zip(bounds.iter()).enumerate() {
        let mut mask = 0u64;
        for token in part.split(',') {
            if token.is_empty() {
                bail!("empty cron item in `{expr}`");
            }
            let (base, step) = match token.split_once('/') {
                Some((b, s)) => {
                    let st: u32 = s.parse().map_err(|_| eyre::eyre!("bad cron step `{s}`"))?;
                    if st == 0 {
                        bail!("cron step must be >= 1 in `{expr}`");
                    }
                    (b, st)
                }
                None => (token, 1u32),
            };
            let (start, end) = if base == "*" {
                (min, max)
            } else if let Some((a, b)) = base.split_once('-') {
                let (a, b): (u32, u32) = (
                    a.parse().map_err(|_| eyre::eyre!("bad cron value `{a}`"))?,
                    b.parse().map_err(|_| eyre::eyre!("bad cron value `{b}`"))?,
                );
                if a < min || b > max || a > b {
                    bail!("cron range `{base}` out of bounds ({min}..={max})");
                }
                (a, b)
            } else {
                let v: u32 = base
                    .parse()
                    .map_err(|_| eyre::eyre!("bad cron value `{base}`"))?;
                if v < min || v > max {
                    bail!("cron value `{v}` out of bounds ({min}..={max})");
                }
                (v, if token.contains('/') { max } else { v })
            };
            let mut cur = start;
            while cur <= end {
                mask |= 1u64 << if idx == 4 && cur == 7 { 0 } else { cur };
                cur = cur.saturating_add(step);
            }
        }
        masks[idx] = mask;
    }
    Ok(masks)
}

fn clean_cron(expr: Option<&str>) -> Result<Option<String>> {
    let cleaned = expr
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ref e) = cleaned {
        validate_cron_expr(e)?;
    }
    Ok(cleaned)
}

fn clean_opt(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn row_to_goal(row: &rusqlite::Row<'_>) -> rusqlite::Result<GoalRecord> {
    let status_raw: String = row.get(5)?;
    let (max_t, run_t, iv): (i64, i64, Option<i64>) = (row.get(7)?, row.get(8)?, row.get(9)?);
    Ok(GoalRecord {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_root: row.get(2)?,
        title: row.get(3)?,
        prompt: row.get(4)?,
        status: GoalStatus::parse(&status_raw).unwrap_or(GoalStatus::Paused),
        session_id: row.get(6)?,
        max_turns: max_t.max(1) as u32,
        turns_run: run_t.max(0) as u32,
        interval_secs: iv.and_then(|v| (v >= 0).then_some(v as u64)),
        cron_expr: row.get(10)?,
        delivery_channel_id: row.get(15)?,
        delivery_chat_id: row.get(16)?,
        last_summary: row.get(11)?,
        last_error: row.get(12)?,
        created_at: ms_to_utc(row.get(13)?),
        updated_at: ms_to_utc(row.get(14)?),
    })
}

const COLS: &str = "id, profile_id, workspace_root, title, prompt, status, session_id, \
    max_turns, turns_run, interval_secs, cron_expr, last_summary, last_error, \
    created_at_ms, updated_at_ms, delivery_channel_id, delivery_chat_id";

impl Store {
    #[allow(clippy::too_many_arguments)]
    pub fn create_goal(
        &self,
        profile_id: &str,
        workspace_root: &str,
        title: &str,
        prompt: &str,
        session_id: &str,
        max_turns: Option<u32>,
        interval_secs: Option<u64>,
        cron_expr: Option<&str>,
        delivery_channel_id: Option<&str>,
        delivery_chat_id: Option<&str>,
    ) -> Result<GoalRecord> {
        let (title, prompt) = (title.trim(), prompt.trim());
        if title.is_empty() || prompt.is_empty() {
            bail!("goal title and prompt must not be empty");
        }
        let cron_clean = clean_cron(cron_expr)?;
        let delivery_channel = clean_opt(delivery_channel_id);
        let delivery_chat = delivery_channel
            .as_ref()
            .and_then(|_| clean_opt(delivery_chat_id));
        let max_turns = max_turns.unwrap_or(DEFAULT_GOAL_MAX_TURNS).max(1);
        let interval = interval_secs.map(|s| s.max(1) as i64);
        let (id, now) = (format!("gol_{}", Uuid::now_v7().simple()), now_ms());
        self.lock_conn().execute(
            "INSERT INTO goals (id, profile_id, workspace_root, title, prompt, status, session_id,
                max_turns, turns_run, interval_secs, cron_expr, last_summary, last_error,
                last_run_at_ms, created_at_ms, updated_at_ms, delivery_channel_id, delivery_chat_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,0,?9,?10,NULL,NULL,NULL,?11,?11,?12,?13)",
            params![
                &id,
                profile_id,
                workspace_root,
                title,
                prompt,
                GoalStatus::Active.as_str(),
                session_id,
                max_turns as i64,
                interval,
                cron_clean.as_deref(),
                now,
                delivery_channel.as_deref(),
                delivery_chat.as_deref(),
            ],
        )?;
        Ok(GoalRecord {
            id,
            profile_id: profile_id.into(),
            workspace_root: workspace_root.into(),
            title: title.into(),
            prompt: prompt.into(),
            status: GoalStatus::Active,
            session_id: session_id.into(),
            max_turns,
            turns_run: 0,
            interval_secs: interval.map(|v| v as u64),
            cron_expr: cron_clean,
            delivery_channel_id: delivery_channel,
            delivery_chat_id: delivery_chat,
            last_summary: None,
            last_error: None,
            created_at: ms_to_utc(now),
            updated_at: ms_to_utc(now),
        })
    }

    pub fn get_goal(&self, goal_id: &str) -> Result<Option<GoalRecord>> {
        let sql = format!("SELECT {COLS} FROM goals WHERE id = ?1");
        Ok(self
            .read_conn()
            .query_row(&sql, params![goal_id], row_to_goal)
            .optional()?)
    }

    /// Return `true` if any goal (regardless of `profile_id`) is bound to `session_id`.
    pub fn session_has_goal(&self, session_id: &str) -> Result<bool> {
        let exists: Option<i64> = self
            .read_conn()
            .query_row(
                "SELECT 1 FROM goals WHERE session_id = ?1 LIMIT 1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn list_goals(
        &self,
        profile_id: Option<&str>,
        status: Option<GoalStatus>,
    ) -> Result<Vec<GoalRecord>> {
        let mut clauses = Vec::new();
        let mut vals = Vec::new();
        if let Some(pid) = profile_id.filter(|s| !s.trim().is_empty()) {
            clauses.push("profile_id = ?");
            vals.push(pid.to_string());
        }
        if let Some(st) = status {
            clauses.push("status = ?");
            vals.push(st.as_str().to_string());
        }
        let cond = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let sql = format!("SELECT {COLS} FROM goals{cond} ORDER BY updated_at_ms DESC");
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), row_to_goal)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Return active goals with remaining turns that are due by `interval_secs` or `cron_expr`.
    pub fn list_due_active_goals(&self, now_ms_val: i64) -> Result<Vec<GoalRecord>> {
        let sql = format!(
            "SELECT {COLS}, last_run_at_ms FROM goals
             WHERE status = 'active' AND turns_run < max_turns
               AND (interval_secs IS NOT NULL OR cron_expr IS NOT NULL)
             ORDER BY COALESCE(last_run_at_ms, 0) ASC, created_at_ms ASC"
        );
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((row_to_goal(row)?, row.get::<_, Option<i64>>(17)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (goal, last_run) = row?;
            let iv_due = goal.interval_secs.is_some_and(|s| {
                last_run.is_none_or(|prev| now_ms_val - prev >= (s as i64) * 1000)
            });
            let cr_due = goal
                .cron_expr
                .as_deref()
                .is_some_and(|e| cron_is_due(e, last_run, now_ms_val));
            if iv_due || cr_due {
                out.push(goal);
            }
        }
        Ok(out)
    }

    pub fn update_goal(&self, goal_id: &str, patch: GoalPatch<'_>) -> Result<Option<GoalRecord>> {
        let Some(mut cur) = self.get_goal(goal_id)? else {
            return Ok(None);
        };
        if let Some(t) = patch.title {
            let t = t.trim();
            if t.is_empty() {
                bail!("goal title must not be empty");
            }
            cur.title = t.into();
        }
        if let Some(p) = patch.prompt {
            let p = p.trim();
            if p.is_empty() {
                bail!("goal prompt must not be empty");
            }
            cur.prompt = p.into();
        }
        if let Some(st) = patch.status {
            cur.status = st;
            if st == GoalStatus::Active {
                cur.last_error = None;
            }
        }
        if let Some(m) = patch.max_turns {
            cur.max_turns = m.max(1);
        }
        if let Some(iv) = patch.interval_secs {
            cur.interval_secs = iv.map(|s| s.max(1));
        }
        if let Some(cr) = patch.cron_expr {
            cur.cron_expr = clean_cron(cr)?;
        }
        if let Some(ch) = patch.delivery_channel_id {
            cur.delivery_channel_id = clean_opt(ch);
            if cur.delivery_channel_id.is_none() {
                cur.delivery_chat_id = None;
            }
        }
        if let Some(chat) = patch.delivery_chat_id {
            cur.delivery_chat_id = if cur.delivery_channel_id.is_some() {
                clean_opt(chat)
            } else {
                None
            };
        }
        let now = now_ms();
        self.lock_conn().execute(
            "UPDATE goals SET title=?1, prompt=?2, status=?3, max_turns=?4,
             interval_secs=?5, cron_expr=?6, last_error=?7, updated_at_ms=?8,
             delivery_channel_id=?9, delivery_chat_id=?10 WHERE id=?11",
            params![
                &cur.title,
                &cur.prompt,
                cur.status.as_str(),
                cur.max_turns as i64,
                cur.interval_secs.map(|v| v as i64),
                cur.cron_expr.as_deref(),
                cur.last_error.as_deref(),
                now,
                cur.delivery_channel_id.as_deref(),
                cur.delivery_chat_id.as_deref(),
                goal_id
            ],
        )?;
        cur.updated_at = ms_to_utc(now);
        Ok(Some(cur))
    }

    pub fn record_goal_turn_success(
        &self,
        goal_id: &str,
        summary: &str,
        explicit_complete: bool,
    ) -> Result<Option<GoalRecord>> {
        let Some(mut cur) = self.get_goal(goal_id)? else {
            return Ok(None);
        };
        cur.turns_run = cur.turns_run.saturating_add(1);
        cur.last_summary = Some(summary.into());
        cur.last_error = None;
        if explicit_complete || cur.turns_run >= cur.max_turns {
            cur.status = GoalStatus::Completed;
        }
        let now = now_ms();
        self.lock_conn().execute(
            "UPDATE goals SET status=?1, turns_run=?2, last_summary=?3, last_error=NULL,
             last_run_at_ms=?4, updated_at_ms=?4 WHERE id=?5",
            params![
                cur.status.as_str(),
                cur.turns_run as i64,
                cur.last_summary.as_deref(),
                now,
                goal_id
            ],
        )?;
        cur.updated_at = ms_to_utc(now);
        Ok(Some(cur))
    }

    pub fn record_goal_turn_error(&self, goal_id: &str, error: &str) -> Result<Option<GoalRecord>> {
        let Some(mut cur) = self.get_goal(goal_id)? else {
            return Ok(None);
        };
        cur.status = GoalStatus::Failed;
        cur.last_error = Some(error.into());
        let now = now_ms();
        self.lock_conn().execute(
            "UPDATE goals SET status=?1, last_error=?2, last_run_at_ms=?3, updated_at_ms=?3 WHERE id=?4",
            params![cur.status.as_str(), error, now, goal_id],
        )?;
        cur.updated_at = ms_to_utc(now);
        Ok(Some(cur))
    }

    pub fn delete_goal(&self, goal_id: &str) -> Result<bool> {
        Ok(self
            .lock_conn()
            .execute("DELETE FROM goals WHERE id = ?1", params![goal_id])?
            > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn cron_matcher_handles_ranges_steps_lists_and_same_minute_dedup() {
        assert!(validate_cron_expr("0 9 * * 1-5").is_ok());
        assert!(validate_cron_expr("*/15 8-18 * * 0,7").is_ok());
        assert!(validate_cron_expr("0 9 * *").is_err());
        assert!(validate_cron_expr("60 9 * * *").is_err());
        assert!(validate_cron_expr("*/0 * * * *").is_err());

        // 2026-12-11 is Friday (dow = 5), 09:00 UTC
        let ts = Utc
            .with_ymd_and_hms(2026, 12, 11, 9, 0, 15)
            .unwrap()
            .timestamp_millis();
        assert!(cron_is_due("0 9 * * 1-5", None, ts));
        assert!(!cron_is_due("0 9 * * 1-5", Some(ts - 5_000), ts));
        assert!(cron_is_due("0 9 * * 1-5", Some(ts - 65_000), ts));
        assert!(!cron_is_due("0 10 * * 1-5", None, ts));
        assert!(!cron_is_due("0 9 * * 0,6", None, ts));
    }
}
