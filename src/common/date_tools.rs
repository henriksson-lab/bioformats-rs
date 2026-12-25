//! Adapter for ome-common `loci.common.DateTools`.
//!
//! Java's `DateTools` delegates to Joda-Time (`DateTimeFormat.forPattern`,
//! `Instant.parse`, `DateTimeFormatter.print`). There is no Joda-Time in Rust,
//! so this module is the single replacement for that library call: the public
//! functions mirror the `DateTools` methods (Java overloads become an explicit
//! `separator: Option<&str>` / formats-slice variant), and the private part
//! reproduces the Joda-Time parsing/printing semantics that readers rely on:
//!
//! * pattern letters `y` (incl. the `yy` two-digit-year pivot, which is
//!   `now - 30` ±50 years, lenient unless followed by a numeric field),
//!   `M`/`MM` and `MMM`/`MMMM` (English short or full names, in exact,
//!   lower or upper case), `d`, `E` (English day names; a mismatching weekday
//!   moves the date inside its ISO week, as Joda does), `a`, `H`, `h`, `k`,
//!   `K`, `m`, `s`, `S` (fraction of second), `Z` (numeric offset or `Z`),
//!   `z` (Joda's default short zone names: UT/UTC/GMT and the four US zones
//!   with their US daylight-saving rules from 1967 on) and literals (matched
//!   case-insensitively);
//! * numeric fields take one to `max(2, len)` digits (years up to nine, or
//!   `len` when the next field is numeric);
//! * fields are applied in Joda's saved-field order (largest range first), so
//!   `HH` combined with `aa` keeps the `HH` value, `hh` with `aa` adds the
//!   half-day, and a month/day-only pattern defaults the year to 2000;
//! * values are validated strictly (no Feb 30, no hour 24 for `H`) and the
//!   whole text must be consumed.
//!
//! Joda features no Bio-Formats reader uses (eras, week years, day of year,
//! zone ids) are not implemented; such patterns parse to `None`.

/// Java `DateTools.UNIX`.
pub const UNIX: i32 = 0;
/// Java `DateTools.COBOL`.
pub const COBOL: i32 = 1;
/// Java `DateTools.MICROSOFT`.
pub const MICROSOFT: i32 = 2;
/// Java `DateTools.ZVI`.
pub const ZVI: i32 = 3;
/// Java `DateTools.ALT_ZVI`.
pub const ALT_ZVI: i32 = 4;

/// Java `DateTools.UNIX_EPOCH`.
pub const UNIX_EPOCH: i64 = 0;
/// Java `DateTools.COBOL_EPOCH`.
pub const COBOL_EPOCH: i64 = 11_644_473_600_000;
/// Java `DateTools.MICROSOFT_EPOCH`.
pub const MICROSOFT_EPOCH: i64 = 2_209_143_600_000;
/// Java `DateTools.ZVI_EPOCH`.
pub const ZVI_EPOCH: i64 = 2_921_084_975_759_000;
/// Java `DateTools.ALT_ZVI_EPOCH`.
pub const ALT_ZVI_EPOCH: i64 = 2_921_084_284_761_000;

/// Java `DateTools.ISO8601_FORMAT_MS`.
pub const ISO8601_FORMAT_MS: &str = "yyyy-MM-dd'T'HH:mm:ss.SSS";
/// Java `DateTools.ISO8601_FORMAT`.
pub const ISO8601_FORMAT: &str = "yyyy-MM-dd'T'HH:mm:ss";
/// Java `DateTools.TIMESTAMP_FORMAT`.
pub const TIMESTAMP_FORMAT: &str = "yyyy-MM-dd HH:mm:ss";
/// Java `DateTools.FILENAME_FORMAT`.
pub const FILENAME_FORMAT: &str = "yyyy-MM-dd_HH-mm-ss";

/// Java `DateTools.getMillisFromTicks(long hi, long lo)`.
pub fn get_millis_from_ticks(hi: i64, lo: i64) -> i64 {
    ((hi << 32) | lo) / 10000
}

/// Java `DateTools.convertDate(long date, int format, String outputFormat)`
/// (and, with `ISO8601_FORMAT`, `convertDate(long, int)`; the
/// `correctTimeZoneForGMT == false` overload is identical).
pub fn convert_date(date: i64, format: i32, output_format: &str) -> String {
    let mut ms = date;
    match format {
        UNIX => ms -= UNIX_EPOCH,
        COBOL => ms -= COBOL_EPOCH,
        MICROSOFT => ms -= MICROSOFT_EPOCH,
        ZVI => ms -= ZVI_EPOCH,
        ALT_ZVI => ms -= ALT_ZVI_EPOCH,
        _ => {}
    }
    joda_print(output_format, ms).unwrap_or_default()
}

/// Java `DateTools.formatDate(String date, String format[, String separator])`:
/// parses `date` with `format` and returns ISO 8601 (`ISO8601_FORMAT`, or
/// `ISO8601_FORMAT_MS` when the instant has milliseconds), or `None`.
pub fn format_date(date: &str, format: &str, separator: Option<&str>) -> Option<String> {
    let instant = parse_date(date, format, separator)?;
    let formatter = if instant % 1000 != 0 {
        ISO8601_FORMAT_MS
    } else {
        ISO8601_FORMAT
    };
    joda_print(formatter, instant)
}

/// Java `DateTools.formatDate(String date, String[] formats[, String separator])`:
/// the first format that parses wins.
pub fn format_date_formats(
    date: &str,
    formats: &[&str],
    separator: Option<&str>,
) -> Option<String> {
    for format in formats {
        let result = format_date(date, format, separator);
        if result.is_some() {
            return result;
        }
    }
    None
}

/// Java `DateTools.getTime(String date, String format[, String separator])`:
/// epoch milliseconds (UTC), or -1 when the date cannot be parsed.
pub fn get_time(date: &str, format: &str, separator: Option<&str>) -> i64 {
    parse_date(date, format, separator).unwrap_or(-1)
}

/// Java `DateTools.parseDate(String date, String format, String separator)`.
fn parse_date(date: &str, format: &str, separator: Option<&str>) -> Option<i64> {
    let mut ms: i64 = 0;
    let mut index = 0usize;
    let mut found = false;
    // Java String.trim(): strips every char <= U+0020.
    let mut new_date = date.trim_matches(|c: char| c <= ' ').to_string();
    if let Some(separator) = separator {
        if let Some(i) = date.rfind(separator) {
            index = i;
            found = true;
        }
    }
    if found && index > 0 {
        new_date = date[..index].to_string();
        // Java: date.substring(index + 1), whatever the separator length.
        let start = index + date[index..].chars().next().map_or(1, char::len_utf8);
        let ms_string = &date[start..];
        let mut ms_end = 0;
        for (i, c) in ms_string.char_indices() {
            if !c.is_ascii_digit() {
                ms_end = i;
                break;
            }
        }
        if ms_end > 0 {
            if let Ok(value) = ms_string[..ms_end].parse::<i64>() {
                ms = value;
            }
            new_date.push_str(&ms_string[ms_end..]);
        } else if let Ok(value) = ms_string.parse::<i64>() {
            ms = value;
        }
    }
    // Instant.parse(newDate, formatter.withZone(UTC)); the EN_US retry is the
    // same parse here, since English is the only locale implemented.
    let instant = joda_parse(&new_date, format)?;
    instant.checked_add(ms)
}

// ---------------------------------------------------------------------------
// Joda-Time `DateTimeFormat.forPattern` parsing and printing.
// ---------------------------------------------------------------------------

