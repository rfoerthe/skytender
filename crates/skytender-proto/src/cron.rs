//! Human-readable descriptions of cron expressions, e.g. `"0 5 * * 0"` →
//! `"Sundays at 05:00"`.
//!
//! Covers the common shapes (fixed times, hourly/minute steps, weekdays,
//! days of the month, months). Anything else yields `None`, and callers fall
//! back to showing the raw expression.

/// Describes a cron expression in plain English, or `None` if its shape
/// isn't covered.
pub fn describe(expr: &str) -> Option<String> {
    let expanded = match expr.trim().to_ascii_lowercase().as_str() {
        "@hourly" => "0 * * * *".to_string(),
        "@daily" | "@midnight" => "0 0 * * *".to_string(),
        "@weekly" => "0 0 * * 0".to_string(),
        "@monthly" => "0 0 1 * *".to_string(),
        "@yearly" | "@annually" => "0 0 1 1 *".to_string(),
        s => s.to_string(),
    };
    let mut fields: Vec<&str> = expanded.split_whitespace().collect();
    if fields.len() == 6 {
        // Leading seconds field: only whole minutes are described.
        if fields[0] != "0" {
            return None;
        }
        fields.remove(0);
    }
    let [m, h, dom, mon, dow] = fields[..] else {
        return None;
    };
    let m = Field::parse(m, 0, 59, &[])?;
    let h = Field::parse(h, 0, 23, &[])?;
    let dom = Field::parse(dom, 1, 31, &[])?;
    let mon = Field::parse(mon, 1, 12, &MONTHS)?;
    let dow = match Field::parse(dow, 0, 7, &WEEKDAYS)? {
        // 7 and 0 are both Sunday.
        Field::List(v) => {
            let mut v: Vec<u32> = v.into_iter().map(|d| d % 7).collect();
            v.sort_unstable();
            v.dedup();
            if v.len() == 7 {
                Field::Any
            } else {
                Field::List(v)
            }
        }
        f => f,
    };
    // Day-of-month and weekday restrict, month narrows — steps there are rare.
    if matches!(dom, Field::Step(_))
        || matches!(mon, Field::Step(_))
        || matches!(dow, Field::Step(_))
    {
        return None;
    }

    match time_phrase(&m, &h)? {
        Time::At(times) => {
            let day = day_phrase(&dom, &mon, &dow)?;
            Some(format!("{day} at {times}"))
        }
        Time::Repeating(every) => {
            // Sub-daily repetition: only plain or weekday-restricted days.
            match (&dom, &mon, &dow) {
                (Field::Any, Field::Any, Field::Any) => Some(every),
                (Field::Any, Field::Any, Field::List(d)) => {
                    Some(format!("{every} on {}", weekdays(d)))
                }
                _ => None,
            }
        }
    }
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const DAY_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const DAY_PLURALS: [&str; 7] = [
    "Sundays",
    "Mondays",
    "Tuesdays",
    "Wednesdays",
    "Thursdays",
    "Fridays",
    "Saturdays",
];

#[derive(Debug, PartialEq)]
enum Field {
    Any,
    /// `*/n` with n > 1.
    Step(u32),
    /// Explicit values, sorted and deduplicated.
    List(Vec<u32>),
}

impl Field {
    /// `names` maps lowercase names to values starting at `min`.
    fn parse(s: &str, min: u32, max: u32, names: &[&str]) -> Option<Field> {
        if s == "*" || s == "?" {
            return Some(Field::Any);
        }
        if let Some(n) = s.strip_prefix("*/") {
            let n: u32 = n.parse().ok()?;
            return match n {
                0 => None,
                1 => Some(Field::Any),
                n => Some(Field::Step(n)),
            };
        }
        let value = |v: &str| -> Option<u32> {
            let n = match names.iter().position(|&name| name == v) {
                Some(i) => i as u32 + min,
                None => v.parse().ok()?,
            };
            (min..=max).contains(&n).then_some(n)
        };
        let mut out = Vec::new();
        for item in s.split(',') {
            let (range, step) = match item.split_once('/') {
                Some((r, st)) => (r, st.parse::<u32>().ok().filter(|&st| st > 0)?),
                None => (item, 1),
            };
            let (a, b) = match range.split_once('-') {
                Some((a, b)) => (value(a)?, value(b)?),
                None if step == 1 => {
                    let v = value(range)?;
                    (v, v)
                }
                None => return None,
            };
            if a > b {
                return None;
            }
            out.extend((a..=b).step_by(step as usize));
        }
        out.sort_unstable();
        out.dedup();
        Some(Field::List(out))
    }
}

enum Time {
    /// Fixed clock times, e.g. "04:00" or "03:00 and 15:00".
    At(String),
    /// Repeats within a day, e.g. "every hour".
    Repeating(String),
}

fn time_phrase(m: &Field, h: &Field) -> Option<Time> {
    Some(match (m, h) {
        (Field::Any, Field::Any) => Time::Repeating("every minute".into()),
        (Field::Step(n), Field::Any) if 60 % n == 0 => {
            Time::Repeating(format!("every {n} minutes"))
        }
        (Field::List(ms), Field::Any) => Time::Repeating(match ms[..] {
            [0] => "every hour".into(),
            _ => format!(
                "every hour at {}",
                join(&ms.iter().map(|m| format!(":{m:02}")).collect::<Vec<_>>())
            ),
        }),
        (Field::List(ms), Field::Step(n)) if ms.len() == 1 && 24 % n == 0 => {
            Time::Repeating(match ms[0] {
                0 => format!("every {n} hours"),
                m => format!("every {n} hours at :{m:02}"),
            })
        }
        (Field::List(ms), Field::List(hs)) if ms.len() * hs.len() <= 4 => {
            let times: Vec<String> = hs
                .iter()
                .flat_map(|h| ms.iter().map(move |m| format!("{h:02}:{m:02}")))
                .collect();
            Time::At(join(&times))
        }
        // One minute, a consecutive block of hours: "every hour from 08:00 to 17:00".
        (Field::List(ms), Field::List(hs))
            if ms.len() == 1 && hs.windows(2).all(|w| w[1] == w[0] + 1) =>
        {
            let (first, last, m) = (hs[0], hs[hs.len() - 1], ms[0]);
            Time::Repeating(format!(
                "every hour from {first:02}:{m:02} to {last:02}:{m:02}"
            ))
        }
        _ => return None,
    })
}

/// The day part of a schedule with fixed times ("daily", "Sundays", …).
fn day_phrase(dom: &Field, mon: &Field, dow: &Field) -> Option<String> {
    Some(match (dom, mon, dow) {
        (Field::Any, Field::Any, Field::Any) => "daily".into(),
        (Field::Any, Field::Any, Field::List(d)) => capitalize(&weekdays(d)),
        (Field::Any, Field::List(ms), Field::Any) => format!("daily in {}", months(ms)),
        (Field::Any, Field::List(ms), Field::List(d)) => {
            format!("{} in {}", capitalize(&weekdays(d)), months(ms))
        }
        (Field::List(ds), Field::Any, Field::Any) => {
            format!("monthly on the {}", days_of_month(ds))
        }
        (Field::List(ds), Field::List(ms), Field::Any) => match (&ds[..], &ms[..]) {
            ([d], [mo]) => format!("yearly on {} {d}", MONTH_NAMES[*mo as usize - 1]),
            _ => format!("on the {} of {}", days_of_month(ds), months(ms)),
        },
        // Day of month *and* weekday set: cron ORs them, which reads badly.
        _ => return None,
    })
}

fn weekdays(d: &[u32]) -> String {
    match d {
        [1, 2, 3, 4, 5] => "weekdays".into(),
        [0, 6] => "weekends".into(),
        [one] => DAY_PLURALS[*one as usize].into(),
        _ => {
            // Monday first, Sunday last.
            let mut v: Vec<u32> = d.iter().map(|&x| if x == 0 { 7 } else { x }).collect();
            v.sort_unstable();
            join(&runs(&v, |x| DAY_NAMES[(x % 7) as usize].to_string()))
        }
    }
}

fn months(ms: &[u32]) -> String {
    join(&runs(ms, |m| MONTH_NAMES[m as usize - 1].to_string()))
}

fn days_of_month(ds: &[u32]) -> String {
    join(&runs(ds, ordinal))
}

/// Formats sorted values, collapsing runs of three or more into "a–b".
fn runs(v: &[u32], fmt: impl Fn(u32) -> String) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < v.len() {
        let mut j = i;
        while j + 1 < v.len() && v[j + 1] == v[j] + 1 {
            j += 1;
        }
        if j - i >= 2 {
            out.push(format!("{}–{}", fmt(v[i]), fmt(v[j])));
        } else {
            out.extend(v[i..=j].iter().map(|&x| fmt(x)));
        }
        i = j + 1;
    }
    out
}

