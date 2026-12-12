use std::fmt::Write;

use time::{Date, Duration, Month, OffsetDateTime};

use super::{
    Track,
    parse::locale::{self, RelativeUnit},
};
use crate::i18n::{self, tr, trn};

/// 1234567 -> "1.2M" (or "123万" in Japanese/Chinese, "123만" in Korean).
pub fn compact(n: u64) -> String {
    compact_in(n, i18n::code())
}

pub fn compact_in(n: u64, lang: &str) -> String {
    let (comma, tiers): (bool, &[(u64, &str)]) = match lang {
        "ja" => (false, &[(10_000, "万"), (100_000_000, "億")]),
        "zh-Hans" => (false, &[(10_000, "万"), (100_000_000, "亿")]),
        "ko" => (false, &[(10_000, "만"), (100_000_000, "억")]),
        "ru" => (
            true,
            &[
                (1_000, " тыс."),
                (1_000_000, " млн"),
                (1_000_000_000, " млрд"),
            ],
        ),
        "de" => (
            true,
            &[
                (1_000, " Tsd."),
                (1_000_000, " Mio."),
                (1_000_000_000, " Mrd."),
            ],
        ),
        "fr" => (
            true,
            &[(1_000, " k"), (1_000_000, " M"), (1_000_000_000, " Md")],
        ),
        "es" => (
            true,
            &[(1_000, " k"), (1_000_000, " M"), (1_000_000_000, " mil M")],
        ),
        "it" => (
            true,
            &[(1_000, " K"), (1_000_000, " Mln"), (1_000_000_000, " Mld")],
        ),
        "pt" => (
            true,
            &[(1_000, " mil"), (1_000_000, " mi"), (1_000_000_000, " bi")],
        ),
        "tr" => (
            true,
            &[(1_000, " B"), (1_000_000, " Mn"), (1_000_000_000, " Mr")],
        ),
        _ => (
            false,
            &[(1_000, "K"), (1_000_000, "M"), (1_000_000_000, "B")],
        ),
    };
    let Some(mut idx) = tiers.iter().rposition(|&(scale, _)| n >= scale) else {
        return n.to_string();
    };
    loop {
        let (scale, suffix) = tiers[idx];
        let value = n as f64 / scale as f64;
        // Promote when rounding pushes a 3-digit value onto the next tier (e.g. 999_600 -> 1M).
        if let Some(&(next_scale, _)) = tiers.get(idx + 1) {
            let ratio = (next_scale / scale) as f64;
            if value.round() >= ratio {
                idx += 1;
                continue;
            }
        }
        return trim_decimal(value, suffix, comma);
    }
}

fn trim_decimal(value: f64, suffix: &str, comma: bool) -> String {
    let mut s = String::with_capacity(8 + suffix.len());
    if value >= 99.95 {
        let _ = write!(s, "{value:.0}{suffix}");
        return s;
    }
    let _ = write!(s, "{value:.1}");
    if s.ends_with(".0") {
        s.truncate(s.len() - 2);
    } else if comma && let Some(dot) = s.find('.') {
        s.replace_range(dot..=dot, ",");
    }
    s.push_str(suffix);
    s
}

pub fn songs(n: u64) -> String {
    trn!("{n} song", "{n} songs", n)
}

/// A card's subtitle with the count `songs` wrote in it moved by `change`;
/// none without one.
pub fn recount_songs(subtitle: &str, change: i64) -> Option<String> {
    let dot = super::parse::DOT;
    let (at, n) = subtitle.split(dot).enumerate().find_map(|(at, part)| {
        let n = number(part)?;
        (songs(n) == part).then_some((at, n))
    })?;
    let count = songs(n.saturating_add_signed(change));
    let parts: Vec<&str> = (subtitle.split(dot).enumerate())
        .map(|(i, part)| if i == at { &count } else { part })
        .collect();
    Some(parts.join(dot))
}

pub fn plays(n: u64) -> String {
    trn!("{n} play", "{n} plays", n)
}

/// 3725 -> "1:02:05".
pub fn format_duration(secs: u32) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Total running time as "1 hr 5 min" or "42 min".
pub fn total_time(tracks: &[Track]) -> Option<String> {
    // In u64, as odd rows' lengths could overflow a u32 sum.
    let total: u64 = tracks
        .iter()
        .filter_map(|t| t.duration)
        .map(u64::from)
        .sum();
    if total == 0 {
        return None;
    }
    let minutes = total.div_ceil(60);
    Some(if minutes >= 60 {
        tr!("{} hr {} min", minutes / 60, minutes % 60)
    } else {
        tr!("{} min", minutes)
    })
}

