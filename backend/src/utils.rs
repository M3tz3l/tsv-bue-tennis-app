//! Shared utilities: work hour conversion and age eligibility.

use crate::models::{Member, WorkHour, WorkHourEntry};
use chrono::{Datelike, NaiveDate};
use tracing::{debug, warn};

/// Converts a list of WorkHour to WorkHourEntry (no filtering)
pub fn convert_work_hours_to_entries(
    work_hours: &[WorkHour],
    debug_prefix: &str,
) -> Vec<WorkHourEntry> {
    work_hours
        .iter()
        .filter_map(|wh| {
            match (&wh.date, &wh.description, wh.duration_hours) {
                (Some(date), Some(description), Some(hours)) => {
                    debug!("{} - Duration: {} hours", debug_prefix, hours);
                    let hours = (hours * 100.0).round() / 100.0; // Round to 2 decimal places
                    debug!("{} - Rounded hours: {}", debug_prefix, hours);
                    // Normalize date to YYYY-MM-DD
                    let date_norm = if let Some(idx) = date.find('T') {
                        date[..idx].to_string()
                    } else {
                        date.clone()
                    };
                    Some(WorkHourEntry {
                        id: wh.id.to_string(),
                        date: date_norm,
                        description: description.clone(),
                        duration_hours: hours,
                    })
                },
                _ => {
                    debug!("{} - Skipping entry with missing data: date={:?}, description={:?}, duration={:?}",
                        debug_prefix, wh.date, wh.description, wh.duration_hours);
                    None
                }
            }
        })
        .collect()
}

/// Calculates total hours from a list of work hour entries
pub fn calculate_total_hours(entries: &[WorkHourEntry]) -> f64 {
    entries.iter().map(|wh| wh.duration_hours).sum::<f64>()
}

/// Logs work hour entries for debugging
pub fn log_work_entries(entries: &[WorkHourEntry], prefix: &str) {
    debug!("{} work hours entries:", prefix);
    for (i, entry) in entries.iter().enumerate() {
        debug!(
            "  Entry {}: Date={}, Description={}, Hours={}",
            i + 1,
            entry.date,
            entry.description,
            entry.duration_hours
        );
    }
}

/// Teable record IDs start with `rec` and are alphanumeric. Reject anything
/// else before it is interpolated into an API path.
pub fn is_valid_record_id(id: &str) -> bool {
    id.len() > 3 && id.starts_with("rec") && id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Checks if a member is eligible for work hours based on age restrictions
/// Rules: Mandatory for members aged 16-70, starting the year after turning 16
pub fn is_member_eligible_for_work_hours(member: &Member, current_year: i32) -> bool {
    debug!(
        "Called is_member_eligible_for_work_hours for {} {} (birth_date: {:?})",
        member.first_name, member.last_name, member.birth_date
    );
    let birth_date_str = &member.birth_date;
    if birth_date_str.trim().is_empty() {
        debug!(
            member_id = %member.id,
            "Age Check: empty birth date, assuming eligible"
        );
        return true;
    }

    use chrono::DateTime;

    // Teable sends dates as local-midnight UTC timestamps, so convert to the
    // club time zone before using the calendar date.
    let birth_date = DateTime::parse_from_rfc3339(birth_date_str)
        .map(|dt| dt.with_timezone(&chrono_tz::Europe::Berlin).date_naive())
        .or_else(|_| NaiveDate::parse_from_str(birth_date_str, "%Y-%m-%d"));

    let Ok(birth_date) = birth_date else {
        warn!(
            "Age Check: Invalid birth date format for {} {}: '{}', assuming eligible",
            member.first_name, member.last_name, birth_date_str
        );
        return true;
    };

    let birth_year = birth_date.year();
    let age_in_current_year = current_year - birth_year;
    let eligible = (17..70).contains(&age_in_current_year);
    debug!(
        "Age Check: {} {} - Birth: {}, Age in {}: {}, Eligible: {}",
        member.first_name,
        member.last_name,
        birth_date_str,
        current_year,
        age_in_current_year,
        eligible
    );
    eligible
}

/// Gets work hours info including exemption reason for a member
pub fn get_member_work_hours_info(member: &Member, current_year: i32) -> (f64, Option<String>) {
    debug!(
        "Called get_member_work_hours_info for {} {} (birth_date: {:?}, join_date: {:?})",
        member.first_name, member.last_name, member.birth_date, member.join_date
    );

    // Check age eligibility first
    if !is_member_eligible_for_work_hours(member, current_year) {
        debug!(
            "Member {} {} is exempt due to age",
            member.first_name, member.last_name
        );
        return (0.0, Some("Altersbefreiung".to_string()));
    }

    // Check if joined after July 1st (half year)
    if let Some(join_date_str) = &member.join_date {
        debug!("Processing join date: {}", join_date_str);
        if let Ok(join_date) =
            chrono::NaiveDate::parse_from_str(join_date_str, "%Y-%m-%d").or_else(|_| {
                chrono::NaiveDateTime::parse_from_str(join_date_str, "%Y-%m-%dT%H:%M:%S%.fZ")
                    .map(|dt| dt.date())
            })
        {
            let july_first = chrono::NaiveDate::from_ymd_opt(current_year, 7, 1)
                .expect("July 1st should always be a valid date");
            debug!(
                "Join date: {}, July 1st {}: {}",
                join_date, current_year, july_first
            );
            if join_date >= july_first {
                debug!(
                    "Member {} {} is exempt due to late entry",
                    member.first_name, member.last_name
                );
                return (0.0, Some("Eintritt nach Halbjahr".to_string()));
            }
        } else {
            debug!("Failed to parse join date: {}", join_date_str);
        }
    } else {
        debug!(
            "No join date found for member {} {}",
            member.first_name, member.last_name
        );
    }

    // Member is eligible and joined before July 1st
    debug!(
        "Member {} {} has 8 hours required",
        member.first_name, member.last_name
    );
    (8.0, None)
}