const MIN_YEAR: i64 = -292_275_054;
const MAX_YEAR: i64 = 292_278_993;
const MILLIS_PER_DAY: i64 = 86_400_000;
const MILLIS_PER_HOUR: i64 = 3_600_000;

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];
const HALFDAYS: [&str; 2] = ["AM", "PM"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Field {
    Year,
    MonthOfYear,
    DayOfMonth,
    DayOfWeek,
    HalfdayOfDay,
    HourOfDay,
    ClockhourOfDay,
    HourOfHalfday,
    ClockhourOfHalfday,
    MinuteOfHour,
    SecondOfMinute,
    MillisOfSecond,
}

impl Field {
    /// `(rangeDurationField, durationField)` ranks; `None` range (year) sorts
    /// first, as in Joda's `SavedField.compareTo`.
    fn ranks(self) -> (u8, u8) {
        const YEARS: u8 = 8;
        const MONTHS: u8 = 7;
        const WEEKS: u8 = 6;
        const DAYS: u8 = 5;
        const HALFDAYS: u8 = 4;
        const HOURS: u8 = 3;
        const MINUTES: u8 = 2;
        const SECONDS: u8 = 1;
        const MILLIS: u8 = 0;
        match self {
            Field::Year => (u8::MAX, YEARS),
            Field::MonthOfYear => (YEARS, MONTHS),
            Field::DayOfMonth => (MONTHS, DAYS),
            Field::DayOfWeek => (WEEKS, DAYS),
            Field::HalfdayOfDay => (DAYS, HALFDAYS),
            Field::HourOfDay | Field::ClockhourOfDay => (DAYS, HOURS),
            Field::HourOfHalfday | Field::ClockhourOfHalfday => (HALFDAYS, HOURS),
            Field::MinuteOfHour => (HOURS, MINUTES),
            Field::SecondOfMinute => (MINUTES, SECONDS),
            Field::MillisOfSecond => (SECONDS, MILLIS),
        }
    }
}

enum Token {
    Literal(Vec<char>),
    /// `appendYear(min, maxDigits)` (signed decimal).
    Year(usize, usize),
    /// `appendTwoDigitYear(now - 30, lenientParse)`.
    TwoDigitYear(bool),
    /// `appendDecimal(field, min, max)` (unsigned decimal).
    Number(Field, usize, usize),
    /// `appendFractionOfSecond(len, len)`.
    Fraction(usize),
    /// Month / day-of-week / half-day text (`bool`: full name when printing).
    Text(Field, bool),
    /// `appendTimeZoneOffset(null, "Z", showSeparators, 2, 2)`.
    ZoneOffset(bool),
    /// `appendTimeZoneShortName` / `appendTimeZoneName`.
    ZoneName,
}

/// Joda `DateTimeFormat.parseToken`.
fn parse_token(pattern: &[char], i: &mut usize) -> Vec<char> {
    let mut buf = Vec::new();
    let length = pattern.len();
    let c = pattern[*i];
    if c.is_ascii_alphabetic() {
        buf.push(c);
        while *i + 1 < length && pattern[*i + 1] == c {
            buf.push(c);
            *i += 1;
        }
    } else {
        buf.push('\'');
        let mut in_literal = false;
        while *i < length {
            let c = pattern[*i];
            if c == '\'' {
                if *i + 1 < length && pattern[*i + 1] == '\'' {
                    *i += 1;
                    buf.push(c);
                } else {
                    in_literal = !in_literal;
                }
            } else if !in_literal && c.is_ascii_alphabetic() {
                *i -= 1;
                break;
            } else {
                buf.push(c);
            }
            *i += 1;
        }
        if *i >= length {
            *i = length - 1;
        }
    }
    buf
}

/// Joda `DateTimeFormat.isNumericToken`.
fn is_numeric_token(token: &[char]) -> bool {
    match token.first() {
        Some(
            'c' | 'C' | 'x' | 'y' | 'Y' | 'd' | 'h' | 'H' | 'm' | 's' | 'S' | 'e' | 'D' | 'F' | 'k'
            | 'K' | 'w' | 'W',
        ) => true,
        Some('M') => token.len() <= 2,
        _ => false,
    }
}

/// Joda `DateTimeFormat.parsePatternTo`, restricted to the supported letters.
fn parse_pattern(pattern: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let mut index = i;
        let token = parse_token(&chars, &mut index);
        let token_len = token.len();
        let next_is_numeric = || {
            if index + 1 < chars.len() {
                let mut peek = index + 1;
                is_numeric_token(&parse_token(&chars, &mut peek))
            } else {
                false
            }
        };
        let decimal = |field| Token::Number(field, token_len, token_len.max(2));
        tokens.push(match token[0] {
            'y' => {
                if token_len == 2 {
                    Token::TwoDigitYear(!next_is_numeric())
                } else {
                    Token::Year(token_len, if next_is_numeric() { token_len } else { 9 })
                }
            }
            'M' if token_len >= 3 => Token::Text(Field::MonthOfYear, token_len >= 4),
            'M' => decimal(Field::MonthOfYear),
            'd' => decimal(Field::DayOfMonth),
            'E' => Token::Text(Field::DayOfWeek, token_len >= 4),
            'a' => Token::Text(Field::HalfdayOfDay, false),
            'h' => decimal(Field::ClockhourOfHalfday),
            'H' => decimal(Field::HourOfDay),
            'k' => decimal(Field::ClockhourOfDay),
            'K' => decimal(Field::HourOfHalfday),
            'm' => decimal(Field::MinuteOfHour),
            's' => decimal(Field::SecondOfMinute),
            'S' => Token::Fraction(token_len),
            'z' => Token::ZoneName,
            'Z' if token_len <= 2 => Token::ZoneOffset(token_len == 2),
            '\'' => Token::Literal(token[1..].to_vec()),
            _ => return None,
        });
        i = index + 1;
    }
    Some(tokens)
}

#[derive(Clone, Copy)]
enum Zone {
    Utc,
    /// US zone with this standard offset in hours (New York -5, Chicago -6,
    /// Denver -7, Los Angeles -8).
    Us(i64),
}

/// Joda `DateTimeUtils.getDefaultTimeZoneNames()`.
const ZONE_NAMES: [(&str, Zone); 11] = [
    ("UT", Zone::Utc),
    ("UTC", Zone::Utc),
    ("GMT", Zone::Utc),
    ("EST", Zone::Us(-5)),
    ("EDT", Zone::Us(-5)),
    ("CST", Zone::Us(-6)),
    ("CDT", Zone::Us(-6)),
    ("MST", Zone::Us(-7)),
    ("MDT", Zone::Us(-7)),
    ("PST", Zone::Us(-8)),
    ("PDT", Zone::Us(-8)),
];

#[derive(Default)]
struct Bucket {
    saved: Vec<(Field, i64)>,
    offset: Option<i64>,
    zone: Option<Zone>,
}

fn text_values(field: Field) -> Vec<(String, i64)> {
    let (names, first): (&[&str], i64) = match field {
        Field::MonthOfYear => (&MONTHS, 1),
        Field::DayOfWeek => (&DAYS, 1),
        _ => (&HALFDAYS, 0),
    };
    let mut values = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let short: String = name.chars().take(3).collect();
        for text in [short, name.to_string()] {
            values.push((text.to_lowercase(), first + i as i64));
            values.push((text.to_uppercase(), first + i as i64));
            values.push((text, first + i as i64));
        }
    }
    values
}

fn digit_count(text: &[char], position: usize, amount: usize) -> usize {
    text[position.min(text.len())..]
        .iter()
        .take(amount)
        .take_while(|c| c.is_ascii_digit())
        .count()
}

fn two_digits(text: &[char], position: usize) -> i64 {
    (text[position] as i64 - '0' as i64) * 10 + (text[position + 1] as i64 - '0' as i64)
}