/// A list of episodes alone counts episodes; one song makes it songs.
pub fn playlist_meta(count: Option<u64>, tracks: &[Track], whole: bool) -> String {
    let Some(n) = count.or_else(|| whole.then_some(tracks.len() as u64)) else {
        return String::new();
    };
    let songs = match n {
        _ if tracks.is_empty() || !tracks.iter().all(Track::is_episode) => songs(n),
        n => trn!("{n} episode", "{n} episodes", n),
    };
    // A part's time beside the whole count would mislead, so only a whole list gets one.
    if whole && let Some(time) = total_time(tracks) {
        format!("{songs} • {time}")
    } else {
        songs
    }
}

/// Parses a localised count ("59.3M", "750万", "7,5 Mio.", "42 тыс. просмотров").
pub fn count(text: &str, language: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let digit_start = bytes.iter().position(|b| b.is_ascii_digit())?;
    if digit_start > 0 && bytes[digit_start - 1] == b'-' {
        return None;
    }
    let rule = locale::compact_number_rule(language);
    let mut idx = digit_start;
    let mut value = scan_grouped_integer(text, &mut idx, Some(rule.decimal), rule.decimal == ',')?;
    let mut exponent: i32 = 0;
    if text[idx..].starts_with(rule.decimal) {
        let after_dec = idx + rule.decimal.len_utf8();
        if text
            .as_bytes()
            .get(after_dec)
            .is_some_and(u8::is_ascii_digit)
        {
            idx = after_dec;
            while let Some(&b) = text.as_bytes().get(idx) {
                if !b.is_ascii_digit() {
                    break;
                }
                value = append_digit(value, b)?;
                exponent -= 1;
                idx += 1;
            }
        }
    }
    if has_unconsumed_decimal(text, idx) {
        return None;
    }
    while let Some(c) = text[idx..].chars().next() {
        if c == ' ' || locale::is_nbsp(c) {
            idx += c.len_utf8();
        } else {
            break;
        }
    }
    if let Some(first) = text[idx..].chars().next() {
        // CJK units sit directly against trailing words ("4.2万回視聴"), so check them alone first.
        let single_cjk = if !first.is_ascii() {
            let mut buf = [0u8; 4];
            let s = first.encode_utf8(&mut buf);
            rule.units.iter().find(|&&(k, _)| k == s).map(|&(_, u)| u)
        } else {
            None
        };
        if let Some(unit) = single_cjk {
            exponent += unit as i32;
        } else if first.is_alphabetic() {
            let rest = &text[idx..];
            let end = rest
                .char_indices()
                .find(|&(_, c)| !c.is_alphabetic())
                .map_or(rest.len(), |(i, _)| i);
            let word = locale::normalise_in(&rest[..end], language);
            if let Some(&(_, unit)) = rule.units.iter().find(|&&(k, _)| k == word.as_ref()) {
                exponent += unit as i32;
            }
        }
    }
    if !(0..=18).contains(&exponent) {
        return None;
    }
    for _ in 0..exponent {
        value = value.checked_mul(10)?;
    }
    Some(value)
}

/// Parses a plain grouped integer ("1,204 曲", "1.204 Titel", "12곡"), rejecting decimals.
pub fn number(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let digit_start = bytes.iter().position(|b| b.is_ascii_digit())?;
    if digit_start > 0 && bytes[digit_start - 1] == b'-' {
        return None;
    }
    let mut idx = digit_start;
    let value = scan_grouped_integer(text, &mut idx, None, false)?;
    if has_unconsumed_decimal(text, idx) {
        return None;
    }
    Some(value)
}

/// Four-digit year, allowing a trailing CJK `年` or Korean `년`.
pub fn year(text: &str) -> Option<i32> {
    let body = text.trim();
    let body = body
        .strip_suffix('年')
        .or_else(|| body.strip_suffix('년'))
        .unwrap_or(body);
    parse_year_num(body)
}

fn is_grouping_sep(c: char, allow_space: bool) -> bool {
    c == ',' || c == '.' || locale::is_nbsp(c) || (allow_space && c == ' ')
}

fn has_unconsumed_decimal(text: &str, idx: usize) -> bool {
    let bytes = text.as_bytes();
    matches!(bytes.get(idx), Some(b'.' | b','))
        && bytes.get(idx + 1).is_some_and(u8::is_ascii_digit)
}

fn append_digit(value: u64, byte: u8) -> Option<u64> {
    value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))
}

