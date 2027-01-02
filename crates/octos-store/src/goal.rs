//! Minimal persistent goal + timezone-aware cron storage (`goals` & `goal_runs` SQLite tables).

use chrono::{Datelike, Duration, Timelike};
use chrono_tz::Tz;
use eyre::{Result, bail};
use octos_ui_protocol::{
    GoalDeliverableRecord, GoalRecord, GoalRunRecord, GoalStatus, GoalTrigger,
};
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
    pub timezone: Option<Option<&'a str>>,
    pub trigger: Option<Option<&'a GoalTrigger>>,
    pub delivery_channel_id: Option<Option<&'a str>>,
    pub delivery_chat_id: Option<Option<&'a str>>,
}

/// Validate a standard 5-field cron expression (`min hour dom month dow`).
pub fn validate_cron_expr(expr: &str) -> Result<()> {
    parse_cron(expr).map(|_| ())
}

/// Validate an IANA timezone name (e.g. `America/Los_Angeles`, `Asia/Shanghai`, `UTC`).
pub fn validate_timezone(raw: &str) -> Result<Tz> {
    raw.trim()
        .parse::<Tz>()
        .map_err(|_| eyre::eyre!("unknown IANA timezone `{}`", raw.trim()))
}

fn cron_matches_local(m: &[u64; 5], dt: &chrono::DateTime<Tz>) -> bool {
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

/// Check whether `expr` matches `now_ms_val` in UTC and has not already fired in the same minute.
pub fn cron_is_due(expr: &str, last_run_at_ms: Option<i64>, now_ms_val: i64) -> bool {
    cron_is_due_in_tz(expr, None, last_run_at_ms, now_ms_val)
}

/// Check whether `expr` matches `now_ms_val` in `timezone` (defaults to `UTC`), handling DST
/// spring-forward skipped windows and fall-back repeated hours cleanly.
pub fn cron_is_due_in_tz(
    expr: &str,
    timezone: Option<&str>,
    last_run_at_ms: Option<i64>,
    now_ms_val: i64,
) -> bool {
    if last_run_at_ms.is_some_and(|prev| prev / 60_000 >= now_ms_val / 60_000) {
        return false;
    }
    let Ok(m) = parse_cron(expr) else {
        return false;
    };
    let tz = timezone
        .and_then(|s| s.trim().parse::<Tz>().ok())
        .unwrap_or(chrono_tz::UTC);
    let now_utc = ms_to_utc(now_ms_val);
    let now_local = now_utc.with_timezone(&tz);

    // Fall-back dedup: if the same local wall-clock minute already fired within the last 2 hours,
    // do not fire a second time on the repeated DST hour.
    if let Some(prev_ms) = last_run_at_ms
        && now_ms_val - prev_ms < 7_200_000
    {
        let prev_local = ms_to_utc(prev_ms).with_timezone(&tz);
        if (
            prev_local.year(),
            prev_local.month(),
            prev_local.day(),
            prev_local.hour(),
            prev_local.minute(),
        ) == (
            now_local.year(),
            now_local.month(),
            now_local.day(),
            now_local.hour(),
            now_local.minute(),
        ) {
            return false;
        }
    }

    if cron_matches_local(&m, &now_local) {
        return true;
    }

    // Spring-forward recovery: on the first minute after a forward DST jump (e.g. 01:59 -> 03:00),
    // check whether any skipped wall-clock minute matched `expr` so scheduled jobs inside the
    // missing hour fire once at the first valid minute (03:00) instead of being silently lost.
    let one_min_ago_local = (now_utc - Duration::minutes(1)).with_timezone(&tz);
    let prev_naive = one_min_ago_local.naive_local();
    let cur_naive = now_local.naive_local();
    let wall_gap_mins = (cur_naive - prev_naive).num_minutes();
    if wall_gap_mins > 1 && wall_gap_mins <= 120 {
        for offset in 1..wall_gap_mins {
            let skipped = prev_naive + Duration::minutes(offset);
            let vals = [
                skipped.minute(),
                skipped.hour(),
                skipped.day(),
                skipped.month(),
                skipped.weekday().num_days_from_sunday(),
            ];
            if m.iter()
                .zip(vals)
                .all(|(&mask, v)| v < 64 && (mask & (1u64 << v)) != 0)
            {
                return true;
            }
        }
    }

    false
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

fn clean_timezone(tz: Option<&str>) -> Result<Option<String>> {
    let cleaned = tz
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ref name) = cleaned {
        let parsed = validate_timezone(name)?;
        return Ok(Some(parsed.name().to_string()));
    }
    Ok(None)
}

fn clean_opt(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn row_to_goal(row: &rusqlite::Row<'_>) -> rusqlite::Result<GoalRecord> {
    let status_raw: String = row.get(5)?;
    let (max_t, run_t, iv): (i64, i64, Option<i64>) = (row.get(7)?, row.get(8)?, row.get(9)?);
    let last_run_ms: Option<i64> = row.get(18)?;
    let trigger_raw: Option<String> = row.get(21)?;
    let trigger: Option<GoalTrigger> = trigger_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    let last_checked_ms: Option<i64> = row.get(22)?;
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
        timezone: row.get(17)?,
        trigger,
        last_checked_at: last_checked_ms.map(ms_to_utc),
        delivery_channel_id: row.get(15)?,
        delivery_chat_id: row.get(16)?,
        last_summary: row.get(11)?,
        last_error: row.get(12)?,
        last_run_at: last_run_ms.map(ms_to_utc),
        last_delivery_status: row.get(19)?,
        last_delivery_error: row.get(20)?,
        pending_approval: None,
        created_at: ms_to_utc(row.get(13)?),
        updated_at: ms_to_utc(row.get(14)?),
    })
}