/// The token's Joda `DateTimeParser.parseInto`; returns the new position.
fn parse_into(
    token: &Token,
    bucket: &mut Bucket,
    text: &[char],
    mut position: usize,
) -> Option<usize> {
    let remaining = text.len() - position;
    match *token {
        Token::Literal(ref literal) => {
            // CharacterLiteral / StringLiteral: case-insensitive.
            if remaining < literal.len() {
                return None;
            }
            for (k, &c) in literal.iter().enumerate() {
                let t = text[position + k];
                if t != c
                    && t.to_uppercase().ne(c.to_uppercase())
                    && t.to_lowercase().ne(c.to_lowercase())
                {
                    return None;
                }
            }
            Some(position + literal.len())
        }
        Token::Year(_, max) | Token::Number(_, _, max) => {
            let signed = matches!(token, Token::Year(..));
            let field = match *token {
                Token::Number(field, _, _) => field,
                _ => Field::Year,
            };
            // NumberFormatter.parseInto
            let mut limit = max.min(remaining);
            let mut positive = false;
            let mut length = 0;
            while length < limit {
                let c = text[position + length];
                if length == 0 && (c == '-' || c == '+') && signed {
                    positive = c == '+';
                    if length + 1 >= limit || !text[position + length + 1].is_ascii_digit() {
                        break;
                    }
                    length += 1;
                    limit = (limit + 1).min(remaining);
                    continue;
                }
                if !c.is_ascii_digit() {
                    break;
                }
                length += 1;
            }
            if length == 0 {
                return None;
            }
            let start = if positive { position + 1 } else { position };
            let digits: String = text[start..position + length].iter().collect();
            let value: i32 = digits.parse().ok()?;
            bucket.saved.push((field, i64::from(value)));
            Some(position + length)
        }
        Token::TwoDigitYear(lenient) => {
            let mut limit = remaining;
            if !lenient {
                limit = limit.min(2);
                if limit < 2 {
                    return None;
                }
            } else {
                let mut has_sign = false;
                let mut negative = false;
                let mut length = 0;
                while length < limit {
                    let c = text[position + length];
                    if length == 0 && (c == '-' || c == '+') {
                        has_sign = true;
                        negative = c == '-';
                        if negative {
                            length += 1;
                        } else {
                            position += 1;
                            limit -= 1;
                        }
                        continue;
                    }
                    if !c.is_ascii_digit() {
                        break;
                    }
                    length += 1;
                }
                if length == 0 {
                    return None;
                }
                if has_sign || length != 2 {
                    let start = if negative { position + 1 } else { position };
                    let digits: String = text[start..position + length].iter().collect();
                    let mut value: i64 = i64::from(digits.parse::<i32>().ok()?);
                    if negative {
                        value = -value;
                    }
                    bucket.saved.push((Field::Year, value));
                    return Some(position + length);
                }
            }
            if !text[position].is_ascii_digit() || !text[position + 1].is_ascii_digit() {
                return None;
            }
            let mut year = two_digits(text, position);
            let pivot = current_year() - 30;
            let low = pivot - 50;
            let t = if low >= 0 {
                low % 100
            } else {
                99 + ((low + 1) % 100)
            };
            year += low + if year < t { 100 } else { 0 } - t;
            bucket.saved.push((Field::Year, year));
            Some(position + 2)
        }
        Token::Fraction(max) => {
            let limit = max.min(remaining);
            let mut value: i64 = 0;
            let mut n: i64 = 1000 * 10;
            let mut length = 0;
            while length < limit {
                let c = text[position + length];
                if !c.is_ascii_digit() {
                    break;
                }
                length += 1;
                let nn = n / 10;
                value += (c as i64 - '0' as i64) * nn;
                n = nn;
            }
            value /= 10;
            if length == 0 {
                return None;
            }
            bucket.saved.push((Field::MillisOfSecond, value));
            Some(position + length)
        }
        Token::Text(field, _) => {
            // TextField.parseInto: longest match among short/full names in
            // exact, lower and upper case.
            let values = text_values(field);
            let max_length = values
                .iter()
                .map(|(t, _)| t.chars().count())
                .max()
                .unwrap_or(0);
            let limit = text.len().min(position + max_length);
            for end in (position + 1..=limit).rev() {
                let candidate: String = text[position..end].iter().collect();
                if let Some((_, value)) = values.iter().find(|(t, _)| *t == candidate) {
                    bucket.saved.push((field, *value));
                    return Some(end);
                }
            }
            None
        }
        Token::ZoneName => {
            let mut matched: Option<(&str, Zone)> = None;
            for (name, zone) in ZONE_NAMES {
                let n: Vec<char> = name.chars().collect();
                if text[position..].starts_with(&n)
                    && matched.is_none_or(|(m, _)| name.len() > m.len())
                {
                    matched = Some((name, zone));
                }
            }
            let (name, zone) = matched?;
            bucket.zone = Some(zone);
            Some(position + name.len())
        }
        Token::ZoneOffset(_) => {
            // TimeZoneOffset.parseInto with zeroOffsetParseText "Z".
            if remaining >= 1 && text[position].eq_ignore_ascii_case(&'Z') {
                bucket.offset = Some(0);
                return Some(position + 1);
            }
            let mut limit = remaining;
            if limit <= 1 {
                return None;
            }
            let negative = match text[position] {
                '-' => true,
                '+' => false,
                _ => return None,
            };
            limit -= 1;
            position += 1;
            if digit_count(text, position, 2) < 2 {
                return None;
            }
            let hours = two_digits(text, position);
            if hours > 23 {
                return None;
            }
            let mut offset = hours * MILLIS_PER_HOUR;
            limit -= 2;
            position += 2;
            'parse: {
                if limit == 0 {
                    break 'parse;
                }
                let expect_separators;
                let c = text[position];
                if c == ':' {
                    expect_separators = true;
                    limit -= 1;
                    position += 1;
                } else if c.is_ascii_digit() {
                    expect_separators = false;
                } else {
                    break 'parse;
                }
                let count = digit_count(text, position, 2);
                if count == 0 && !expect_separators {
                    break 'parse;
                } else if count < 2 {
                    return None;
                }
                let minutes = two_digits(text, position);
                if minutes > 59 {
                    return None;
                }
                offset += minutes * 60_000;
                limit -= 2;
                position += 2;
                if limit == 0 {
                    break 'parse;
                }
                if expect_separators {
                    if text[position] != ':' {
                        break 'parse;
                    }
                    limit -= 1;
                    position += 1;
                }
                let count = digit_count(text, position, 2);
                if count == 0 && !expect_separators {
                    break 'parse;
                } else if count < 2 {
                    return None;
                }
                let seconds = two_digits(text, position);
                if seconds > 59 {
                    return None;
                }
                offset += seconds * 1000;
                limit -= 2;
                position += 2;
                if limit == 0 {
                    break 'parse;
                }
                if expect_separators {
                    if text[position] != '.' && text[position] != ',' {
                        break 'parse;
                    }
                    position += 1;
                }
                let count = digit_count(text, position, 3);
                if count == 0 && !expect_separators {
                    break 'parse;
                } else if count < 1 {
                    return None;
                }
                for k in 0..count {
                    offset += (text[position] as i64 - '0' as i64) * [100, 10, 1][k];
                    position += 1;
                }
            }
            bucket.offset = Some(if negative { -offset } else { offset });
            Some(position)
        }
    }
}

/// `Instant.parse(text, DateTimeFormat.forPattern(pattern).withZone(UTC))`
/// as epoch milliseconds.
fn joda_parse(text: &str, pattern: &str) -> Option<i64> {
    let tokens = parse_pattern(pattern)?;
    let text: Vec<char> = text.chars().collect();
    let mut bucket = Bucket::default();
    let mut position = 0;
    for token in &tokens {
        position = parse_into(token, &mut bucket, &text, position)?;
    }
    if position != text.len() {
        return None;
    }
    compute_millis(&mut bucket)
}

/// Joda `DateTimeParserBucket.computeMillis(true, text)`.
fn compute_millis(bucket: &mut Bucket) -> Option<i64> {
    let mut saved = bucket.saved.clone();
    // Stable sort, largest range (then duration) first.
    saved.sort_by_key(|field| std::cmp::Reverse(field.0.ranks()));
    if let Some(first) = saved.first() {
        // "alter base year for parsing if first field is month or day"
        let duration = first.0.ranks().1;
        if (5..=7).contains(&duration) {
            saved.insert(0, (Field::Year, 2000));
        }
    }
    let mut millis: i64 = 0;
    for &(field, value) in &saved {
        millis = round_floor(field, set_field(field, millis, value)?);
    }
    let count = saved.len();
    for (i, &(field, value)) in saved.iter().enumerate() {
        millis = set_field(field, millis, value)?;
        if i == count - 1 {
            millis = round_floor(field, millis);
        }
    }
    if let Some(offset) = bucket.offset {
        millis -= offset;
    } else if let Some(Zone::Us(standard)) = bucket.zone {
        millis -= us_offset_from_local(standard, millis)?;
    }
    Some(millis)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

fn current_year() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    civil_from_days(secs.div_euclid(86_400)).0
}