fn scan_grouped_integer(
    text: &str,
    idx: &mut usize,
    excluding_decimal: Option<char>,
    allow_space_grouping: bool,
) -> Option<u64> {
    let bytes = text.as_bytes();
    let mut value: u64 = 0;
    while let Some(&b) = bytes.get(*idx) {
        if !b.is_ascii_digit() {
            break;
        }
        value = append_digit(value, b)?;
        *idx += 1;
    }
    while let Some(sep) = text[*idx..].chars().next() {
        if Some(sep) == excluding_decimal || !is_grouping_sep(sep, allow_space_grouping) {
            break;
        }
        let d1 = *idx + sep.len_utf8();
        let Some(&[b1, b2, b3]) = bytes.get(d1..d1 + 3) else {
            break;
        };
        if !(b1.is_ascii_digit() && b2.is_ascii_digit() && b3.is_ascii_digit()) {
            break;
        }
        let after = d1 + 3;
        if bytes.get(after).is_some_and(u8::is_ascii_digit) {
            break;
        }
        value = append_digit(value, b1)?;
        value = append_digit(value, b2)?;
        value = append_digit(value, b3)?;
        *idx = after;
    }
    Some(value)
}

/// Rewords English episode dates, ages and lengths into the app's language;
/// passes non-English Music language strings straight through.
pub fn episode_text(text: &str, language: &str) -> String {
    episode_text_in(text, language, i18n::code())
}

fn episode_text_in(text: &str, language: &str, app_lang: &str) -> String {
    if language != "en" || app_lang == "en" {
        return text.to_owned();
    }
    let Some(first) = text.as_bytes().first() else {
        return String::new();
    };
    let reworded = if !first.is_ascii_digit() {
        reword_english_date(text)
    } else if text.ends_with(" ago") {
        reword_english_age(text)
    } else {
        reword_english_length(text)
    };
    reworded.unwrap_or_else(|| text.to_owned())
}

/// "24 min", "1 hr 5 min", "1 hr".
fn reword_english_length(text: &str) -> Option<String> {
    let mut words = text.split(' ').filter(|w| !w.is_empty());
    let mut minutes: u64 = 0;
    let mut any = false;
    while let Some(num) = words.next() {
        let unit = words.next()?;
        if num.len() > 4 || !num.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: u64 = num.parse().ok()?;
        match unit {
            "hr" => minutes += n * 60,
            "min" => minutes += n,
            _ => return None,
        }
        any = true;
    }
    if !any {
        return None;
    }
    let (h, m) = (minutes / 60, minutes % 60);
    Some(match (h, m) {
        (0, m) => tr!("{} min", m),
        (h, 0) => tr!("{} hr", h),
        (h, m) => tr!("{} hr {} min", h, m),
    })
}

fn reword_english_age(text: &str) -> Option<String> {
    let (amount, unit) = locale::relative_unit(text, "en")?;
    let n = u64::from(amount);
    Some(match unit {
        RelativeUnit::Hour => trn!("{n} hr ago", "{n} hrs ago", n),
        RelativeUnit::Day => trn!("{n} day ago", "{n} days ago", n),
        RelativeUnit::Week => trn!("{n} wk ago", "{n} wks ago", n),
        RelativeUnit::Month => trn!("{n} mo ago", "{n} mos ago", n),
        RelativeUnit::Year => trn!("{n} yr ago", "{n} yrs ago", n),
    })
}

fn reword_english_date(text: &str) -> Option<String> {
    if !text.as_bytes().last().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let (month, day, year) = parse_english_date(text)?;
    let date = Date::from_calendar_date(year.unwrap_or(2000), month, day).ok()?;
    let day_month = i18n::day_month(date);
    Some(match year {
        Some(y) => i18n::day_month_year(&day_month, y),
        None => day_month,
    })
}

/// Parses an episode date or age to midnight UTC (Unix seconds) for show sorting.
pub fn episode_day(text: &str, language: &str, now: OffsetDateTime) -> Option<i64> {
    if !text.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some((amount, unit)) = locale::relative_unit(text, language) {
        let date = subtract_relative(now, amount, unit)?;
        return Some(midnight_utc(date));
    }
    let (month, day, year) = if language == "en" {
        if text.as_bytes().first().is_some_and(u8::is_ascii_digit)
            || !text.as_bytes().last().is_some_and(u8::is_ascii_digit)
        {
            return None;
        }
        parse_english_date(text)?
    } else {
        parse_localised_date(text, language)?
    };
    let date = match year {
        Some(y) => Date::from_calendar_date(y, month, day).ok()?,
        None => resolve_yearless(month, day, now)?,
    };
    Some(midnight_utc(date))
}

fn midnight_utc(date: Date) -> i64 {
    date.midnight().assume_utc().unix_timestamp()
}

