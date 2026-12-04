//! The language Lily shows, and Rust's own strings in it, from the catalogues
//! in `lang/` that Slint bundles for `@tr` too. Log messages stay English.

use std::{
    fmt::{Display, Write},
    sync::atomic::{AtomicUsize, Ordering},
};

use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

#[cfg(test)]
mod po;

// `CODES`, each bundled language's folder in `lang/`, sorted; `STRINGS` and
// `PLURALS`, Rust's strings by English id with each language's ("" or none
// where untranslated).
include!(concat!(env!("OUT_DIR"), "/strings.rs"));

/// Each language of `CODES` in its own name, for Settings.
pub const NAMES: [&str; CODES.len()] = [
    "Deutsch",
    "Español",
    "Français",
    "Italiano",
    "日本語",
    "한국어",
    "Português",
    "Русский",
    "Türkçe",
    "简体中文",
];

/// 0 for English, else one more than the language's place in `CODES`.
static LANGUAGE: AtomicUsize = AtomicUsize::new(0);

fn language() -> Option<usize> {
    LANGUAGE.load(Ordering::Relaxed).checked_sub(1)
}

/// Picks the language: Settings' choice (a code of `CODES` or "en"), or with
/// none or one no longer bundled, the first of Windows' display languages
/// Lily has.
pub fn choose(setting: &str) {
    let index = match choice(setting) {
        0 => best(&windows_languages()),
        chosen => chosen - 1,
    };
    LANGUAGE.store(index, Ordering::Relaxed);
}

/// Settings' Language entries: System, English, then each of `CODES` in
/// its own name.
pub fn choices() -> Vec<&'static str> {
    [tr!("System"), "English"]
        .into_iter()
        .chain(NAMES)
        .collect()
}

/// The entry of `choices` that `setting` is.
pub fn choice(setting: &str) -> usize {
    match setting {
        "en" => 1,
        code => CODES.iter().position(|c| *c == code).map_or(0, |i| i + 2),
    }
}

/// The setting for the entry of `choices` at `index`.
pub fn setting(index: usize) -> &'static str {
    match index {
        0 => "",
        1 => "en",
        i => CODES.get(i - 2).copied().unwrap_or_default(),
    }
}

/// Points Slint's `@tr` at the chosen language. Only once a window exists, as
/// Slint's bundle loads with the first one and picks from the region format.
pub fn apply_to_ui() {
    let code = language().map_or("en", |i| CODES[i]);
    if let Err(e) = slint::select_bundled_translation(code) {
        log::warn!("could not show the UI in {code}: {e}");
    }
}

/// The user's display languages in order, NUL-separated.
fn windows_languages() -> String {
    let (mut count, mut len) = (0, 0);
    // SAFETY: with a null buffer it only writes the length needed to `len`.
    let asked = unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            std::ptr::null_mut(),
            &mut len,
        )
    };
    if asked == 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; len as usize];
    // SAFETY: `buffer` holds the `len` UTF-16 units it says it can take.
    let read = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer.as_mut_ptr(), &mut len)
    };
    if read == 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buffer)
}

/// The first of `preferred` (language tags, NUL-separated) that is English or
/// a language of `CODES`, as an index for `LANGUAGE`.
fn best(preferred: &str) -> usize {
    for tag in preferred.split('\0') {
        let tag = tag.to_ascii_lowercase();
        let base = tag.split(['-', '_']).next().unwrap_or_default();
        if base == "en" {
            return 0;
        }
        // Only Simplified Chinese is bundled.
        if base == "zh" && ["hant", "tw", "hk", "mo"].iter().any(|t| tag.contains(t)) {
            continue;
        }
        let found = CODES.iter().position(|c| {
            c.split('-')
                .next()
                .unwrap_or_default()
                .eq_ignore_ascii_case(base)
        });
        if let Some(i) = found {
            return i + 1;
        }
    }
    0
}

/// Which plural form `n` takes, as the language's catalogue's `Plural-Forms`.
fn plural_form(code: &str, n: u64) -> usize {
    match code {
        "fr" | "pt" => usize::from(n > 1),
        "ja" | "ko" | "zh-Hans" => 0,
        "ru" if n % 10 == 1 && n % 100 != 11 => 0,
        "ru" if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) => 1,
        "ru" => 2,
        _ => usize::from(n != 1),
    }
}