/// `DateTimeField.set(instant, value)` for the ISO chronology in UTC, with
/// Joda's strict value bounds.
fn set_field(field: Field, millis: i64, value: i64) -> Option<i64> {
    let days = millis.div_euclid(MILLIS_PER_DAY);
    let ms_of_day = millis.rem_euclid(MILLIS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = ms_of_day / MILLIS_PER_HOUR;
    let check = |min: i64, max: i64| (min..=max).contains(&value).then_some(());
    let with_date = |y: i64, m: i64, d: i64| days_from_civil(y, m, d) * MILLIS_PER_DAY + ms_of_day;
    let with_hour = |h: i64| millis + (h - hour) * MILLIS_PER_HOUR;
    Some(match field {
        Field::Year => {
            check(MIN_YEAR, MAX_YEAR)?;
            with_date(value, month, day.min(days_in_month(value, month)))
        }
        Field::MonthOfYear => {
            check(1, 12)?;
            with_date(year, value, day.min(days_in_month(year, value)))
        }
        Field::DayOfMonth => {
            check(1, days_in_month(year, month))?;
            with_date(year, month, value)
        }
        Field::DayOfWeek => {
            check(1, 7)?;
            let current = (days + 3).rem_euclid(7) + 1;
            millis + (value - current) * MILLIS_PER_DAY
        }
        Field::HalfdayOfDay => {
            check(0, 1)?;
            with_hour(value * 12 + hour % 12)
        }
        Field::HourOfDay => {
            check(0, 23)?;
            with_hour(value)
        }
        Field::ClockhourOfDay => {
            check(1, 24)?;
            with_hour(value % 24)
        }
        Field::HourOfHalfday => {
            check(0, 11)?;
            with_hour(hour / 12 * 12 + value)
        }
        Field::ClockhourOfHalfday => {
            check(1, 12)?;
            with_hour(hour / 12 * 12 + value % 12)
        }
        Field::MinuteOfHour => {
            check(0, 59)?;
            millis + (value - ms_of_day / 60_000 % 60) * 60_000
        }
        Field::SecondOfMinute => {
            check(0, 59)?;
            millis + (value - ms_of_day / 1000 % 60) * 1000
        }
        Field::MillisOfSecond => {
            check(0, 999)?;
            millis + value - ms_of_day % 1000
        }
    })
}

/// `DateTimeField.roundFloor(instant)`.
fn round_floor(field: Field, millis: i64) -> i64 {
    let floor = |unit: i64| millis.div_euclid(unit) * unit;
    match field {
        Field::Year => {
            let (year, _, _) = civil_from_days(millis.div_euclid(MILLIS_PER_DAY));
            days_from_civil(year, 1, 1) * MILLIS_PER_DAY
        }
        Field::MonthOfYear => {
            let (year, month, _) = civil_from_days(millis.div_euclid(MILLIS_PER_DAY));
            days_from_civil(year, month, 1) * MILLIS_PER_DAY
        }
        Field::DayOfMonth | Field::DayOfWeek => floor(MILLIS_PER_DAY),
        Field::HalfdayOfDay => floor(12 * MILLIS_PER_HOUR),
        Field::HourOfDay
        | Field::ClockhourOfDay
        | Field::HourOfHalfday
        | Field::ClockhourOfHalfday => floor(MILLIS_PER_HOUR),
        Field::MinuteOfHour => floor(60_000),
        Field::SecondOfMinute => floor(1000),
        Field::MillisOfSecond => millis,
    }
}

/// `DateTimeZone.getOffsetFromLocal` for America/New_York, Chicago, Denver
/// and Los_Angeles (US daylight-saving rules since 1967; standard time
/// before, where Joda applies the full tz history, e.g. local mean time
/// before 1883). Local times in the spring-forward gap are invalid, as Joda's
/// `IllegalInstantException`; the autumn overlap resolves to daylight time.
fn us_offset_from_local(standard_hours: i64, local: i64) -> Option<i64> {
    let standard = standard_hours * MILLIS_PER_HOUR;
    let (year, _, _) = civil_from_days(local.div_euclid(MILLIS_PER_DAY));
    let nth_sunday = |month: i64, n: i64| {
        let first = days_from_civil(year, month, 1);
        // (days + 3) mod 7 is 0 for Monday .. 6 for Sunday.
        let to_sunday = (6 - (first + 3).rem_euclid(7)).rem_euclid(7);
        first + to_sunday + (n - 1) * 7
    };
    let last_sunday = |month: i64| {
        let last = days_from_civil(year, month, days_in_month(year, month));
        last - (last + 4).rem_euclid(7)
    };
    let (start, end) = match year {
        2007.. => (nth_sunday(3, 2), nth_sunday(11, 1)),
        1987..=2006 => (nth_sunday(4, 1), last_sunday(10)),
        1976..=1986 | 1967..=1973 => (last_sunday(4), last_sunday(10)),
        1974 => (days_from_civil(1974, 1, 6), last_sunday(10)),
        1975 => (days_from_civil(1975, 2, 23), last_sunday(10)),
        _ => return Some(standard),
    };
    let start = start * MILLIS_PER_DAY + 2 * MILLIS_PER_HOUR;
    let end = end * MILLIS_PER_DAY + MILLIS_PER_HOUR;
    if (start..start + MILLIS_PER_HOUR).contains(&local) {
        None
    } else if (start + MILLIS_PER_HOUR..end + MILLIS_PER_HOUR).contains(&local) {
        Some(standard + MILLIS_PER_HOUR)
    } else {
        Some(standard)
    }
}

/// `DateTimeFormat.forPattern(pattern).print(new DateTime(millis, UTC))`.
fn joda_print(pattern: &str, millis: i64) -> Option<String> {
    let tokens = parse_pattern(pattern)?;
    let days = millis.div_euclid(MILLIS_PER_DAY);
    let ms_of_day = millis.rem_euclid(MILLIS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = ms_of_day / MILLIS_PER_HOUR;
    let pad = |value: i64, width: usize| {
        if value < 0 {
            format!("-{:0width$}", -value)
        } else {
            format!("{value:0width$}")
        }
    };
    let mut out = String::new();
    for token in &tokens {
        match *token {
            Token::Literal(ref literal) => out.extend(literal.iter()),
            Token::Year(min, _) => out.push_str(&pad(year, min)),
            Token::TwoDigitYear(_) => out.push_str(&pad(year.abs() % 100, 2)),
            Token::Number(field, min, _) => {
                let value = match field {
                    Field::MonthOfYear => month,
                    Field::DayOfMonth => day,
                    Field::HourOfDay => hour,
                    Field::ClockhourOfDay => {
                        if hour == 0 {
                            24
                        } else {
                            hour
                        }
                    }
                    Field::HourOfHalfday => hour % 12,
                    Field::ClockhourOfHalfday => {
                        if hour % 12 == 0 {
                            12
                        } else {
                            hour % 12
                        }
                    }
                    Field::MinuteOfHour => ms_of_day / 60_000 % 60,
                    _ => ms_of_day / 1000 % 60,
                };
                out.push_str(&pad(value, min));
            }
            Token::Fraction(digits) => {
                let mut value = ms_of_day % 1000;
                let mut width = 3;
                while width < digits {
                    value *= 10;
                    width += 1;
                }
                while width > digits {
                    value /= 10;
                    width -= 1;
                }
                out.push_str(&pad(value, digits));
            }
            Token::Text(field, full) => {
                let name = match field {
                    Field::MonthOfYear => MONTHS[(month - 1) as usize],
                    Field::DayOfWeek => DAYS[(days + 3).rem_euclid(7) as usize],
                    _ => HALFDAYS[(hour / 12) as usize],
                };
                if full || field == Field::HalfdayOfDay {
                    out.push_str(name);
                } else {
                    out.extend(name.chars().take(3));
                }
            }
            Token::ZoneOffset(separators) => {
                out.push_str(if separators { "+00:00" } else { "+0000" })
            }
            Token::ZoneName => out.push_str("UTC"),
        }
    }
    Some(out)
}

/// Adapter for Java `new ome.xml.model.primitives.Timestamp(String)`:
/// `Instant.parse(value, ISODateTimeFormat.dateTimeParser().withZone(UTC))`,
/// printed by `toString` in UTC as `yyyy-MM-dd'T'HH:mm:ss`, with `.SSS` only
/// when the milliseconds are non-zero. Java throws on an unparseable value
/// (`Timestamp.valueOf` returns null); `None` here.
pub fn java_timestamp(value: &str) -> Option<String> {
    let ms = java_timestamp_millis(value)?;
    // Joda DateTimeFormat "yyyy-MM-dd'T'HH:mm:ss[.SSS]" in UTC (proleptic
    // ISO chronology; "yyyy" pads to four digits after a minus sign).
    let days = ms.div_euclid(86_400_000);
    let millis_of_day = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let year = if year < 0 {
        format!("-{:04}", -year)
    } else {
        format!("{year:04}")
    };
    let mut out = format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        millis_of_day / 3_600_000,
        millis_of_day / 60_000 % 60,
        millis_of_day / 1000 % 60
    );
    if ms % 1000 != 0 {
        out.push_str(&format!(".{:03}", millis_of_day % 1000));
    }
    Some(out)
}

/// Java `new Timestamp(value).asInstant().getMillis()`: Joda
/// `ISODateTimeFormat.dateTimeParser()` in UTC, which accepts
///
/// ```text
/// datetime          = time | date-opt-time
/// time              = 'T' time-element [offset]
/// date-opt-time     = date-element ['T' [time-element] [offset]]
/// date-element      = std-date-element | ord-date-element | week-date-element
/// std-date-element  = yyyy ['-' MM ['-' dd]]
/// ord-date-element  = yyyy ['-' DDD]
/// week-date-element = xxxx '-W' ww ['-' e]
/// time-element      = HH [minute-element] | [fraction]
/// minute-element    = ':' mm [second-element] | [fraction]
/// second-element    = ':' ss [fraction]
/// fraction          = ('.' | ',') digit+            (at most 9 digits)
/// offset            = 'Z' | (('+' | '-') HH [':' mm [':' ss [('.' | ',') SSS]]])
/// ```
///
/// Literals match case-insensitively, years are signed with up to 9 digits,
/// the other numeric fields take up to their width in digits, the longest
/// date-element alternative wins (the first on a tie), and every field is
/// range-checked against the proleptic ISO calendar.
pub fn java_timestamp_millis(value: &str) -> Option<i64> {
    let b = value.as_bytes();
    // DateTimeFormatterBuilder number parsers: 1..=max digits, unsigned.
    let number = |pos: usize, max: usize| -> Option<(i64, usize)> {
        let n = b[pos.min(b.len())..]
            .iter()
            .take(max)
            .take_while(|c| c.is_ascii_digit())
            .count();
        if n == 0 {
            return None;
        }
        let v = value[pos..pos + n].parse().ok()?;
        Some((v, pos + n))
    };
    let literal = |pos: usize, c: u8| b.get(pos).is_some_and(|x| x.eq_ignore_ascii_case(&c));
    let is_leap = |y: i64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days_from_civil = |y: i64, m: i64, d: i64| -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let mp = (m + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    };
    let days_in_month = |y: i64, m: i64| match m {
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        _ => 31,
    };
    // appendYear(4, 9) / appendWeekyear(4, 9): signed.
    let year = |pos: usize| -> Option<(i64, usize)> {
        let (sign, start) = match b.get(pos) {
            Some(b'-') => (-1, pos + 1),
            Some(b'+') => (1, pos + 1),
            _ => (1, pos),
        };
        number(start, 9).map(|(v, p)| (sign * v, p))
    };
    // fraction: up to 9 digits, worth `unit` milliseconds, truncated.
    let fraction = |pos: usize, unit: i64| -> Option<(i64, usize)> {
        if !(literal(pos, b'.') || literal(pos, b',')) {
            return None;
        }
        let (digits, end) = number(pos + 1, 9)?;
        let scale = 10i64.pow((end - pos - 1) as u32);
        Some((digits * unit / scale, end))
    };

    let mut pos;
    let mut days = 0i64;
    let mut has_t = false;
    if literal(0, b'T') {
        has_t = true;
        pos = 1;
    } else {
        let (y, after_year) = year(0)?;
        // std-date-element
        let mut std = (after_year, (1, 1));
        if literal(after_year, b'-') {
            if let Some((m, p)) = number(after_year + 1, 2) {
                std = (p, (m, 1));
                if literal(p, b'-') {
                    if let Some((d, p)) = number(p + 1, 2) {
                        std = (p, (m, d));
                    }
                }
            }
        }
        let mut best_end = std.0;
        let mut chosen = 0;
        // ord-date-element
        let ord = if literal(after_year, b'-') {
            number(after_year + 1, 3)
        } else {
            None
        };
        if let Some((_, p)) = ord {
            if p > best_end {
                best_end = p;
                chosen = 1;
            }
        }
        // week-date-element
        let mut week = None;
        if literal(after_year, b'-') && literal(after_year + 1, b'W') {
            if let Some((w, p)) = number(after_year + 2, 2) {
                week = Some((w, 1, p));
                if literal(p, b'-') {
                    if let Some((e, p)) = number(p + 1, 1) {
                        week = Some((w, e, p));
                    }
                }
            }
        }
        if let Some((_, _, p)) = week {
            if p > best_end {
                best_end = p;
                chosen = 2;
            }
        }
        days = match chosen {
            0 => {
                let (m, d) = std.1;
                if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
                    return None;
                }
                days_from_civil(y, m, d)
            }
            1 => {
                let (doy, _) = ord?;
                if doy < 1 || doy > if is_leap(y) { 366 } else { 365 } {
                    return None;
                }
                days_from_civil(y, 1, 1) + doy - 1
            }
            _ => {
                let (w, e, _) = week?;
                // ISO week 1 holds January 4th; weeks start on Monday.
                let jan4 = days_from_civil(y, 1, 4);
                let week1_monday = jan4 - (jan4 + 3).rem_euclid(7);
                let jan1_dow = (days_from_civil(y, 1, 1) + 3).rem_euclid(7) + 1;
                let weeks = if jan1_dow == 4 || (jan1_dow == 3 && is_leap(y)) {
                    53
                } else {
                    52
                };
                if w < 1 || w > weeks || !(1..=7).contains(&e) {
                    return None;
                }
                week1_monday + (w - 1) * 7 + (e - 1)
            }
        };
        pos = best_end;
        if literal(pos, b'T') {
            has_t = true;
            pos += 1;
        }
    }

    let mut millis_of_day = 0i64;
    let mut offset = 0i64;
    if has_t {
        // time-element (optional after a date)
        if let Some((h, p)) = number(pos, 2) {
            if h > 23 {
                return None;
            }
            millis_of_day = h * 3_600_000;
            pos = p;
            if literal(pos, b':') {
                let (m, p) = number(pos + 1, 2)?;
                if m > 59 {
                    return None;
                }
                millis_of_day += m * 60_000;
                pos = p;
                if literal(pos, b':') {
                    let (sec, p) = number(pos + 1, 2)?;
                    if sec > 59 {
                        return None;
                    }
                    millis_of_day += sec * 1000;
                    pos = p;
                    if let Some((f, p)) = fraction(pos, 1000) {
                        millis_of_day += f;
                        pos = p;
                    }
                } else if let Some((f, p)) = fraction(pos, 60_000) {
                    millis_of_day += f;
                    pos = p;
                }
            } else if let Some((f, p)) = fraction(pos, 3_600_000) {
                millis_of_day += f;
                pos = p;
            }
        }
        // offset: appendTimeZoneOffset("Z", true, 2, 4)
        if literal(pos, b'Z') {
            pos += 1;
        } else if let Some(sign) = match b.get(pos) {
            Some(b'+') => Some(1),
            Some(b'-') => Some(-1),
            _ => None,
        } {
            let two = |p: usize| -> Option<i64> {
                let s = value.get(p..p + 2)?;
                s.bytes()
                    .all(|c| c.is_ascii_digit())
                    .then(|| s.parse().ok())?
            };
            let h = two(pos + 1)?;
            if h > 23 {
                return None;
            }
            let mut off = h * 3_600_000;
            pos += 3;
            let separators = literal(pos, b':');
            let sep = usize::from(separators);
            let next = |p: usize| {
                if separators {
                    literal(p, b':') && two(p + 1).is_some()
                } else {
                    two(p).is_some()
                }
            };
            if next(pos) {
                let m = two(pos + sep)?;
                if m > 59 {
                    return None;
                }
                off += m * 60_000;
                pos += sep + 2;
                if next(pos) {
                    let sec = two(pos + sep)?;
                    if sec > 59 {
                        return None;
                    }
                    off += sec * 1000;
                    pos += sep + 2;
                    if literal(pos, b'.') || literal(pos, b',') {
                        if let Some((f, p)) = number(pos + 1, 3) {
                            off += f * 10i64.pow((3 - (p - pos - 1)) as u32);
                            pos = p;
                        }
                    }
                }
            }
            offset = sign * off;
        }
    }
    if pos != b.len() {
        return None;
    }
    Some(days * 86_400_000 + millis_of_day - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values from the Java oracle: ome-common `DateTools` in
    /// `bioformats_package.jar` (harness `.tmp/bs-date/O.java`), covering
    /// every pattern Bio-Formats readers pass to `DateTools`.
    #[test]
    fn format_date_and_get_time_match_java_oracle() {
        #[rustfmt::skip]
        let cases: &[(&str, Option<&str>, &str, Option<&str>, i64)] = &[
            // HH wins over the aa marker; hh + aa adds the half-day.
            ("MM/dd/yyyy HH:mm:ss aa", Some("."), "03/05/2009 02:07:33 PM", Some("2009-03-05T02:07:33"), 1236218853000),
            ("MM/dd/yyyy HH:mm:ss aa", Some("."), "03/05/2009 14:07:33 AM", Some("2009-03-05T14:07:33"), 1236262053000),
            ("MM/dd/yyyy HH:mm:ss aa", Some("."), "03/05/2009 02:07:33 pm", Some("2009-03-05T02:07:33"), 1236218853000),
            ("MM/dd/yyyy HH:mm:ss aa", Some("."), "03/05/2009 02:07:33 Pm", None, -1),
            ("MM/dd/yyyy hh:mm:ss aa", None, "03/05/2009 02:07:33 PM", Some("2009-03-05T14:07:33"), 1236262053000),
            ("MM/dd/yyyy hh:mm:ss aa", None, "03/05/2009 12:07:33 PM", Some("2009-03-05T12:07:33"), 1236254853000),
            ("MM/dd/yyyy hh:mm:ss aa", None, "03/05/2009 12:07:33 AM", Some("2009-03-05T00:07:33"), 1236211653000),
            ("MM/dd/yyyy hh:mm:ss aa", None, "03/05/2009 00:07:33 AM", None, -1),
            ("MM/dd/yyyy h:mm:ss a", None, "3/5/2009 2:07:33 PM", Some("2009-03-05T14:07:33"), 1236262053000),
            ("MM/dd/yyyy HH:mm:ss a", None, "03/05/2009 02:07:33 PM", Some("2009-03-05T02:07:33"), 1236218853000),
            ("EEE, MMM dd, yyyy HH:mm:ss a", None, "Thu, Mar 05, 2009 02:20:43 PM", Some("2009-03-05T02:20:43"), 1236219643000),
            ("HH:mm:ss aa", None, "02:20:43 PM", Some("1970-01-01T02:20:43"), 8443000),
            ("hh:mm aa", None, "12:30 PM", Some("1970-01-01T12:30:00"), 45000000),
            ("kk:mm", None, "24:30", Some("1970-01-01T00:30:00"), 1800000),
            ("KK:mm aa", None, "11:30 PM", Some("1970-01-01T23:30:00"), 84600000),
            // Two-digit years (pivot-independent values) and lenient yy.
            ("MM/dd/yy HH:mm:ss", None, "03/05/09 02:07:33", Some("2009-03-05T02:07:33"), 1236218853000),
            ("MM/dd/yy HH:mm:ss", None, "03/05/96 02:07:33", Some("1996-03-05T02:07:33"), 825991653000),
            ("MM/dd/yy HH:mm:ss", None, "03/05/2009 02:07:33", Some("2009-03-05T02:07:33"), 1236218853000),
            ("MM/dd/yy HH:mm:ss", None, "03/05/9 02:07:33", Some("0009-03-05T02:07:33"), -61877685147000),
            ("MM/dd/yy HH:mm:ss", None, "03/05/-9 02:07:33", Some("-0009-03-05T02:07:33"), -62445765147000),
            ("MM/dd/yy HH:mm:ss", None, "03/05/+09 02:07:33", Some("0009-03-05T02:07:33"), -61877685147000),
            ("MM/dd/yy HH:mm:ss", None, "03/05/009 02:07:33", Some("0009-03-05T02:07:33"), -61877685147000),
            ("HH:mm:ss dd\\MM\\yy", None, "14:20:43 05\\03\\12", Some("2012-03-05T14:20:43"), 1330957243000),
            ("mm/dd/yy HH:mm:ss aa", Some("."), "07/05/12 14:20:43 PM", Some("2012-01-05T14:20:43"), 1325773243000),
            ("mm/dd/yy", None, "07/05/12", Some("2012-01-05T00:07:00"), 1325722020000),
            // Month names.
            ("MMM dd yyyy HH:mm:ss", Some("."), "Mar 05 2009 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("MMM dd yyyy HH:mm:ss", Some("."), "mar 05 2009 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("MMM dd yyyy HH:mm:ss", Some("."), "MAR 05 2009 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("MMM dd yyyy HH:mm:ss", Some("."), "mAr 05 2009 14:20:43", None, -1),
            ("MMM dd yyyy HH:mm:ss", Some("."), "March 05 2009 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("MMM dd yyyy HH:mm:ss", Some("."), "Sept 05 2009 14:20:43", None, -1),
            ("MMM dd yyyy HH:mm:ss", Some("."), "May 05 2009 14:20:43.250", Some("2009-05-05T14:20:43.250"), 1241533243250),
            ("MMMM dd yyyy", None, "Feb 05 2009", Some("2009-02-05T00:00:00"), 1233792000000),
            ("dd-MMM-yyyy HH:mm:ss", Some("."), "05-Mar-2009 14:20:43.75", Some("2009-03-05T14:20:43.075"), 1236262843075),
            ("dd-MMM-yyyy HH:mm", None, "05-Mar-2009 14:20", Some("2009-03-05T14:20:00"), 1236262800000),
            ("dd-MMM-yyyy HH:mm:ss", None, "5-MAR-2009 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("HH:mm:ss  d-MMM-** yyyy", None, "14:20:43  5-Mar-** 2009", Some("2009-03-05T14:20:43"), 1236262843000),
            ("HH:mm:ss  d MMM yyyy", None, "14:20:43  5 Mar 2009", Some("2009-03-05T14:20:43"), 1236262843000),
            // Day names: a mismatching weekday moves the date in its week.
            ("EEE MMM dd HH:mm:ss yyyy", None, "Thu Mar 05 14:20:43 2009", Some("2009-03-05T14:20:43"), 1236262843000),
            ("EEE MMM dd HH:mm:ss yyyy", None, "Mon Mar 05 14:20:43 2009", Some("2009-03-02T14:20:43"), 1236003643000),
            ("EEE MMM dd HH:mm:ss yyyy", None, "Sun Mar 05 14:20:43 2009", Some("2009-03-08T14:20:43"), 1236522043000),
            ("EEE MMM dd HH:mm:ss yyyy", None, "Thursday Mar 05 14:20:43 2009", Some("2009-03-05T14:20:43"), 1236262843000),
            ("EEE MMM dd HH:mm:ss yyyy", None, "THU MAR 05 14:20:43 2009", Some("2009-03-05T14:20:43"), 1236262843000),
            ("E MMM d HH:mm:ss yyyy", None, "Thu Mar 5 14:20:43 2009", Some("2009-03-05T14:20:43"), 1236262843000),
            ("E MMM  d HH:mm:ss yyyy", None, "Thu Mar  5 14:20:43 2009", Some("2009-03-05T14:20:43"), 1236262843000),
            ("E MMM d HH:mm:ss yyyy", None, "Thu Mar  5 14:20:43 2009", None, -1),
            ("EEEE, MMMM dd, yyyy HH:mm:ss", None, "Thursday, March 05, 2009 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("EEE dd MMMM yyyy HH:mm:ss", None, "Thu 05 March 2009 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("ddd MMM dd HH:mm:ss yyyy", None, "Thu Mar 05 14:20:43 2009", None, -1),
            ("ddd MMM dd HH:mm:ss yyyy", None, "005 Mar 05 14:20:43 2009", Some("2009-03-05T14:20:43"), 1236262843000),
            // Zone names (US zones follow their DST rules, whatever the name).
            ("EE dd MMM yyyy HH:mm:ss z", None, "Thu 05 Mar 2009 14:20:43 GMT", Some("2009-03-05T14:20:43"), 1236262843000),
            ("EE dd MMM yyyy HH:mm:ss z", None, "Thu 05 Mar 2009 14:20:43 UT", Some("2009-03-05T14:20:43"), 1236262843000),
            ("EE dd MMM yyyy HH:mm:ss z", None, "Thu 05 Mar 2009 14:20:43 EST", Some("2009-03-05T19:20:43"), 1236280843000),
            ("EE dd MMM yyyy HH:mm:ss z", None, "Thu 05 Jul 2009 14:20:43 EST", Some("2009-07-02T18:20:43"), 1246558843000),
            ("EE dd MMM yyyy HH:mm:ss z", None, "Thu 05 Jul 2009 14:20:43 PDT", Some("2009-07-02T21:20:43"), 1246569643000),
            ("EE dd MMM yyyy HH:mm:ss z", None, "Thu 05 Mar 2009 14:20:43 CET", None, -1),
            ("EE dd MMM yyyy HH:mm:ss z", None, "Thu 05 Mar 2009 14:20:43 MDT", Some("2009-03-05T21:20:43"), 1236288043000),
            ("EEE, dd MMM yyyy HH:mm:ss z", None, "Thu, 05 Mar 2009 14:20:43 GMT", Some("2009-03-05T14:20:43"), 1236262843000),
            ("EEE MMM dd HH:mm:ss zzz yyyy", None, "Thu Mar 05 14:20:43 CET 2009", None, -1),
            ("EEE MMM dd HH:mm:ss zzz yyyy", None, "Thu Mar 05 14:20:43 PST 2009", Some("2009-03-05T22:20:43"), 1236291643000),
            ("EEE MMM dd HH:mm:ss zzz yyyy", None, "Thu Mar 05 14:20:43 GMT+01:00 2009", None, -1),
            // Offsets.
            ("yyyyMMdd HHmmSSZ", None, "20090305 142043+0100", Some("2009-03-05T13:20:00.430"), 1236259200430),
            ("yyyyMMdd HHmmSSZ", None, "20090305 1420430100", None, -1),
            ("yyyyMMdd HHmmSSZ", None, "20090305 14205+0100", Some("2009-03-05T13:20:00.500"), 1236259200500),
            ("yyyyMMdd HHmmSSZ", None, "20090305 1420-0500", None, -1),
            ("yyyy-MM-dd HH:mm:ss Z", None, "2009-03-05 14:20:43 -05:30", Some("2009-03-05T19:50:43"), 1236282643000),
            ("yyyy-MM-dd HH:mm:ss Z", None, "2009-03-05 14:20:43 Z", Some("2009-03-05T14:20:43"), 1236262843000),
            ("yyyy-MM-dd HH:mm:ss Z", None, "2009-03-05 14:20:43 +01", Some("2009-03-05T13:20:43"), 1236259243000),
            ("yyyy-MM-dd HH:mm:ss Z", None, "2009-03-05 14:20:43 +1", None, -1),
            ("yyyy-MM-dd HH:mm:ss Z", None, "2009-03-05 14:20:43 +2400", None, -1),
            ("yyyy-MM-dd HH:mm:ss Z", None, "2009-03-05 14:20:43 +0160", None, -1),
            ("yyyy-MM-dd'T'HH:mm:ss'Z'", None, "2009-03-05T14:20:43Z", Some("2009-03-05T14:20:43"), 1236262843000),
            ("yyyy-MM-dd'T'HH:mm:ss'Z'", None, "2009-03-05T14:20:43", None, -1),
            // Fractions and separators.
            ("mm/dd/yyyy HH:mm:ss.SSS", None, "03/05/2009 14:20:43.25", Some("2009-01-05T14:20:43.250"), 1231165243250),
            ("mm/dd/yyyy HH:mm:ss.SSS", None, "03/05/2009 14:20:43.2", Some("2009-01-05T14:20:43.200"), 1231165243200),
            ("mm/dd/yyyy HH:mm:ss.SSS", None, "03/05/2009 14:20:43.2500", None, -1),
            ("dd/MM/yyyy HH:mm:ss.SSS", None, "05/03/2009 14:20:43.000", Some("2009-03-05T14:20:43"), 1236262843000),
            ("yyyy-MM-dd'T'HH:mm:ss", Some("."), "2009-03-05T14:20:43.123", Some("2009-03-05T14:20:43.123"), 1236262843123),
            ("yyyy-MM-dd'T'HH:mm:ss", None, "2009-03-05T14:20:43.123", None, -1),
            ("yyyy:MM:dd,HH:mm:ss", Some(":"), "2009:03:05,14:20:43:250", Some("2009-03-05T14:20:43.250"), 1236262843250),
            ("dd.MM.yyyy HH:mm:ss", Some("."), "05.03.2009 14:20:43", None, -1),
            ("yyyy.MM.dd HH:mm:ss", Some("."), "2009.03.05 14:20:43", None, -1),
            ("yyyy.MM.dd HH:mm:ss", Some("."), "2009.03.05 14:20:43.123456", Some("2009-03-05T14:22:46.456"), 1236262966456),
            ("yyyyMMdd HH:mm:ss", Some("."), "20090305 14:20:43.5", Some("2009-03-05T14:20:43.005"), 1236262843005),
            ("dd/MM/yyyy HH:mm:ss", Some("."), "1.5", None, -1),
            // Plain numeric patterns.
            ("yyyy, m, d", None, "2009, 20, 5", Some("2009-01-05T00:20:00"), 1231114800000),
            ("dd/MM/yyyy  HH:mm:ss", None, "05/03/2009 14:20:43", None, -1),
            ("dd.MM.yyyy  HH:mm:ss", None, "05.03.2009  14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("HH:mm:ss 'on' MM/dd/yyyy", None, "14:20:43 on 03/05/2009", Some("2009-03-05T14:20:43"), 1236262843000),
            ("HH:mm:ss (MM/dd/yyyy)", None, "14:20:43 (03/05/2009)", Some("2009-03-05T14:20:43"), 1236262843000),
            ("yyyy:MM:dd", None, "2009:3:5", Some("2009-03-05T00:00:00"), 1236211200000),
            ("HH:mm", None, "14:20", Some("1970-01-01T14:20:00"), 51600000),
            ("yyyy-M-d H:m", None, "2009-3-5 4:7", Some("2009-03-05T04:07:00"), 1236226020000),
            ("yyyy/MM/dd HH:mm:ss", None, "2009/03/05 14:20:43 ", Some("2009-03-05T14:20:43"), 1236262843000),
            ("yyyyMMdd HH:mm:ss", Some("."), "2009035 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            ("yyyyMMdd HH:mm:ss", Some("."), "200935 14:20:43", None, -1),
            ("yyyyMMdd HH:mm:ss", None, "+20090305 14:20:43", Some("2009-03-05T14:20:43"), 1236262843000),
            // Month/day-only patterns default the year to 2000.
            ("MMM dd HH:mm", None, "Mar 05 14:20", Some("2000-03-05T14:20:00"), 952266000000),
            ("dd HH:mm", None, "05 14:20", Some("2000-01-05T14:20:00"), 947082000000),
            ("yyyy HH:mm", None, "2009 14:20", Some("2009-01-01T14:20:00"), 1230819600000),
            ("MM/dd/yyyy HH:mm:ss", None, "02/29/2009 14:20:43", None, -1),
            ("MM/dd/yyyy HH:mm:ss", None, "02/29/2008 14:20:43", Some("2008-02-29T14:20:43"), 1204294843000),
            ("MM/dd/yyyy HH:mm:ss", None, "00/10/2008 14:20:43", None, -1),
        ];
        for &(format, separator, input, expected, millis) in cases {
            assert_eq!(
                format_date(input, format, separator).as_deref(),
                expected,
                "formatDate({input:?}, {format:?}, {separator:?})"
            );
            assert_eq!(
                get_time(input, format, separator),
                millis,
                "getTime({input:?}, {format:?}, {separator:?})"
            );
        }
    }

    /// Joda pivots `yy` to [now - 80, now + 19] (pivot `now - 30` ± 50); the
    /// oracle (run in 2026) gave 46 -> 1946, 47 -> 1947, 45 -> 2045.
    #[test]
    fn two_digit_year_pivot_matches_joda() {
        let now = current_year();
        let low = now - 80;
        let year_for = |yy: i64| {
            let text = format!("03/05/{yy:02} 02:07:33");
            format_date(&text, "MM/dd/yy HH:mm:ss", None).unwrap()[..4]
                .parse::<i64>()
                .unwrap()
        };
        assert_eq!(year_for(low % 100), low);
        assert_eq!(year_for((low - 1).rem_euclid(100)), low + 99);
    }

    #[test]
    fn format_date_formats_uses_first_match() {
        let formats = [
            "yyyy:MM:dd HH:mm:ss",
            "dd/MM/yyyy HH:mm:ss",
            "MM/dd/yyyy hh:mm:ss aa",
        ];
        assert_eq!(
            format_date_formats("03/05/2009 02:07:33 PM", &formats, Some(".")).as_deref(),
            Some("2009-03-05T14:07:33")
        );
        let leo = ["HH:mm dd-MMM-yyyy", "HH:mm:ss dd MMM yyyy"];
        assert_eq!(
            format_date_formats("14:20:43 05 Mar 2009", &leo, None).as_deref(),
            Some("2009-03-05T14:20:43")
        );
        assert_eq!(
            format_date_formats("14:20 05-Mar-2009", &leo, None).as_deref(),
            Some("2009-03-05T14:20:00")
        );
    }

    #[test]
    fn convert_date_matches_java_oracle() {
        // Harness .tmp/bs-date/C.java.
        let t = 1236262843250;
        assert_eq!(convert_date(t, UNIX, ISO8601_FORMAT), "2009-03-05T14:20:43");
        assert_eq!(
            convert_date(t, UNIX, ISO8601_FORMAT_MS),
            "2009-03-05T14:20:43.250"
        );
        assert_eq!(
            convert_date(0, COBOL, ISO8601_FORMAT),
            "1601-01-01T00:00:00"
        );
        assert_eq!(
            convert_date(11644473600000, COBOL, ISO8601_FORMAT),
            "1970-01-01T00:00:00"
        );
        assert_eq!(
            convert_date(12219292800000, COBOL, ISO8601_FORMAT),
            "1988-03-20T00:00:00"
        );
        assert_eq!(
            convert_date(t, UNIX, "dd/MM/yyyy HH:mm:ss.SSS"),
            "05/03/2009 14:20:43.250"
        );
        assert_eq!(convert_date(t, UNIX, "yyyyMMdd"), "20090305");
        assert_eq!(convert_date(t, UNIX, "HHmmss"), "142043");
        assert_eq!(convert_date(t, UNIX, "yyyyMMddHHmmss"), "20090305142043");
        assert_eq!(
            convert_date(t, UNIX, "yyyy:MM:dd,HH:mm:ss:SSS"),
            "2009:03:05,14:20:43:250"
        );
        assert_eq!(
            convert_date(t, UNIX, "EEE MMM d hh:mm:ss aa yy EEEE MMMM"),
            "Thu Mar 5 02:20:43 PM 09 Thursday March"
        );
        assert_eq!(
            convert_date(-62445765147000, UNIX, ISO8601_FORMAT_MS),
            "-0009-03-05T02:07:33.000"
        );
        assert_eq!(
            convert_date(0, MICROSOFT, ISO8601_FORMAT),
            "1899-12-30T05:00:00"
        );
        assert_eq!(
            convert_date(0, ZVI, ISO8601_FORMAT),
            "-90596-07-03T02:44:01"
        );
        assert_eq!(get_millis_from_ticks(0, 10_000), 1);
    }

    #[test]
    fn reader_call_sites_match_java_oracle() {
        // Harness .tmp/bs-date/T.java (one row per migrated reader call shape).
        let tillvision = [
            "mm/dd/yy HH:mm:ss aa",
            "mm/dd/yy HH:mm:ss aa",
            "mm/dd/yy",
            "HH:mm:ss aa",
            "HH:mm:ss aa",
        ];
        for input in [
            "05/27/26 10:11:12 AM",
            "05/26/26 09:10:11 AM",
            "12/31/99 11:59:58 PM",
        ] {
            let mut date = Some(input.to_string());
            for format in tillvision {
                date = date.and_then(|d| format_date(&d, format, Some(".")));
            }
            assert_eq!(date, None, "{input}");
        }
        assert_eq!(
            convert_date(
                get_time("03/05/2009 02:07:33 PM", "MM/dd/yyyy hh:mm:ss aa", None),
                UNIX,
                ISO8601_FORMAT_MS
            ),
            "2009-03-05T14:07:33.000"
        );
        assert_eq!(
            format_date("2018-04-12T09:08:07Z", "yyyy-MM-dd'T'HH:mm:ss'Z'", None).as_deref(),
            Some("2018-04-12T09:08:07")
        );
        assert_eq!(
            format_date("2026-5-26 9:3", "yyyy-M-d H:m", None).as_deref(),
            Some("2026-05-26T09:03:00")
        );
        assert_eq!(format_date("2026-13-26 9:3", "yyyy-M-d H:m", None), None);
        assert_eq!(
            convert_date(1234, UNIX, ISO8601_FORMAT),
            "1970-01-01T00:00:01"
        );
        assert_eq!(
            convert_date((40000.5 * 86_400_000.0) as i64, MICROSOFT, ISO8601_FORMAT),
            "2009-07-06T17:00:00"
        );
        assert_eq!(
            convert_date(1_600_000_000_000, UNIX, ISO8601_FORMAT),
            "2020-09-13T12:26:40"
        );
        let ics = [
            "EEEE, MMMM dd, yyyy HH:mm:ss",
            "EEE dd MMMM yyyy HH:mm:ss",
            "EEE MMM dd HH:mm:ss yyyy",
            "EE dd MMM yyyy HH:mm:ss z",
            "HH:mm:ss dd\\MM\\yy",
        ];
        assert_eq!(
            format_date_formats("12:34:56 01\\02\\03", &ics, None).as_deref(),
            Some("2003-02-01T12:34:56")
        );
        assert_eq!(
            format_date_formats("Tue 05 Mar 2019 10:11:12 GMT", &ics, None).as_deref(),
            Some("2019-03-05T10:11:12")
        );
        assert_eq!(
            format_date("2020-01-02_03-04-05", FILENAME_FORMAT, None).as_deref(),
            Some("2020-01-02T03:04:05")
        );
        assert_eq!(get_time("bogus", FILENAME_FORMAT, None), -1);
        assert_eq!(
            format_date("null 12:00:00", "dd/MM/yyyy HH:mm:ss", None),
            None
        );
        assert_eq!(
            format_date("26/05/2026 12:00:00", "dd/MM/yyyy HH:mm:ss", None).as_deref(),
            Some("2026-05-26T12:00:00")
        );
        assert_eq!(
            format_date_formats(
                "26/05/2026 01:02:03 PM",
                &[
                    "dd/MM/yyyy hh:mm:ss a",
                    "MM-dd-yyyy hh:mm:ss",
                    "dd/MM/yyyy H:mm:ss"
                ],
                None
            )
            .as_deref(),
            Some("2026-05-26T13:02:03")
        );
        assert_eq!(
            convert_date((13_000_000_000.5 * 1000.0) as i64, COBOL, ISO8601_FORMAT),
            "2012-12-14T23:06:40"
        );
        let dm2 = [
            "M/d/yy h:mm:ss a",
            "d/M/yy h:mm:ss a",
            "M/d/yy H:mm:ss",
            "d/M/yy H:mm:ss",
        ];
        assert_eq!(
            format_date_formats("5/14/7 1:02:03 PM", &dm2, None).as_deref(),
            Some("0007-05-14T13:02:03")
        );
        assert_eq!(
            format_date_formats("5/14/07 1:02:03 PM", &dm2, None).as_deref(),
            Some("2007-05-14T13:02:03")
        );
    }

    /// Expected values from the Java oracle: `new ome.xml.model.primitives
    /// .Timestamp(s)` `getValue()` / `asInstant().getMillis()` in bf9.jar.
    #[test]
    fn java_timestamp_matches_ome_timestamp() {
        let cases = [
            (
                "2019-03-20T10:44:43.297+01:00",
                "2019-03-20T09:44:43.297",
                1553075083297,
            ),
            (
                "2021-02-15T14:13:42.1234567Z",
                "2021-02-15T14:13:42.123",
                1613398422123,
            ),
            ("2017-06-01T12:00:00", "2017-06-01T12:00:00", 1496318400000),
            (
                "2017-06-01T12:00:00.500",
                "2017-06-01T12:00:00.500",
                1496318400500,
            ),
            (
                "2016-08-04T13:11:52+09:00",
                "2016-08-04T04:11:52",
                1470283912000,
            ),
        ];
        for (input, value, millis) in cases {
            assert_eq!(java_timestamp(input).as_deref(), Some(value), "{input}");
            assert_eq!(java_timestamp_millis(input), Some(millis), "{input}");
        }
        // Java throws IllegalArgumentException.
        assert_eq!(java_timestamp("garbage"), None);
        assert_eq!(java_timestamp_millis("garbage"), None);

        // Joda ISODateTimeFormat.dateTimeParser grammar, expected values from
        // `Timestamp.valueOf(s)` / `asInstant().getMillis()` on bf9.jar.
        #[rustfmt::skip]
        let grammar: &[(&str, Option<(&str, i64)>)] = &[
            ("2010", Some(("2010-01-01T00:00:00", 1262304000000))),
            ("2010-01", Some(("2010-01-01T00:00:00", 1262304000000))),
            ("2010-01-01", Some(("2010-01-01T00:00:00", 1262304000000))),
            ("2010-1-1", Some(("2010-01-01T00:00:00", 1262304000000))),
            ("2010-01-01T10", Some(("2010-01-01T10:00:00", 1262340000000))),
            ("2010-01-01T10:00", Some(("2010-01-01T10:00:00", 1262340000000))),
            ("2010-01-01T10:00:00.5", Some(("2010-01-01T10:00:00.500", 1262340000500))),
            ("2010-01-01T10:00:00,25", Some(("2010-01-01T10:00:00.250", 1262340000250))),
            ("2010-01-01T10:00:00.123456789", Some(("2010-01-01T10:00:00.123", 1262340000123))),
            ("2010-01-01T10:00:00.1234567891234", None),
            ("2010-01-01T10.5", Some(("2010-01-01T10:30:00", 1262341800000))),
            ("2010-01-01T10:30.5", Some(("2010-01-01T10:30:30", 1262341830000))),
            ("2010-01-01T", Some(("2010-01-01T00:00:00", 1262304000000))),
            ("2010-01-01TZ", Some(("2010-01-01T00:00:00", 1262304000000))),
            ("2010-01-01T+01:00", Some(("2009-12-31T23:00:00", 1262300400000))),
            ("2010-01-01Z", None),
            ("2010-01-01+01:00", None),
            ("2010-01-01T10:00:00+0130", Some(("2010-01-01T08:30:00", 1262334600000))),
            ("2010-01-01T10:00:00+01", Some(("2010-01-01T09:00:00", 1262336400000))),
            ("2010-01-01T10:00:00-01:30:15", Some(("2010-01-01T11:30:15", 1262345415000))),
            ("2010-01-01T10:00:00+01:30:15.5", Some(("2010-01-01T08:29:44.500", 1262334584500))),
            ("2010-01-01T10:00:00z", Some(("2010-01-01T10:00:00", 1262340000000))),
            ("2010-01-01t10:00:00", Some(("2010-01-01T10:00:00", 1262340000000))),
            ("T10:00:00", Some(("1970-01-01T10:00:00", 36000000))),
            ("T10:00Z", Some(("1970-01-01T10:00:00", 36000000))),
            ("2010-032", Some(("2010-02-01T00:00:00", 1264982400000))),
            ("2010-12", Some(("2010-12-01T00:00:00", 1291161600000))),
            ("2010-123", Some(("2010-05-03T00:00:00", 1272844800000))),
            ("2012-W53", None),
            ("2015-W53-7", Some(("2016-01-03T00:00:00", 1451779200000))),
            ("2010-366", None),
            ("2012-366", Some(("2012-12-31T00:00:00", 1356912000000))),
            ("2010-01-01T10:00:00+24:00", None),
            ("2010-W05", Some(("2010-02-01T00:00:00", 1264982400000))),
            ("2010-W05-3", Some(("2010-02-03T00:00:00", 1265155200000))),
            ("2010-W05-3T10:00", Some(("2010-02-03T10:00:00", 1265191200000))),
            ("12010-01-01T00:00:00", Some(("12010-01-01T00:00:00", 316831824000000))),
            ("-0001-01-01T00:00:00", Some(("-0001-01-01T00:00:00", -62198755200000))),
            ("+2010-01-01", Some(("2010-01-01T00:00:00", 1262304000000))),
            ("2010-02-30", None),
            ("2010-13-01", None),
            ("2010-01-01T24:00:00", None),
            ("2010-01-01T10:60", None),
            ("10", Some(("0010-01-01T00:00:00", -61851600000000))),
            ("201", Some(("0201-01-01T00:00:00", -55824249600000))),
            ("20100101", Some(("20100101-01-01T00:00:00", 634235755276800000))),
            ("2010-01-01T1:2:3", Some(("2010-01-01T01:02:03", 1262307723000))),
            ("2010-01-01T10:00:00.5Z", Some(("2010-01-01T10:00:00.500", 1262340000500))),
            ("2010-01-01 10:00", None),
            (" 2010-01-01T10:00:00 ", None),
            ("2010-01-01T10:00:00Zjunk", None),
            ("", None),
        ];
        for &(input, expected) in grammar {
            assert_eq!(
                java_timestamp(input).as_deref(),
                expected.map(|e| e.0),
                "{input:?}"
            );
            assert_eq!(
                java_timestamp_millis(input),
                expected.map(|e| e.1),
                "{input:?}"
            );
        }
    }
}