fn subtract_relative(now: OffsetDateTime, amount: u32, unit: RelativeUnit) -> Option<Date> {
    match unit {
        RelativeUnit::Hour => Some((now - Duration::hours(i64::from(amount))).date()),
        RelativeUnit::Day => Some((now - Duration::days(i64::from(amount))).date()),
        RelativeUnit::Week => Some((now - Duration::weeks(i64::from(amount))).date()),
        RelativeUnit::Month => {
            let d = now.date();
            let total_months = d.year() * 12 + (d.month() as i32 - 1) - amount as i32;
            let year = total_months.div_euclid(12);
            let month = Month::try_from((total_months.rem_euclid(12) + 1) as u8).ok()?;
            let day = d.day().min(month.length(year));
            Date::from_calendar_date(year, month, day).ok()
        }
        RelativeUnit::Year => {
            let d = now.date();
            let year = d.year().checked_sub(amount as i32)?;
            let day = d.day().min(d.month().length(year));
            Date::from_calendar_date(year, d.month(), day).ok()
        }
    }
}

fn resolve_yearless(month: Month, day: u8, now: OffsetDateTime) -> Option<Date> {
    let current_year = now.year();
    let limit = now.unix_timestamp() + 86_400;
    for y in [current_year + 1, current_year, current_year - 1] {
        if let Ok(date) = Date::from_calendar_date(y, month, day)
            && midnight_utc(date) <= limit
        {
            return Some(date);
        }
    }
    None
}

/// Strict English `"Nov 26, 2025"` or `"Nov 25"`.
fn parse_english_date(text: &str) -> Option<(Month, u8, Option<i32>)> {
    let (head, year) = match text.split_once(',') {
        Some((h, y)) => (h.trim(), Some(parse_year_num(y.trim())?)),
        None => (text.trim(), None),
    };
    let (mon, day) = head.split_once(' ')?;
    let month = english_month(mon)?;
    let day = parse_day(day.trim())?;
    Some((month, day, year))
}

/// Parses calendar dates across the 11 non-English YouTube Music languages.
fn parse_localised_date(text: &str, language: &str) -> Option<(Month, u8, Option<i32>)> {
    let plain = locale::plain_spaces(text.trim());
    let plain = plain.trim();
    match language {
        "ja" | "zh-Hans" | "zh-Hant" => parse_cjk_date(plain),
        "ko" => parse_korean_date(plain),
        "de" => parse_german_date(plain),
        _ => parse_dmy_month_name(plain, language),
    }
}

fn parse_ymd_delims(
    text: &str,
    year_sep: char,
    month_sep: char,
    day_suffix: char,
) -> Option<(Month, u8, Option<i32>)> {
    let (year, rest) = match text.split_once(year_sep) {
        Some((y, r)) => (Some(parse_year_num(y.trim())?), r.trim()),
        None => (None, text),
    };
    let (m, d) = rest.split_once(month_sep)?;
    let d = d.trim();
    let d = d.strip_suffix(day_suffix).unwrap_or(d).trim();
    Some((parse_month_num(m.trim())?, parse_day(d)?, year))
}

fn parse_ymd_sep(text: &str, sep: char) -> Option<(Month, u8, Option<i32>)> {
    let mut parts = text.split(sep).map(str::trim);
    let first = parts.next()?;
    let second = parts.next()?;
    match (parts.next(), parts.next()) {
        (None, _) => Some((parse_month_num(first)?, parse_day(second)?, None)),
        (Some(third), None) => Some((
            parse_month_num(second)?,
            parse_day(third)?,
            Some(parse_year_num(first)?),
        )),
        _ => None,
    }
}

/// `"2026/12/08"`, `"2026年12月8日"`, `"2月29日"`, `"12/08"`.
fn parse_cjk_date(text: &str) -> Option<(Month, u8, Option<i32>)> {
    if text.contains('月') {
        return parse_ymd_delims(text, '年', '月', '日');
    }
    parse_ymd_sep(text, '/')
}

/// `"2026. 12. 8."`, `"12. 8."`, `"2026년 12월 8일"`.
fn parse_korean_date(text: &str) -> Option<(Month, u8, Option<i32>)> {
    let text = text.trim();
    if text.contains('월') {
        return parse_ymd_delims(text, '년', '월', '일');
    }
    // Plain decimals like "3.5" lack Korean's trailing dot or spacing.
    if !text.ends_with('.') && !text.contains(' ') {
        return None;
    }
    parse_ymd_sep(text.strip_suffix('.').unwrap_or(text), '.')
}

/// `"08.12.2026"`, `"14. Nov. 2025"`, `"25. Nov."`.
fn parse_german_date(text: &str) -> Option<(Month, u8, Option<i32>)> {
    let mut dots = text.split('.').map(str::trim);
    if let (Some(d), Some(m), Some(y), None) = (dots.next(), dots.next(), dots.next(), dots.next())
        && let (Some(day), Some(month), Some(year)) =
            (parse_day(d), parse_month_num(m), parse_year_num(y))
    {
        return Some((month, day, Some(year)));
    }
    parse_dmy_month_name(text, "de")
}