fn row_to_goal_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<GoalRunRecord> {
    let turn_num: i64 = row.get(3)?;
    let started_ms: i64 = row.get(5)?;
    let finished_ms: Option<i64> = row.get(6)?;
    let deliv_raw: String = row.get(12)?;
    let deliverables: Vec<GoalDeliverableRecord> =
        serde_json::from_str(&deliv_raw).unwrap_or_default();
    Ok(GoalRunRecord {
        id: row.get(0)?,
        goal_id: row.get(1)?,
        turn_id: row.get(2)?,
        turn_number: turn_num.max(0) as u32,
        status: row.get(4)?,
        started_at: ms_to_utc(started_ms),
        finished_at: finished_ms.map(ms_to_utc),
        summary: row.get(7)?,
        output_text: row.get(8)?,
        error: row.get(9)?,
        delivery_status: row.get(10)?,
        delivery_error: row.get(11)?,
        deliverables,
    })
}

const COLS: &str = "id, profile_id, workspace_root, title, prompt, status, session_id, \
    max_turns, turns_run, interval_secs, cron_expr, last_summary, last_error, \
    created_at_ms, updated_at_ms, delivery_channel_id, delivery_chat_id, \
    timezone, last_run_at_ms, last_delivery_status, last_delivery_error, \
    trigger_json, last_checked_at_ms";

