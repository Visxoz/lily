//! Reads gettext catalogues, for build.rs's tables and the tests checking them.

#[derive(Default)]
pub struct Entry {
    pub context: Option<String>,
    pub id: String,
    pub plural: Option<String>,
    /// `msgstr`, or each `msgstr[i]`; empty where untranslated.
    pub strs: Vec<String>,
    pub fuzzy: bool,
    /// The `#:` references: where the string is used.
    pub refs: String,
}

impl Entry {
    /// Whether it has a translation to use: every form filled, and not fuzzy.
    pub fn translated(&self) -> bool {
        !self.fuzzy && !self.strs.is_empty() && self.strs.iter().all(|s| !s.is_empty())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Context,
    Id,
    Plural,
    Str(usize),
}

/// A catalogue's entries in order, its header (`msgid ""`) among them.
pub fn parse(text: &str) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    let mut entry = Entry::default();
    let mut field = None;
    for (n, line) in text.lines().enumerate() {
        let error = |what: &str| format!("line {}: {what}", n + 1);
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            if field.is_some_and(|f| f != Field::Context) {
                entries.push(std::mem::take(&mut entry));
                field = None;
            }
            if let Some(refs) = comment.strip_prefix(':') {
                entry.refs.push_str(refs);
                entry.refs.push(' ');
            } else if let Some(flags) = comment.strip_prefix(',') {
                entry.fuzzy |= flags.split(',').any(|f| f.trim() == "fuzzy");
            }
            continue;
        }
        let (key, quoted) = match line.find(' ') {
            Some(at) if !line.starts_with('"') => (Some(&line[..at]), line[at..].trim_start()),
            _ => (None, line),
        };
        let value = unquote(quoted).ok_or_else(|| error("malformed string"))?;
        let next = match key {
            None => {
                let target = match field.ok_or_else(|| error("string outside an entry"))? {
                    Field::Context => entry.context.get_or_insert_default(),
                    Field::Id => &mut entry.id,
                    Field::Plural => entry.plural.get_or_insert_default(),
                    Field::Str(i) => &mut entry.strs[i],
                };
                target.push_str(&value);
                continue;
            }
            Some("msgctxt") => Field::Context,
            Some("msgid") => Field::Id,
            Some("msgid_plural") => Field::Plural,
            Some("msgstr") => Field::Str(0),
            Some(key) => {
                let index = key
                    .strip_prefix("msgstr[")
                    .and_then(|k| k.strip_suffix(']'))
                    .and_then(|i| i.parse().ok())
                    .ok_or_else(|| error("unknown keyword"))?;
                Field::Str(index)
            }
        };
        // A context or an id after a finished entry starts the next one.
        if matches!(next, Field::Context | Field::Id) && field.is_some_and(|f| f != Field::Context)
        {
            entries.push(std::mem::take(&mut entry));
        }
        match next {
            Field::Context => entry.context = Some(value),
            Field::Id => entry.id = value,
            Field::Plural => entry.plural = Some(value),
            Field::Str(i) if i == entry.strs.len() => entry.strs.push(value),
            Field::Str(_) => return Err(error("msgstr out of order")),
        }
        field = Some(next);
    }
    if field.is_some() {
        entries.push(entry);
    }
    Ok(entries)
}

fn unquote(quoted: &str) -> Option<String> {
    let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(match chars.next()? {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                c @ ('"' | '\\') => c,
                _ => return None,
            }),
            '"' => return None,
            c => out.push(c),
        }
    }
    Some(out)
}