/// `"14. Nov. 2025"`, `"8 déc. 2026"`, `"8 дек. 2026 г."`, `"8 de dez. de 2026"`, `"8 Ara 2026"`.
fn parse_dmy_month_name(text: &str, language: &str) -> Option<(Month, u8, Option<i32>)> {
    let cleaned = if language == "ru" {
        text.strip_suffix(" г.").unwrap_or(text).trim()
    } else {
        text
    };
    let mut tokens = cleaned
        .split_whitespace()
        .map(|t| t.trim_end_matches(['.', ',']))
        .filter(|t| !t.is_empty())
        .filter(|t| !(matches!(language, "es-419" | "pt") && t.eq_ignore_ascii_case("de")));
    let d = tokens.next()?;
    let m = tokens.next()?;
    let y = tokens.next();
    if tokens.next().is_some() {
        return None;
    }
    let month = localised_month(&locale::normalise_in(m, language), language)?;
    let day = parse_day(d)?;
    let year = match y {
        Some(y) => Some(parse_year_num(y)?),
        None => None,
    };
    Some((month, day, year))
}

fn parse_day(s: &str) -> Option<u8> {
    if !(1..=2).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let d: u8 = s.parse().ok()?;
    (1..=31).contains(&d).then_some(d)
}

fn parse_month_num(s: &str) -> Option<Month> {
    if !(1..=2).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Month::try_from(s.parse::<u8>().ok()?).ok()
}