/// "a", "a and b", "a, b and c".
fn join(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::describe;

    fn d(expr: &str) -> String {
        describe(expr).unwrap_or_else(|| panic!("no description for {expr:?}"))
    }

    #[test]
    fn fixed_times() {
        assert_eq!(d("0 4 * * *"), "daily at 04:00");
        assert_eq!(d("30 1 * * *"), "daily at 01:30");
        assert_eq!(d("0 3,15 * * *"), "daily at 03:00 and 15:00");
        assert_eq!(d("0,30 8 * * *"), "daily at 08:00 and 08:30");
        assert_eq!(d("@daily"), "daily at 00:00");
        assert_eq!(d("0 0 4 * * *"), "daily at 04:00");
    }

    #[test]
    fn weekdays() {
        assert_eq!(d("0 5 * * 0"), "Sundays at 05:00");
        assert_eq!(d("0 5 * * 7"), "Sundays at 05:00");
        assert_eq!(d("0 6 * * 3"), "Wednesdays at 06:00");
        assert_eq!(d("0 1 * * 1-5"), "Weekdays at 01:00");
        assert_eq!(d("0 1 * * MON-FRI"), "Weekdays at 01:00");
        assert_eq!(d("0 9 * * 6,0"), "Weekends at 09:00");
        assert_eq!(d("0 2 * * 1,3,5"), "Mon, Wed and Fri at 02:00");
        assert_eq!(d("0 2 * * 0-3"), "Mon–Wed and Sun at 02:00");
        assert_eq!(d("0 2 * * 0-6"), "daily at 02:00");
    }

    #[test]
    fn days_of_month_and_months() {
        assert_eq!(d("0 7 1 * *"), "monthly on the 1st at 07:00");
        assert_eq!(d("0 7 1,15 * *"), "monthly on the 1st and 15th at 07:00");
        assert_eq!(d("0 7 1-7 * *"), "monthly on the 1st–7th at 07:00");
        assert_eq!(d("0 7 22 * *"), "monthly on the 22nd at 07:00");
        assert_eq!(d("0 7 13 * *"), "monthly on the 13th at 07:00");
        assert_eq!(d("0 2 1 1 *"), "yearly on Jan 1 at 02:00");
        assert_eq!(
            d("0 2 1 1,4,7,10 *"),
            "on the 1st of Jan, Apr, Jul and Oct at 02:00"
        );
        assert_eq!(d("0 2 * 12 *"), "daily in Dec at 02:00");
        assert_eq!(d("0 2 * 12 0"), "Sundays in Dec at 02:00");
    }

    #[test]
    fn repeating() {
        assert_eq!(d("* * * * *"), "every minute");
        assert_eq!(d("*/15 * * * *"), "every 15 minutes");
        assert_eq!(d("0 * * * *"), "every hour");
        assert_eq!(d("@hourly"), "every hour");
        assert_eq!(d("30 * * * *"), "every hour at :30");
        assert_eq!(d("0,30 * * * *"), "every hour at :00 and :30");
        assert_eq!(d("0 */2 * * *"), "every 2 hours");
        assert_eq!(d("15 */6 * * *"), "every 6 hours at :15");
        assert_eq!(d("0 8-17 * * *"), "every hour from 08:00 to 17:00");
        assert_eq!(d("0 * * * 1-5"), "every hour on weekdays");
    }

    #[test]
    fn unsupported_shapes() {
        for expr in [
            "",
            "0 4 * *",
            "0 4 1 * 1",
            "*/7 * * * *",
            "0 */5 * * *",
            "0 4 L * *",
            "0 4 * * 5#2",
            "61 4 * * *",
            "0 1,3,5,7,9 * * *",
            "30 0 4 * * *",
            "*/5 8 * * *",
            "0 4 */2 * *",
        ] {
            assert_eq!(describe(expr), None, "{expr:?}");
        }
    }
}
