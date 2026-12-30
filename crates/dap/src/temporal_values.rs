//! Passive canonical summaries for exact bootstrap JDK temporal values.

use std::fmt::Write;

use crate::jdwp::{Value, Vm};

const INSTANT: &str = "Ljava/time/Instant;";
const DURATION: &str = "Ljava/time/Duration;";
const PERIOD: &str = "Ljava/time/Period;";

pub(crate) fn supports(signature: &str) -> bool {
    matches!(signature, INSTANT | DURATION | PERIOD)
}

/// Only recognized exact bootstrap layouts; never run target methods.
pub(crate) fn summary(vm: &Vm, id: u64, class: u64, signature: &str) -> Option<String> {
    if !supports(signature) || vm.class_loader(class).ok()? != 0 {
        return None;
    }
    match signature {
        INSTANT | DURATION => {
            let values = fields(vm, id, class, &[("seconds", "J"), ("nanos", "I")])?;
            let [Value::Long(seconds), Value::Int(nanos)] = values.as_slice() else {
                return None;
            };
            if signature == INSTANT {
                format_instant(*seconds, *nanos)
            } else {
                format_duration(*seconds, *nanos)
            }
        }
        PERIOD => {
            let values = fields(
                vm,
                id,
                class,
                &[("years", "I"), ("months", "I"), ("days", "I")],
            )?;
            let [Value::Int(years), Value::Int(months), Value::Int(days)] = values.as_slice()
            else {
                return None;
            };
            Some(format_period(*years, *months, *days))
        }
        _ => None,
    }
}

fn fields(vm: &Vm, id: u64, class: u64, names: &[(&str, &str)]) -> Option<Vec<Value>> {
    let fields = vm.fields(class).ok()?;
    let ids: Vec<u64> = names
        .iter()
        .map(|&(name, signature)| {
            fields
                .iter()
                .find(|f| f.name == name && f.signature == signature && !f.is_static())
                .map(|f| f.id)
        })
        .collect::<Option<_>>()?;
    vm.object_values(id, &ids).ok()
}

fn format_instant(seconds: i64, nanos: i32) -> Option<String> {
    if !(-31_557_014_167_219_200..=31_556_889_864_403_199).contains(&seconds)
        || !(0..=999_999_999).contains(&nanos)
    {
        return None;
    }
    let day = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    // Gregorian calendar spans complete 146097-day cycles every 400 years.
    // Shift the epoch to 0000-03-01 so the final month is the leap-day month,
    // then split into cycle, year, day-of-year and month. Euclidean division
    // handles pre-epoch dates, including the year zero.
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = era * 400 + yoe;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    let year_text = if year < 0 {
        format!("-{:04}", year.unsigned_abs())
    } else if year > 9999 {
        format!("+{year}")
    } else {
        format!("{year:04}")
    };
    let hour = time / 3600;
    let minute = (time % 3600) / 60;
    let second = time % 60;
    let mut text = format!("{year_text}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}");
    if nanos != 0 {
        if nanos % 1_000_000 == 0 {
            write!(text, ".{:03}", nanos / 1_000_000).ok()?;
        } else if nanos % 1000 == 0 {
            write!(text, ".{:06}", nanos / 1000).ok()?;
        } else {
            write!(text, ".{nanos:09}").ok()?;
        }
    }
    text.push('Z');
    Some(text)
}

fn format_duration(seconds: i64, nanos: i32) -> Option<String> {
    if !(0..=999_999_999).contains(&nanos) {
        return None;
    }
    let negative_fraction = seconds < 0 && nanos != 0;
    let effective = if negative_fraction {
        seconds + 1
    } else {
        seconds
    };
    let hours = effective / 3600;
    let minutes = effective % 3600 / 60;
    let secs = effective % 60;
    let mut text = "PT".to_owned();
    if hours != 0 {
        write!(text, "{hours}H").ok()?;
    }
    if minutes != 0 {
        write!(text, "{minutes}M").ok()?;
    }
    if secs == 0 && nanos == 0 && text.len() > 2 {
        return Some(text);
    }
    if negative_fraction && secs == 0 {
        text.push_str("-0");
    } else {
        write!(text, "{secs}").ok()?;
    }
    if nanos != 0 {
        let fraction = if negative_fraction {
            1_000_000_000 - nanos
        } else {
            nanos
        };
        let digits = format!("{fraction:09}");
        text.push('.');
        text.push_str(digits.trim_end_matches('0'));
    }
    text.push('S');
    Some(text)
}

fn format_period(years: i32, months: i32, days: i32) -> String {
    let mut text = "P".to_owned();
    if years != 0 {
        let _ = write!(text, "{years}Y");
    }
    if months != 0 {
        let _ = write!(text, "{months}M");
    }
    if days != 0 || text.len() == 1 {
        let _ = write!(text, "{days}D");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_temporal_values_fall_back() {
        for (seconds, nanos) in [
            (-31_557_014_167_219_201, 0),
            (31_556_889_864_403_200, 0),
            (i64::MIN, 0),
            (i64::MAX, 0),
            (0, -1),
            (0, 1_000_000_000),
        ] {
            assert_eq!(format_instant(seconds, nanos), None);
        }
        assert_eq!(format_duration(0, -1), None);
        assert_eq!(format_duration(i64::MIN, 1_000_000_000), None);
        assert_eq!(
            format_instant(-1, 999_999_999).as_deref(),
            Some("1969-12-31T23:59:59.999999999Z")
        );
        assert_eq!(
            format_duration(-60, 500_000_000).as_deref(),
            Some("PT-59.5S")
        );
        assert_eq!(format_period(0, -12, 0), "P-12M");
    }
}