fn parse_year_num(s: &str) -> Option<i32> {
    if s.len() != 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn english_month(s: &str) -> Option<Month> {
    Some(match s {
        "Jan" => Month::January,
        "Feb" => Month::February,
        "Mar" => Month::March,
        "Apr" => Month::April,
        "May" => Month::May,
        "Jun" => Month::June,
        "Jul" => Month::July,
        "Aug" => Month::August,
        "Sep" | "Sept" => Month::September,
        "Oct" => Month::October,
        "Nov" => Month::November,
        "Dec" => Month::December,
        _ => return None,
    })
}

fn localised_month(s: &str, language: &str) -> Option<Month> {
    Some(match language {
        "de" => match s {
            "jan" | "januar" => Month::January,
            "feb" | "februar" => Month::February,
            "mär" | "märz" | "mrz" => Month::March,
            "apr" | "april" => Month::April,
            "mai" => Month::May,
            "jun" | "juni" => Month::June,
            "jul" | "juli" => Month::July,
            "aug" | "august" => Month::August,
            "sep" | "sept" | "september" => Month::September,
            "okt" | "oktober" => Month::October,
            "nov" | "november" => Month::November,
            "dez" | "dezember" => Month::December,
            _ => return None,
        },
        "es-419" => match s {
            "ene" | "enero" => Month::January,
            "feb" | "febrero" => Month::February,
            "mar" | "marzo" => Month::March,
            "abr" | "abril" => Month::April,
            "may" | "mayo" => Month::May,
            "jun" | "junio" => Month::June,
            "jul" | "julio" => Month::July,
            "ago" | "agosto" => Month::August,
            "sep" | "sept" | "septiembre" => Month::September,
            "oct" | "octubre" => Month::October,
            "nov" | "noviembre" => Month::November,
            "dic" | "diciembre" => Month::December,
            _ => return None,
        },
        "fr" => match s {
            "janv" | "jan" | "janvier" => Month::January,
            "févr" | "fév" | "février" => Month::February,
            "mars" | "mar" => Month::March,
            "avr" | "avril" => Month::April,
            "mai" => Month::May,
            "juin" => Month::June,
            "juil" | "juill" | "juillet" => Month::July,
            "août" => Month::August,
            "sept" | "sep" | "septembre" => Month::September,
            "oct" | "octobre" => Month::October,
            "nov" | "novembre" => Month::November,
            "déc" | "décembre" => Month::December,
            _ => return None,
        },
        "it" => match s {
            "gen" | "gennaio" => Month::January,
            "feb" | "febbraio" => Month::February,
            "mar" | "marzo" => Month::March,
            "apr" | "aprile" => Month::April,
            "mag" | "maggio" => Month::May,
            "giu" | "giugno" => Month::June,
            "lug" | "luglio" => Month::July,
            "ago" | "agosto" => Month::August,
            "set" | "sett" | "settembre" => Month::September,
            "ott" | "ottobre" => Month::October,
            "nov" | "novembre" => Month::November,
            "dic" | "dicembre" => Month::December,
            _ => return None,
        },
        "pt" => match s {
            "jan" | "janeiro" => Month::January,
            "fev" | "fevereiro" => Month::February,
            "mar" | "março" => Month::March,
            "abr" | "abril" => Month::April,
            "mai" | "maio" => Month::May,
            "jun" | "junho" => Month::June,
            "jul" | "julho" => Month::July,
            "ago" | "agosto" => Month::August,
            "set" | "setembro" => Month::September,
            "out" | "outubro" => Month::October,
            "nov" | "novembro" => Month::November,
            "dez" | "dezembro" => Month::December,
            _ => return None,
        },
        "ru" => match s {
            "янв" | "январь" | "января" => Month::January,
            "фев" | "февр" | "февраль" | "февраля" => Month::February,
            "мар" | "март" | "марта" => Month::March,
            "апр" | "апрель" | "апреля" => Month::April,
            "май" | "мая" => Month::May,
            "июн" | "июнь" | "июня" => Month::June,
            "июл" | "июль" | "июля" => Month::July,
            "авг" | "август" | "августа" => Month::August,
            "сен" | "сент" | "сентябрь" | "сентября" => Month::September,
            "окт" | "октябрь" | "октября" => Month::October,
            "ноя" | "нояб" | "ноябрь" | "ноября" => Month::November,
            "дек" | "декабрь" | "декабря" => Month::December,
            _ => return None,
        },
        "tr" => match s {
            "oca" | "ocak" => Month::January,
            "şub" | "şubat" => Month::February,
            "mar" | "mart" => Month::March,
            "nis" | "nisan" => Month::April,
            "may" | "mayıs" => Month::May,
            "haz" | "haziran" => Month::June,
            "tem" | "temmuz" => Month::July,
            "ağu" | "ağustos" => Month::August,
            "eyl" | "eylül" => Month::September,
            "eki" | "ekim" => Month::October,
            "kas" | "kasım" => Month::November,
            "ara" | "aralık" => Month::December,
            _ => return None,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(year: i32, month: Month, day: u8, hour: u8) -> OffsetDateTime {
        Date::from_calendar_date(year, month, day)
            .unwrap()
            .with_hms(hour, 0, 0)
            .unwrap()
            .assume_utc()
    }

    #[test]
    fn formats_numbers_and_durations() {
        assert_eq!(compact(999), "999");
        assert_eq!(compact(1_000), "1K");
        assert_eq!(compact(1_260_000), "1.3M");
        assert_eq!(compact(312_000), "312K");
        assert_eq!(compact(999_600), "1M");
        assert_eq!(compact_in(1_234_567, "ja"), "123万");
        assert_eq!(compact_in(150_000_000, "ja"), "1.5億");
        assert_eq!(compact_in(1_234_567, "zh-Hans"), "123万");
        assert_eq!(compact_in(150_000_000, "zh-Hans"), "1.5亿");
        assert_eq!(compact_in(1_234_567, "ko"), "123만");
        assert_eq!(compact_in(42_500, "ru"), "42,5 тыс.");
        assert_eq!(compact_in(1_500_000_000, "es"), "1,5 mil M");
        assert_eq!(compact_in(1_000_000_000, "es"), "1 mil M");
        assert_eq!(compact_in(999_600_000, "es"), "1 mil M");
        assert_eq!(format_duration(59), "0:59");
        assert_eq!(format_duration(3725), "1:02:05");
    }

    #[test]
    fn moves_the_song_count_a_card_shows() {
        let moved = |subtitle, change| recount_songs(subtitle, change);
        assert_eq!(
            moved("Playlist • 0 songs", 2).as_deref(),
            Some("Playlist • 2 songs")
        );
        assert_eq!(
            moved("Auto playlist • 1 song", -1).as_deref(),
            Some("Auto playlist • 0 songs")
        );
        assert_eq!(
            moved("Playlist • Band 7 • 12 songs", 1).as_deref(),
            Some("Playlist • Band 7 • 13 songs")
        );
        assert_eq!(
            moved("Playlist • 0 songs", -1).as_deref(),
            Some("Playlist • 0 songs")
        );
        assert_eq!(moved("Auto playlist", 1), None);
        assert_eq!(moved("Playlist • 12 views", 1), None);
    }

    #[test]
    fn parses_counts_across_all_languages() {
        assert_eq!(count("1B", "en"), Some(1_000_000_000));
        assert_eq!(count("750万", "ja"), Some(7_500_000));
        assert_eq!(count("1.5億", "ja"), Some(150_000_000));
        assert_eq!(count("4.2万回視聴", "ja"), Some(42_000));
        assert_eq!(count("月間視聴者数: 311万 人", "ja"), Some(3_110_000));
        assert_eq!(count("750만", "ko"), Some(7_500_000));
        assert_eq!(count("1.5억", "ko"), Some(150_000_000));
        assert_eq!(count("2.5천", "ko"), Some(2_500));
        assert_eq!(count("750万", "zh-Hans"), Some(7_500_000));
        assert_eq!(count("1.5亿", "zh-Hans"), Some(150_000_000));
        assert_eq!(count("750萬", "zh-Hant"), Some(7_500_000));
        assert_eq!(count("1.5億", "zh-Hant"), Some(150_000_000));
        assert_eq!(count("7,5\u{00A0}Mio.", "de"), Some(7_500_000));
        assert_eq!(count("1,2\u{00A0}Mrd.", "de"), Some(1_200_000_000));
        assert_eq!(count("35.400 Abonnenten", "de"), Some(35_400));
        assert_eq!(count("35,4\u{00A0}k\u{00A0}abonnés", "fr"), Some(35_400));
        assert_eq!(count("12 345 abonnés", "fr"), Some(12_345));
        assert_eq!(count("1,2\u{00A0}Md", "fr"), Some(1_200_000_000));
        assert_eq!(count("7,5\u{00A0}Mln", "it"), Some(7_500_000));
        assert_eq!(count("35,4K iscritti", "it"), Some(35_400));
        assert_eq!(count("117\u{00A0}mil visualizações", "pt"), Some(117_000));
        assert_eq!(count("42\u{00A0}тыс. просмотров", "ru"), Some(42_000));
        assert_eq!(count("7,5\u{00A0}млн", "ru"), Some(7_500_000));
        assert_eq!(count("1B", "tr"), Some(1_000));
        assert_eq!(count("7,5\u{00A0}Mn", "tr"), Some(7_500_000));
        assert_eq!(count("42\u{00A0}k vistas", "es-419"), Some(42_000));
        assert_eq!(count("100 músicas", "en"), Some(100));
        assert_eq!(count("100 músicas", "es-419"), Some(100));
        assert_eq!(count("5 Künstler", "de"), Some(5));
        assert_eq!(count("12 bölüm", "tr"), Some(12));

        assert_eq!(number("1.204 Titel"), Some(1204));
        assert_eq!(number("1\u{00A0}204 titres"), Some(1204));
        assert_eq!(number("1,204 曲"), Some(1204));
        assert_eq!(number("12곡"), Some(12));
        assert_eq!(number("-5"), None);
        assert_eq!(number("1.2M"), None);
        assert_eq!(count("-5K", "en"), None);
        assert_eq!(count("1.2M", "de"), None);
        assert_eq!(count("1,23", "en"), None);
        assert_eq!(year("2026"), Some(2026));
        assert_eq!(year("2026年"), Some(2026));
        assert_eq!(year("2026년"), Some(2026));
        assert_eq!(year("20260"), None);
    }

    #[test]
    fn parses_localised_episode_days() {
        let now = utc(2026, Month::December, 8, 15);
        let dec8 = midnight_utc(Date::from_calendar_date(2026, Month::December, 8).unwrap());
        let dec7 = midnight_utc(Date::from_calendar_date(2026, Month::December, 7).unwrap());
        let dec6 = midnight_utc(Date::from_calendar_date(2026, Month::December, 6).unwrap());
        let dec4 = midnight_utc(Date::from_calendar_date(2026, Month::December, 4).unwrap());
        let nov14 = midnight_utc(Date::from_calendar_date(2025, Month::November, 14).unwrap());

        assert_eq!(episode_day("Nov 14, 2025", "en", now), Some(nov14));
        assert_eq!(episode_day("Nov 31", "en", now), None);
        assert_eq!(episode_day("2026/12/08", "ja", now), Some(dec8));
        assert_eq!(episode_day("2025年11月14日", "ja", now), Some(nov14));
        assert_eq!(episode_day("4 日前", "ja", now), Some(dec4));
        assert_eq!(episode_day("2026. 12. 8.", "ko", now), Some(dec8));
        assert_eq!(episode_day("2026년 12월 8일", "ko", now), Some(dec8));
        assert_eq!(parse_korean_date("3.5"), None);
        assert_eq!(episode_day("3.5", "ko", now), None);
        assert_eq!(
            parse_korean_date("12. 8."),
            Some((Month::December, 8, None))
        );
        assert_eq!(parse_korean_date("12.8."), Some((Month::December, 8, None)));
        assert_eq!(parse_korean_date("12. 8"), Some((Month::December, 8, None)));
        assert_eq!(episode_day("1일 전", "ko", now), Some(dec7));
        assert_eq!(episode_day("2026年12月8日", "zh-Hans", now), Some(dec8));
        assert_eq!(episode_day("7小时前", "zh-Hans", now), Some(dec8));
        assert_eq!(episode_day("08.12.2026", "de", now), Some(dec8));
        assert_eq!(episode_day("14. Nov. 2025", "de", now), Some(nov14));
        assert_eq!(episode_day("vor 2 Tagen", "de", now), Some(dec6));
        assert_eq!(episode_day("8 déc. 2026", "fr", now), Some(dec8));
        assert_eq!(episode_day("il y a 1 j", "fr", now), Some(dec7));
        assert_eq!(episode_day("8 дек. 2026\u{202F}г.", "ru", now), Some(dec8));
        assert_eq!(episode_day("8 дек. 2026 г.", "ru", now), Some(dec8));
        assert_eq!(episode_day("1 дн. назад", "ru", now), Some(dec7));
        assert_eq!(episode_day("8 Ara 2026", "tr", now), Some(dec8));
        assert_eq!(episode_day("1 gün önce", "tr", now), Some(dec7));
        assert_eq!(episode_day("8 dic 2026", "es-419", now), Some(dec8));
        assert_eq!(episode_day("14 nov. 2025", "es-419", now), Some(nov14));
        assert_eq!(episode_day("hace 1 día", "es-419", now), Some(dec7));
        assert_eq!(episode_day("8 dic 2026", "it", now), Some(dec8));
        assert_eq!(episode_day("1 g fa", "it", now), Some(dec7));
        assert_eq!(episode_day("8 de dez. de 2026", "pt", now), Some(dec8));
        assert_eq!(episode_day("há 1 dia", "pt", now), Some(dec7));

        let jan2025 = utc(2025, Month::January, 15, 12);
        let feb29 = midnight_utc(Date::from_calendar_date(2024, Month::February, 29).unwrap());
        assert_eq!(episode_day("Feb 29", "en", jan2025), Some(feb29));
        assert_eq!(episode_day("2月29日", "ja", jan2025), Some(feb29));

        let dec31 = utc(2025, Month::December, 31, 23);
        let jan1 = midnight_utc(Date::from_calendar_date(2026, Month::January, 1).unwrap());
        assert_eq!(episode_day("Jan 1", "en", dec31), Some(jan1));

        let five_years_ago =
            midnight_utc(Date::from_calendar_date(2021, Month::December, 8).unwrap());
        assert_eq!(episode_day("5 YIL ÖNCE", "tr", now), Some(five_years_ago));

        assert_eq!(episode_text_in("4 日前", "ja", "de"), "4 日前");
        assert_eq!(episode_text_in("2d ago", "en", "en"), "2d ago");
        assert_eq!(episode_text_in("5m ago", "en", "de"), "5m ago");
        assert_eq!(episode_text_in("-5 min", "en", "de"), "-5 min");
    }

    #[test]
    fn totals_running_time() {
        let t = |d| Track {
            duration: Some(d),
            ..Default::default()
        };
        assert_eq!(
            total_time(&[t(1500), t(2401)]).as_deref(),
            Some("1 hr 6 min")
        );
        assert_eq!(total_time(&[t(61)]).as_deref(), Some("2 min"));
        assert_eq!(total_time(&[]), None);
        assert!(total_time(&[t(u32::MAX), t(u32::MAX)]).is_some());
    }

    #[test]
    fn playlist_meta_omits_count_until_whole() {
        let t = |d| Track {
            duration: d,
            ..Default::default()
        };
        let timed = [t(Some(180)), t(Some(180))];
        let untimed = [t(None), t(None)];

        assert_eq!(playlist_meta(Some(10), &timed, false), "10 songs");
        assert_eq!(playlist_meta(Some(1), &untimed, false), "1 song");
        assert_eq!(playlist_meta(None, &timed, true), "2 songs • 6 min");
        assert_eq!(playlist_meta(None, &untimed, true), "2 songs");
        assert_eq!(playlist_meta(None, &timed, false), "");
        assert_eq!(playlist_meta(None, &untimed, false), "");

        let episode = Track {
            duration: Some(4410),
            episode: Some(Default::default()),
            ..Default::default()
        };
        let episodes = [episode.clone()];
        let meta = |count, tracks: &[Track]| playlist_meta(count, tracks, true);
        assert_eq!(meta(Some(120), &episodes), "120 episodes • 1 hr 14 min");
        assert_eq!(meta(None, &episodes), "1 episode • 1 hr 14 min");
        let mixed = [episode, t(Some(180))];
        assert_eq!(meta(Some(30), &mixed), "30 songs • 1 hr 17 min");
    }
}