/// `number`, as Rust writes it, with the chosen language's decimal mark, as
/// Slint writes its own.
pub fn decimal(number: String) -> String {
    decimal_in(language(), number)
}

fn decimal_in(lang: Option<usize>, number: String) -> String {
    match lang.map(|lang| CODES[lang]) {
        Some("de" | "es" | "fr" | "it" | "pt" | "ru" | "tr") => number.replace('.', ","),
        _ => number,
    }
}

/// `id` in the chosen language, or as it is, as for an error that may be one
/// of `tr_noop!`'s.
pub fn text(id: &str) -> &str {
    text_in(language(), id)
}

fn text_in(lang: Option<usize>, id: &str) -> &str {
    lang.and_then(|lang| {
        let at = STRINGS.binary_search_by(|(k, _)| k.cmp(&id)).ok()?;
        Some(STRINGS[at].1[lang]).filter(|s| !s.is_empty())
    })
    .unwrap_or(id)
}

/// The form of `one`/`other` that `n` takes in the chosen language.
pub fn plural(one: &'static str, other: &'static str, n: u64) -> &'static str {
    plural_in(language(), one, other, n)
}

fn plural_in(lang: Option<usize>, one: &'static str, other: &'static str, n: u64) -> &'static str {
    lang.and_then(|lang| {
        let at = PLURALS.binary_search_by(|(k, _)| k.cmp(&one)).ok()?;
        PLURALS[at].1[lang]
            .get(plural_form(CODES[lang], n))
            .copied()
    })
    .unwrap_or(if n == 1 { one } else { other })
}

