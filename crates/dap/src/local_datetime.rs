//! Passive local-date/time summaries for recognized bootstrap JDK layouts.

use std::fmt::Write;

use crate::jdwp::{Value, Vm};

const DATE: &str = "Ljava/time/LocalDate;";
const TIME: &str = "Ljava/time/LocalTime;";
const DATE_TIME: &str = "Ljava/time/LocalDateTime;";

pub(crate) fn supports(signature: &str) -> bool {
    matches!(signature, DATE | TIME | DATE_TIME)
}

/// Exact bootstrap types only. Missing fields, failed reads or invalid values
/// leave the ordinary expandable object label instead of guessing.
pub(crate) fn summary(vm: &Vm, id: u64, class: u64, signature: &str) -> Option<String> {
    if !supports(signature) || vm.class_loader(class).ok()? != 0 {
        return None;
    }
    match signature {
        DATE => read_date(vm, id, class),
        TIME => read_time(vm, id, class),
        DATE_TIME => {
            let values = fields(vm, id, class, &[("date", DATE), ("time", TIME)])?;
            let [date, time] = values.as_slice() else {
                return None;
            };
            let (date_id, date_class) = known_child(vm, date, DATE)?;
            let (time_id, time_class) = known_child(vm, time, TIME)?;
            Some(format!(
                "{}T{}",
                read_date(vm, date_id, date_class)?,
                read_time(vm, time_id, time_class)?
            ))
        }
        _ => None,
    }
}

fn known_child(vm: &Vm, value: &Value, signature: &str) -> Option<(u64, u64)> {
    let id = value.object_id()?;
    let class = vm.object_type(id).ok()?;
    if vm.class_signature(class).ok()? != signature || vm.class_loader(class).ok()? != 0 {
        return None;
    }
    Some((id, class))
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

fn read_date(vm: &Vm, id: u64, class: u64) -> Option<String> {
    let values = fields(
        vm,
        id,
        class,
        &[("year", "I"), ("month", "S"), ("day", "S")],
    )?;
    let [Value::Int(year), Value::Short(month), Value::Short(day)] = values.as_slice() else {
        return None;
    };
    format_date(*year, *month, *day)
}

fn read_time(vm: &Vm, id: u64, class: u64) -> Option<String> {
    let values = fields(
        vm,
        id,
        class,
        &[
            ("hour", "B"),
            ("minute", "B"),
            ("second", "B"),
            ("nano", "I"),
        ],
    )?;
    let [Value::Byte(hour), Value::Byte(minute), Value::Byte(second), Value::Int(nano)] =
        values.as_slice()
    else {
        return None;
    };
    format_time(*hour, *minute, *second, *nano)
}

fn format_date(year: i32, month: i16, day: i16) -> Option<String> {
    if !(-999_999_999..=999_999_999).contains(&year) {
        return None;
    }
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=days).contains(&day) {
        return None;
    }
    let year_text = if year < 0 {
        format!("-{:04}", year.unsigned_abs())
    } else if year > 9999 {
        format!("+{year}")
    } else {
        format!("{year:04}")
    };
    Some(format!("{year_text}-{month:02}-{day:02}"))
}

fn format_time(hour: i8, minute: i8, second: i8, nano: i32) -> Option<String> {
    if !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
        || !(0..=999_999_999).contains(&nano)
    {
        return None;
    }
    let mut text = format!("{hour:02}:{minute:02}");
    if second != 0 || nano != 0 {
        write!(text, ":{second:02}").ok()?;
    }
    if nano != 0 {
        if nano % 1_000_000 == 0 {
            write!(text, ".{:03}", nano / 1_000_000).ok()?;
        } else if nano % 1000 == 0 {
            write!(text, ".{:06}", nano / 1000).ok()?;
        } else {
            write!(text, ".{nano:09}").ok()?;
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_local_date_time_layout_values_are_rejected() {
        for (year, month, day) in [
            (i32::MIN, 1, 1),
            (1_000_000_000, 1, 1),
            (2023, 2, 29),
            (-100, 2, 29),
            (1900, 2, 29),
            (2024, 4, 31),
            (2024, 0, 1),
            (2024, 13, 1),
            (2024, 1, 0),
            (2024, 1, 32),
        ] {
            assert_eq!(format_date(year, month, day), None);
        }
        assert_eq!(format_date(-400, 2, 29).as_deref(), Some("-0400-02-29"));
        for (hour, minute, second, nano) in [
            (24, 0, 0, 0),
            (-1, 0, 0, 0),
            (0, 60, 0, 0),
            (0, 0, 60, 0),
            (0, 0, 0, -1),
            (0, 0, 0, 1_000_000_000),
        ] {
            assert_eq!(format_time(hour, minute, second, nano), None);
        }
    }
}