const RUN_COLS: &str = "id, goal_id, turn_id, turn_number, status, started_at_ms, finished_at_ms, \
    summary, output_text, error, delivery_status, delivery_error, deliverables_json";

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
        timezone: Option<&str>,
        delivery_channel_id: Option<&str>,
        delivery_chat_id: Option<&str>,
    ) -> Result<GoalRecord> {
        self.create_goal_with_trigger(
            profile_id,
            workspace_root,
            title,
            prompt,
            session_id,
            max_turns,
            interval_secs,
            cron_expr,
            timezone,
            None,
            delivery_channel_id,
            delivery_chat_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_goal_with_trigger(
        &self,
        profile_id: &str,
        workspace_root: &str,
        title: &str,
        prompt: &str,
        session_id: &str,
        max_turns: Option<u32>,
        interval_secs: Option<u64>,
        cron_expr: Option<&str>,
        timezone: Option<&str>,
        trigger: Option<&GoalTrigger>,
        delivery_channel_id: Option<&str>,
        delivery_chat_id: Option<&str>,
    ) -> Result<GoalRecord> {
        let (title, prompt) = (title.trim(), prompt.trim());
        if title.is_empty() || prompt.is_empty() {
            bail!("goal title and prompt must not be empty");
        }
        let cron_clean = clean_cron(cron_expr)?;
        let tz_clean = clean_timezone(timezone)?;
        let trigger_json = trigger.map(serde_json::to_string).transpose()?;
        let delivery_channel = clean_opt(delivery_channel_id);
        let delivery_chat = delivery_channel
            .as_ref()
            .and_then(|_| clean_opt(delivery_chat_id));
        let max_turns = max_turns.unwrap_or(DEFAULT_GOAL_MAX_TURNS).max(1);
        let interval = interval_secs.map(|s| s.max(1) as i64);
        let (id, now) = (format!("gol_{}", Uuid::now_v7().simple()), now_ms());
        self.lock_conn().execute(
            "INSERT INTO goals (id, profile_id, workspace_root, title, prompt, status, session_id,
                max_turns, turns_run, interval_secs, cron_expr, timezone, last_summary, last_error,
                last_run_at_ms, last_delivery_status, last_delivery_error, created_at_ms,
                updated_at_ms, delivery_channel_id, delivery_chat_id, trigger_json,
                trigger_cursor, last_checked_at_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,0,?9,?10,?11,NULL,NULL,NULL,NULL,NULL,?12,?12,?13,?14,?15,NULL,NULL)",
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
                tz_clean.as_deref(),
                now,
                delivery_channel.as_deref(),
                delivery_chat.as_deref(),
                trigger_json.as_deref(),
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
            timezone: tz_clean,
            trigger: trigger.cloned(),
            last_checked_at: None,
            delivery_channel_id: delivery_channel,
            delivery_chat_id: delivery_chat,
            last_summary: None,
            last_error: None,
            last_run_at: None,
            last_delivery_status: None,
            last_delivery_error: None,
            pending_approval: None,
            created_at: ms_to_utc(now),
            updated_at: ms_to_utc(now),
        })
    }

    pub fn get_goal(&self, goal_id: &str) -> Result<Option<GoalRecord>> {
        let sql = format!("SELECT {COLS} FROM goals WHERE id = ?1");
        let mut goal = self
            .read_conn()
            .query_row(&sql, params![goal_id], row_to_goal)
            .optional()?;
        if let Some(ref mut g) = goal
            && g.status == GoalStatus::WaitingApproval
        {
            g.pending_approval = self.get_pending_approval_for_goal(&g.id)?;
        }
        Ok(goal)
    }

    pub fn set_goal_status(&self, goal_id: &str, status: GoalStatus) -> Result<Option<GoalRecord>> {
        let now = now_ms();
        self.lock_conn().execute(
            "UPDATE goals SET status = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![status.as_str(), now, goal_id],
        )?;
        self.get_goal(goal_id)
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
        let mut goals: Vec<GoalRecord> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        drop(conn);
        for g in &mut goals {
            if g.status == GoalStatus::WaitingApproval {
                g.pending_approval = self.get_pending_approval_for_goal(&g.id)?;
            }
        }
        Ok(goals)
    }

    /// Return active goals with remaining turns that are due by `interval_secs`,
    /// `cron_expr`, poll-based `trigger` (`mcp_poll` / `calendar_upcoming`), or `run_at`.
    pub fn list_due_active_goals(&self, now_ms_val: i64) -> Result<Vec<GoalRecord>> {
        let sql = format!(
            "SELECT {COLS} FROM goals
             WHERE status = 'active' AND turns_run < max_turns
               AND (interval_secs IS NOT NULL OR cron_expr IS NOT NULL OR trigger_json IS NOT NULL)
             ORDER BY COALESCE(last_checked_at_ms, last_run_at_ms, 0) ASC, created_at_ms ASC"
        );
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_goal)?;
        let mut out = Vec::new();
        for row in rows {
            let goal = row?;
            let due = match &goal.trigger {
                Some(GoalTrigger::McpPoll { .. } | GoalTrigger::CalendarUpcoming { .. }) => {
                    let poll_secs = goal.interval_secs.unwrap_or(300).max(30);
                    let last_check = goal.last_checked_at.map(|dt| dt.timestamp_millis());
                    last_check.is_none_or(|prev| now_ms_val - prev >= (poll_secs as i64) * 1000)
                }
                Some(GoalTrigger::RunAt { at_ms }) => goal.turns_run == 0 && now_ms_val >= *at_ms,
                Some(GoalTrigger::ImEvent { .. } | GoalTrigger::Webhook { .. }) => {
                    // Push-driven triggers do not poll unless an explicit cron schedule is also set.
                    let last_run = goal.last_run_at.map(|dt| dt.timestamp_millis());
                    goal.cron_expr.as_deref().is_some_and(|e| {
                        cron_is_due_in_tz(e, goal.timezone.as_deref(), last_run, now_ms_val)
                    })
                }
                None => {
                    let last_run = goal.last_run_at.map(|dt| dt.timestamp_millis());
                    let iv_due = goal.interval_secs.is_some_and(|s| {
                        last_run.is_none_or(|prev| now_ms_val - prev >= (s as i64) * 1000)
                    });
                    let cr_due = goal.cron_expr.as_deref().is_some_and(|e| {
                        cron_is_due_in_tz(e, goal.timezone.as_deref(), last_run, now_ms_val)
                    });
                    iv_due || cr_due
                }
            };
            if due {
                out.push(goal);
            }
        }
        Ok(out)
    }

    pub fn get_goal_trigger_cursor(&self, goal_id: &str) -> Result<Option<String>> {
        Ok(self
            .read_conn()
            .query_row(
                "SELECT trigger_cursor FROM goals WHERE id = ?1",
                params![goal_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn record_goal_trigger_check(
        &self,
        goal_id: &str,
        checked_at_ms: i64,
        cursor: Option<&str>,
    ) -> Result<()> {
        if let Some(c) = cursor {
            self.lock_conn().execute(
                "UPDATE goals SET last_checked_at_ms = ?1, trigger_cursor = ?2 WHERE id = ?3",
                params![checked_at_ms, c, goal_id],
            )?;
        } else {
            self.lock_conn().execute(
                "UPDATE goals SET last_checked_at_ms = ?1 WHERE id = ?2",
                params![checked_at_ms, goal_id],
            )?;
        }
        Ok(())
    }

    /// Return all active goals with an `im_event` trigger matching `channel_id`.
    pub fn list_active_im_event_goals(&self, channel_id: &str) -> Result<Vec<GoalRecord>> {
        let sql = format!(
            "SELECT {COLS} FROM goals
             WHERE status = 'active' AND turns_run < max_turns AND trigger_json IS NOT NULL"
        );
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_goal)?;
        let mut out = Vec::new();
        for row in rows {
            let goal = row?;
            if matches!(
                &goal.trigger,
                Some(GoalTrigger::ImEvent { channel_id: cid, .. }) if cid == channel_id
            ) {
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
        if let Some(tz) = patch.timezone {
            cur.timezone = clean_timezone(tz)?;
        }
        let mut reset_cursor = false;
        if let Some(tr) = patch.trigger {
            let next = tr.cloned();
            if next != cur.trigger {
                cur.trigger = next;
                reset_cursor = true;
            }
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
        let trigger_json = cur
            .trigger
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let now = now_ms();
        if reset_cursor {
            self.lock_conn().execute(
                "UPDATE goals SET title=?1, prompt=?2, status=?3, max_turns=?4,
                 interval_secs=?5, cron_expr=?6, timezone=?7, last_error=?8, updated_at_ms=?9,
                 delivery_channel_id=?10, delivery_chat_id=?11, trigger_json=?12,
                 trigger_cursor=NULL, last_checked_at_ms=NULL WHERE id=?13",
                params![
                    &cur.title,
                    &cur.prompt,
                    cur.status.as_str(),
                    cur.max_turns as i64,
                    cur.interval_secs.map(|v| v as i64),
                    cur.cron_expr.as_deref(),
                    cur.timezone.as_deref(),
                    cur.last_error.as_deref(),
                    now,
                    cur.delivery_channel_id.as_deref(),
                    cur.delivery_chat_id.as_deref(),
                    trigger_json.as_deref(),
                    goal_id
                ],
            )?;
            cur.last_checked_at = None;
        } else {
            self.lock_conn().execute(
                "UPDATE goals SET title=?1, prompt=?2, status=?3, max_turns=?4,
                 interval_secs=?5, cron_expr=?6, timezone=?7, last_error=?8, updated_at_ms=?9,
                 delivery_channel_id=?10, delivery_chat_id=?11, trigger_json=?12 WHERE id=?13",
                params![
                    &cur.title,
                    &cur.prompt,
                    cur.status.as_str(),
                    cur.max_turns as i64,
                    cur.interval_secs.map(|v| v as i64),
                    cur.cron_expr.as_deref(),
                    cur.timezone.as_deref(),
                    cur.last_error.as_deref(),
                    now,
                    cur.delivery_channel_id.as_deref(),
                    cur.delivery_chat_id.as_deref(),
                    trigger_json.as_deref(),
                    goal_id
                ],
            )?;
        }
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
        cur.last_run_at = Some(ms_to_utc(now));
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
        cur.last_run_at = Some(ms_to_utc(now));
        cur.updated_at = ms_to_utc(now);
        Ok(Some(cur))
    }

    pub fn record_goal_delivery_status(
        &self,
        goal_id: &str,
        delivery_status: &str,
        delivery_error: Option<&str>,
    ) -> Result<Option<GoalRecord>> {
        let now = now_ms();
        self.lock_conn().execute(
            "UPDATE goals SET last_delivery_status=?1, last_delivery_error=?2, updated_at_ms=?3 WHERE id=?4",
            params![delivery_status, delivery_error, now, goal_id],
        )?;
        self.get_goal(goal_id)
    }

    pub fn start_goal_run(
        &self,
        goal_id: &str,
        turn_id: &str,
        turn_number: u32,
    ) -> Result<GoalRunRecord> {
        let id = format!("grn_{}", Uuid::now_v7().simple());
        let now = now_ms();
        self.lock_conn().execute(
            "INSERT INTO goal_runs (id, goal_id, turn_id, turn_number, status, started_at_ms,
                finished_at_ms, summary, output_text, error, delivery_status, delivery_error,
                deliverables_json)
             VALUES (?1,?2,?3,?4,'running',?5,NULL,NULL,NULL,NULL,NULL,NULL,'[]')",
            params![&id, goal_id, turn_id, turn_number as i64, now],
        )?;
        Ok(GoalRunRecord {
            id,
            goal_id: goal_id.into(),
            turn_id: turn_id.into(),
            turn_number,
            status: "running".into(),
            started_at: ms_to_utc(now),
            finished_at: None,
            summary: None,
            output_text: None,
            error: None,
            delivery_status: None,
            delivery_error: None,
            deliverables: Vec::new(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_goal_run(
        &self,
        run_id: &str,
        status: &str,
        summary: Option<&str>,
        output_text: Option<&str>,
        error: Option<&str>,
        deliverables: &[GoalDeliverableRecord],
    ) -> Result<Option<GoalRunRecord>> {
        let now = now_ms();
        let deliv_json = serde_json::to_string(deliverables).unwrap_or_else(|_| "[]".into());
        self.lock_conn().execute(
            "UPDATE goal_runs SET status=?1, finished_at_ms=?2, summary=?3, output_text=?4,
             error=?5, deliverables_json=?6 WHERE id=?7",
            params![
                status,
                now,
                summary,
                output_text,
                error,
                &deliv_json,
                run_id
            ],
        )?;
        self.get_goal_run(run_id)
    }

    pub fn update_goal_run_delivery(
        &self,
        run_id: &str,
        delivery_status: &str,
        delivery_error: Option<&str>,
    ) -> Result<Option<GoalRunRecord>> {
        self.lock_conn().execute(
            "UPDATE goal_runs SET delivery_status=?1, delivery_error=?2 WHERE id=?3",
            params![delivery_status, delivery_error, run_id],
        )?;
        self.get_goal_run(run_id)
    }

    pub fn get_goal_run(&self, run_id: &str) -> Result<Option<GoalRunRecord>> {
        let sql = format!("SELECT {RUN_COLS} FROM goal_runs WHERE id = ?1");
        Ok(self
            .read_conn()
            .query_row(&sql, params![run_id], row_to_goal_run)
            .optional()?)
    }

    pub fn list_goal_runs(&self, goal_id: &str, limit: usize) -> Result<Vec<GoalRunRecord>> {
        let lim = limit.clamp(1, 200) as i64;
        let sql = format!(
            "SELECT {RUN_COLS} FROM goal_runs WHERE goal_id = ?1
             ORDER BY started_at_ms DESC LIMIT ?2"
        );
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![goal_id, lim], row_to_goal_run)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn delete_goal(&self, goal_id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let _ = conn.execute("DELETE FROM goal_runs WHERE goal_id = ?1", params![goal_id]);
        Ok(conn.execute("DELETE FROM goals WHERE id = ?1", params![goal_id])? > 0)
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

    #[test]
    fn timezone_cron_handles_pst_pdt_spring_forward_and_fall_back() {
        assert!(validate_timezone("America/Los_Angeles").is_ok());
        assert!(validate_timezone("Mars/Olympus_Mons").is_err());

        // Winter PST (UTC-8): 10:20 LA = 18:20 UTC
        let winter_ts = Utc
            .with_ymd_and_hms(2026, 12, 31, 18, 20, 10)
            .unwrap()
            .timestamp_millis();
        assert!(cron_is_due_in_tz(
            "20 10 * * *",
            Some("America/Los_Angeles"),
            None,
            winter_ts
        ));

        // Summer PDT (UTC-7): 10:20 LA = 17:20 UTC
        let summer_ts = Utc
            .with_ymd_and_hms(2027, 7, 15, 17, 20, 5)
            .unwrap()
            .timestamp_millis();
        assert!(cron_is_due_in_tz(
            "20 10 * * *",
            Some("America/Los_Angeles"),
            None,
            summer_ts
        ));
        assert!(!cron_is_due_in_tz(
            "20 10 * * *",
            Some("America/Los_Angeles"),
            None,
            summer_ts + 3_600_000
        ));

        // Spring forward 2027-03-14 in LA: 01:59 PST -> 03:00 PDT (10:00 UTC).
        // A 02:30 job must fire once at 03:00 PDT instead of vanishing.
        let spring_0300_utc = Utc
            .with_ymd_and_hms(2027, 3, 14, 10, 0, 5)
            .unwrap()
            .timestamp_millis();
        assert!(cron_is_due_in_tz(
            "30 2 * * *",
            Some("America/Los_Angeles"),
            None,
            spring_0300_utc
        ));

        // Fall back 2027-11-07 in LA: 01:30 PDT = 08:30 UTC; 01:30 PST = 09:30 UTC.
        let first_0130 = Utc
            .with_ymd_and_hms(2027, 11, 7, 8, 30, 5)
            .unwrap()
            .timestamp_millis();
        let second_0130 = Utc
            .with_ymd_and_hms(2027, 11, 7, 9, 30, 5)
            .unwrap()
            .timestamp_millis();
        assert!(cron_is_due_in_tz(
            "30 1 * * *",
            Some("America/Los_Angeles"),
            None,
            first_0130
        ));
        assert!(!cron_is_due_in_tz(
            "30 1 * * *",
            Some("America/Los_Angeles"),
            Some(first_0130),
            second_0130
        ));
    }
}
