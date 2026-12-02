//! Weekday translation at user-input and presentation boundaries.
//!
//! Stored expressions and the scheduler retain cron 0.15's Sunday=1 numbering.
//! New user input uses Sunday=0/7 and is stored with names instead of numbers.

use std::str::FromStr;

use cron::TimeUnitSpec;
use eyre::{Result, WrapErr, ensure};

const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

fn weekday(point: &str) -> Result<usize> {
    let value = match point.to_ascii_lowercase().as_str() {
        "sun" | "sunday" => 0,
        "mon" | "monday" => 1,
        "tue" | "tues" | "tuesday" => 2,
        "wed" | "wednesday" => 3,
        "thu" | "thurs" | "thursday" => 4,
        "fri" | "friday" => 5,
        "sat" | "saturday" => 6,
        _ => {
            ensure!(
                !point.is_empty() && point.bytes().all(|b| b.is_ascii_digit()),
                "weekday must be 0-7 or SUN-SAT"
            );
            point.parse::<usize>().wrap_err("invalid weekday number")?
        }
    };
    ensure!(value <= 7, "weekday must be 0-7 or SUN-SAT");
    Ok(value)
}

fn named_days(selected: &[bool; 7]) -> String {
    if selected.iter().all(|selected| *selected) {
        return "*".into();
    }
    DAYS.iter()
        .zip(selected)
        .filter_map(|(name, selected)| selected.then_some(*name))
        .collect::<Vec<_>>()
        .join(",")
}

// Whitespace around list/range/step operators belongs to the same field.
// Keep that text intact so the cron parser still validates non-weekday syntax.
fn cron_fields(expr: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let (mut start, mut end) = (0, 0);
    let mut previous = None;
    for (index, ch) in expr.char_indices() {
        if ch.is_whitespace() {
            continue;
        }
        if previous.is_none() {
            start = index;
        } else if end < index
            && !matches!(previous, Some(',' | '-' | '/'))
            && !matches!(ch, ',' | '-' | '/')
        {
            fields.push(&expr[start..end]);
            start = index;
        }
        previous = Some(ch);
        end = index + ch.len_utf8();
    }
    if previous.is_some() {
        fields.push(&expr[start..end]);
    }
    fields
}

/// Translate a user expression's weekday field to names. Ranges and steps are
/// expanded in the 0..=7 input domain BEFORE the two Sunday aliases are merged.
/// Other fields keep the existing cron-crate grammar and calendar semantics.
pub fn standard_cron_expression(expr: &str) -> Result<String> {
    let mut fields = cron_fields(expr);
    if fields.len() == 1 && expr.trim().starts_with('@') {
        cron::Schedule::from_str(expr).wrap_err("invalid cron expression")?;
        return Ok(expr.to_owned());
    }
    ensure!(
        matches!(fields.len(), 6 | 7),
        "cron expression needs seconds, minutes, hours, day, month, weekday (and optional year)"
    );
    let mut selected = [false; 7];
    let weekday_field: String = fields[5].chars().filter(|ch| !ch.is_whitespace()).collect();
    for term in weekday_field.split(',') {
        let (base, step) = match term.split_once('/') {
            Some((base, step)) => {
                ensure!(
                    !step.is_empty() && step.bytes().all(|b| b.is_ascii_digit()),
                    "weekday step must be a positive integer"
                );
                let step = step.parse::<usize>().wrap_err("invalid weekday step")?;
                ensure!(step > 0, "weekday step must be positive");
                (base, Some(step))
            }
            None => (term, None),
        };
        let (start, end) = if matches!(base, "*" | "?") {
            (0, 7)
        } else if let Some((start, end)) = base.split_once('-') {
            (weekday(start)?, weekday(end)?)
        } else {
            let start = weekday(base)?;
            (start, if step.is_some() { 7 } else { start })
        };
        ensure!(start <= end, "weekday range must be ascending");
        for day in (start..=end).step_by(step.unwrap_or(1)) {
            selected[day % 7] = true;
        }
    }
    let names = named_days(&selected);
    fields[5] = &names;
    let normalized = fields.join(" ");
    cron::Schedule::from_str(&normalized).wrap_err("invalid cron expression")?;
    Ok(normalized)
}

fn legacy_named_expression(expr: &str) -> Result<String> {
    let schedule = cron::Schedule::from_str(expr).wrap_err("invalid stored cron expression")?;
    if expr.trim().starts_with('@') {
        return Ok(expr.to_owned());
    }
    // The storage parser permits whitespace inside lists, ranges and steps.
    // Rebuild from parsed fields instead of mistaking those spaces for columns.
    fn field(spec: &impl TimeUnitSpec) -> String {
        if spec.is_all() {
            "*".into()
        } else {
            spec.iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(",")
        }
    }
    let mut selected = [false; 7];
    for day in schedule.days_of_week().iter() {
        selected[(day - 1) as usize] = true;
    }
    let mut fields = vec![
        field(schedule.seconds()),
        field(schedule.minutes()),
        field(schedule.hours()),
        field(schedule.days_of_month()),
        field(schedule.months()),
        named_days(&selected),
    ];
    // Unrestricted years need no seventh field; explicit year restrictions
    // must survive display/copy without creating a year from a list item.
    if !schedule.years().is_all() {
        fields.push(field(schedule.years()));
    }
    Ok(fields.join(" "))
}

/// Render the historical storage grammar without ambiguous weekday numbers.
/// Invalid stored input is visibly labelled; rendering never rewrites the job.
pub fn display_cron_expression(expr: &str) -> String {
    match legacy_named_expression(expr) {
        Ok(expr) => expr,
        Err(error) => {
            tracing::warn!(%error, "cannot render stored cron expression");
            format!("invalid cron expression: {expr}")
        }
    }
}