/// `template` with each `{}` replaced by the next of `args`, `{0}` and on by
/// that one, and `{n}` by `count`, as Slint's `@tr` fills them.
pub fn fill(template: &str, count: Option<u64>, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    let mut next = 0;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find('}') else { break };
        let written = match &rest[1..close] {
            "" => {
                next += 1;
                args.get(next - 1).map(|a| write!(out, "{a}"))
            }
            "n" => count.map(|n| write!(out, "{n}")),
            place => (place.parse().ok())
                .and_then(|i: usize| args.get(i))
                .map(|a| write!(out, "{a}")),
        };
        if written.is_none() {
            out.push_str(&rest[..=close]);
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

/// A catalogue string, filled as `fill` does when given arguments.
macro_rules! tr {
    ($id:literal) => {
        $crate::i18n::text($id)
    };
    ($id:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::fill($crate::i18n::text($id), None, &[$(&$arg as &dyn std::fmt::Display),+])
    };
}

/// A catalogue string with plural forms, chosen by `n` and filled with it as
/// `{n}`, and with any further arguments.
macro_rules! trn {
    ($one:literal, $other:literal, $n:expr $(, $arg:expr)* $(,)?) => {{
        let n: u64 = $n;
        $crate::i18n::fill(
            $crate::i18n::plural($one, $other, n),
            Some(n),
            &[$(&$arg as &dyn std::fmt::Display),*],
        )
    }};
}

/// A catalogue string kept in English where it is declared, as in a `const`,
/// and put through `text` where it is shown.
macro_rules! tr_noop {
    ($id:literal) => {
        $id
    };
}

pub(crate) use {tr, tr_noop, trn};

pub fn month(month: time::Month) -> &'static str {
    use time::Month::*;
    match month {
        January => tr!("January"),
        February => tr!("February"),
        March => tr!("March"),
        April => tr!("April"),
        May => tr!("May"),
        June => tr!("June"),
        July => tr!("July"),
        August => tr!("August"),
        September => tr!("September"),
        October => tr!("October"),
        November => tr!("November"),
        December => tr!("December"),
    }
}

/// "4 December", each month its own template, so a language orders the day
/// and gives the month the case a date takes.
pub fn day_month(date: time::Date) -> String {
    use time::Month::*;
    let day = date.day();
    match date.month() {
        January => tr!("{} January", day),
        February => tr!("{} February", day),
        March => tr!("{} March", day),
        April => tr!("{} April", day),
        May => tr!("{} May", day),
        June => tr!("{} June", day),
        July => tr!("{} July", day),
        August => tr!("{} August", day),
        September => tr!("{} September", day),
        October => tr!("{} October", day),
        November => tr!("{} November", day),
        December => tr!("{} December", day),
    }
}

/// "Tuesday 4 December", as Home heads it.
pub fn weekday_date(date: time::Date) -> String {
    use time::Weekday::*;
    let day = day_month(date);
    match date.weekday() {
        Monday => tr!("Monday {}", day),
        Tuesday => tr!("Tuesday {}", day),
        Wednesday => tr!("Wednesday {}", day),
        Thursday => tr!("Thursday {}", day),
        Friday => tr!("Friday {}", day),
        Saturday => tr!("Saturday {}", day),
        Sunday => tr!("Sunday {}", day),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, fs, path::Path};

    use super::*;

    /// Each language's `Plural-Forms`, as `plural_form` follows them.
    const PLURAL_FORMS: [(&str, &str); 10] = [
        ("de", "nplurals=2; plural=(n != 1);"),
        ("es", "nplurals=2; plural=(n != 1);"),
        ("fr", "nplurals=2; plural=(n > 1);"),
        ("it", "nplurals=2; plural=(n != 1);"),
        ("ja", "nplurals=1; plural=0;"),
        ("ko", "nplurals=1; plural=0;"),
        ("pt", "nplurals=2; plural=(n > 1);"),
        (
            "ru",
            "nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);",
        ),
        ("tr", "nplurals=2; plural=(n != 1);"),
        ("zh-Hans", "nplurals=1; plural=0;"),
    ];

    fn read(path: &Path) -> Vec<po::Entry> {
        let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        po::parse(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"))
    }

    fn lang() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/lang"))
    }

    /// The arguments a string takes, `{}` counted in turn as `fill` does.
    fn placeholders(text: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut next = 0;
        let mut rest = text;
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}') else {
                break;
            };
            match &rest[open + 1..open + close] {
                "" => {
                    found.push(next.to_string());
                    next += 1;
                }
                name => found.push(name.to_owned()),
            }
            rest = &rest[open + close + 1..];
        }
        found.sort();
        found
    }

    #[test]
    fn catalogues_read_and_keep_placeholders() {
        let template = read(&lang().join("lily.pot"));
        let ids: HashSet<_> = template.iter().map(|e| (&e.context, &e.id)).collect();
        assert_eq!(ids.len(), template.len(), "an id is listed twice");
        let mut codes: Vec<_> = (fs::read_dir(lang()).unwrap().filter_map(Result::ok))
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        codes.sort();
        assert_eq!(codes, CODES);
        assert_eq!(PLURAL_FORMS.map(|(code, _)| code), CODES);
        for (code, forms) in PLURAL_FORMS {
            let entries = read(&lang().join(code).join("LC_MESSAGES/lily.po"));
            let header = &entries
                .iter()
                .find(|e| e.id.is_empty())
                .expect("a header")
                .strs[0];
            assert!(
                header.contains(&format!("Plural-Forms: {forms}\n")),
                "{code}'s header"
            );
            let count: usize = forms[9..10].parse().unwrap();
            let listed: HashSet<_> = entries.iter().map(|e| (&e.context, &e.id)).collect();
            let differ: Vec<_> = ids.symmetric_difference(&listed).take(5).collect();
            assert!(
                differ.is_empty(),
                "{code} differs from the template: {differ:?}"
            );
            for entry in entries.iter().filter(|e| !e.id.is_empty()) {
                let id = &entry.id;
                match &entry.plural {
                    None => assert_eq!(entry.strs.len(), 1, "{code}: {id}"),
                    Some(_) => assert_eq!(entry.strs.len(), count, "{code}: {id}'s forms"),
                }
                // Rust's tables skip one partly filled, where Slint may not.
                assert!(
                    entry.translated() || entry.strs.iter().all(String::is_empty),
                    "{code}: {id} is partly translated or fuzzy"
                );
                for text in entry.strs.iter().filter(|s| !s.is_empty()) {
                    // Every form takes the count; the other arguments are the plural's.
                    let english = entry.plural.as_ref().unwrap_or(id);
                    let mut wanted = placeholders(english);
                    let mut got = placeholders(text);
                    if entry.plural.is_some() {
                        wanted.retain(|p| p != "n");
                        got.retain(|p| p != "n");
                    }
                    assert_eq!(got, wanted, "{code}: {text:?} for {id:?}");
                }
            }
        }
    }

    /// Each call of one of `markers` in `text`: its string literals, Rust's or
    /// Slint's escapes undone, with a context or plural after `=>` or `|`,
    /// and the text after them.
    fn calls<'a>(text: &'a str, markers: &[&str]) -> Vec<(Vec<String>, &'a str)> {
        fn literal(text: &str) -> Option<(String, &str)> {
            let mut out = String::new();
            let mut chars = text.strip_prefix('"')?.char_indices();
            while let Some((at, c)) = chars.next() {
                match c {
                    '"' => return Some((out, &text[at + 2..])),
                    '\\' => match chars.next()?.1 {
                        'u' => {
                            let hex: String = chars
                                .by_ref()
                                .map(|(_, c)| c)
                                .skip(1)
                                .take_while(|&c| c != '}')
                                .collect();
                            out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                        }
                        'n' => out.push('\n'),
                        c => out.push(c),
                    },
                    c => out.push(c),
                }
            }
            None
        }
        let mut found = Vec::new();
        for marker in markers {
            for (at, _) in text.match_indices(marker) {
                // Not a marker quoted, as this test's own are, nor the end
                // of another name, as `include_str!(`.
                let before = text[..at].chars().next_back();
                if before.is_some_and(|c| c == '"' || c == '_' || c.is_alphanumeric()) {
                    continue;
                }
                let mut rest = text[at + marker.len()..].trim_start();
                let mut ids = Vec::new();
                while let Some((value, after)) = literal(rest) {
                    ids.push(value);
                    rest = after.trim_start();
                    rest = match rest.strip_prefix("=>").or_else(|| rest.strip_prefix('|')) {
                        Some(next) => next.trim_start(),
                        // `trn!`'s plural follows a comma.
                        None if *marker == "trn!(" => match rest.strip_prefix(',') {
                            Some(next) if next.trim_start().starts_with('"') => next.trim_start(),
                            _ => break,
                        },
                        None => break,
                    };
                }
                if !ids.is_empty() {
                    found.push((ids, rest));
                }
            }
        }
        found
    }

    /// How many arguments follow a call's literals: its top-level commas up
    /// to the bracket closing it, a trailing one aside.
    fn arguments(rest: &str) -> usize {
        let (mut depth, mut commas, mut filled) = (0, 0, false);
        let (mut quoted, mut escaped) = (false, false);
        for c in rest.chars() {
            if quoted {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => quoted = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => quoted = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth == 0 => break,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    commas += 1;
                    filled = false;
                    continue;
                }
                _ => {}
            }
            filled |= !c.is_whitespace();
        }
        commas - usize::from(commas > 0 && !filled)
    }

    fn sources(dir: &Path, extension: &str, into: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap().filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                sources(&path, extension, into);
            } else if path.extension().is_some_and(|e| e == extension) {
                into.push(fs::read_to_string(&path).unwrap());
            }
        }
    }

    #[test]
    fn template_lists_every_string() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let template = read(&lang().join("lily.pot"));
        let listed: HashSet<&str> = (template.iter())
            .flat_map(|e| [Some(&e.id), e.context.as_ref(), e.plural.as_ref()])
            .flatten()
            .map(String::as_str)
            .collect();
        let (mut ui, mut rust) = (Vec::new(), Vec::new());
        sources(&root.join("ui"), "slint", &mut ui);
        sources(&root.join("src"), "rs", &mut rust);
        let used = (ui.iter().flat_map(|t| calls(t, &["@tr("])))
            .chain(
                rust.iter()
                    .flat_map(|t| calls(t, &["tr!(", "trn!(", "tr_noop!("])),
            )
            .flat_map(|(ids, _)| ids);
        for id in used {
            assert!(listed.contains(id.as_str()), "{id:?} is not in lily.pot");
        }
    }

    /// Rust's strings are in its tables only where lily.pot names a `src/`
    /// file, which is kept by hand, and `fill` leaves a missing argument as is.
    #[test]
    fn rust_strings_are_bundled_with_their_arguments() {
        let mut rust = Vec::new();
        sources(&lang().with_file_name("src"), "rs", &mut rust);
        let taken = |text: &str| {
            let mut found = placeholders(text);
            found.dedup();
            found.retain(|p| p != "n");
            found.len()
        };
        for text in &rust {
            for (ids, rest) in calls(text, &["tr!(", "tr_noop!("]) {
                let id = ids[0].as_str();
                let bundled = STRINGS.binary_search_by(|(k, _)| k.cmp(&id)).is_ok();
                assert!(bundled, "{id:?} is not bundled");
                // None where the template is filled later.
                let given = arguments(rest);
                assert!(given == 0 || given == taken(id), "{id:?} takes {given}");
            }
            for (ids, rest) in calls(text, &["trn!("]) {
                let one = ids[0].as_str();
                let bundled = PLURALS.binary_search_by(|(k, _)| k.cmp(&one)).is_ok();
                assert!(bundled, "{one:?} is not bundled");
                assert_eq!(arguments(rest), 1 + taken(&ids[1]), "{one:?}'s arguments");
            }
        }
    }

    #[test]
    fn picks_the_first_language_lily_has() {
        let index = |code| CODES.iter().position(|c| *c == code).unwrap() + 1;
        assert_eq!(best("de-DE\0en-US\0"), index("de"));
        assert_eq!(best("en-GB\0de-DE"), 0);
        assert_eq!(best("nl-NL\0fr-CA"), index("fr"));
        assert_eq!(best("zh-TW\0ja-JP"), index("ja"));
        assert_eq!(best("zh-Hans-CN"), index("zh-Hans"));
        assert_eq!(best("zh-CN"), index("zh-Hans"));
        assert_eq!(best("pt-PT"), index("pt"));
        assert_eq!(best(""), 0);
        assert_eq!(best("nl-NL"), 0);
    }

    #[test]
    fn settings_choices_round_trip() {
        assert_eq!(choices().len(), CODES.len() + 2);
        for i in 0..choices().len() {
            assert_eq!(choice(setting(i)), i);
        }
        assert_eq!(
            choice("xx"),
            0,
            "a language no longer bundled follows Windows"
        );
    }

    #[test]
    fn fills_in_turn_by_place_and_the_count() {
        assert_eq!(fill("{} and {}", None, &[&1, &"two"]), "1 and two");
        assert_eq!(fill("{1} before {0}", None, &[&"a", &"b"]), "b before a");
        assert_eq!(fill("{n} of {}", Some(3), &[&"x"]), "3 of x");
        assert_eq!(fill("{} {}", None, &[&1]), "1 {}", "a missing one stays");
        assert_eq!(fill("100%", None, &[]), "100%");
    }

    #[test]
    fn decimal_mark_follows_the_language() {
        let index = |code| CODES.iter().position(|c| *c == code);
        assert_eq!(decimal_in(None, "1.5".into()), "1.5");
        assert_eq!(decimal_in(index("de"), "1.5".into()), "1,5");
        assert_eq!(decimal_in(index("ja"), "1.5".into()), "1.5");
    }

    #[test]
    fn words_dates() {
        let date = time::Date::from_calendar_date(2026, time::Month::December, 1).unwrap();
        assert_eq!(day_month(date), "1 December");
        assert_eq!(weekday_date(date), "Tuesday 1 December");
    }

    #[test]
    fn plural_forms_follow_each_language() {
        let forms = |code| [0, 1, 2, 5, 11, 21, 22, 112].map(|n| plural_form(code, n));
        assert_eq!(forms("de"), [1, 0, 1, 1, 1, 1, 1, 1]);
        assert_eq!(forms("fr"), [0, 0, 1, 1, 1, 1, 1, 1]);
        assert_eq!(forms("ja"), [0; 8]);
        assert_eq!(forms("ru"), [2, 0, 1, 2, 2, 0, 1, 2]);
    }

    #[test]
    fn looks_up_each_language_and_falls_back_to_english() {
        for &(id, ref strs) in &STRINGS {
            assert_eq!(text_in(None, id), id);
            for (lang, s) in strs.iter().enumerate() {
                assert_eq!(text_in(Some(lang), id), if s.is_empty() { id } else { s });
            }
        }
        for &(one, ref forms) in &PLURALS {
            assert_eq!(plural_in(None, one, "other", 1), one);
            assert_eq!(plural_in(None, one, "other", 2), "other");
            for (lang, forms) in forms.iter().enumerate() {
                let got = plural_in(Some(lang), one, "other", 5);
                let form = plural_form(CODES[lang], 5);
                assert_eq!(got, forms.get(form).copied().unwrap_or("other"));
            }
        }
        assert_eq!(
            text_in(Some(0), "not a catalogue string"),
            "not a catalogue string"
        );
    }
}
