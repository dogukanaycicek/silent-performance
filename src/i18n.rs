//! Interface language. Texts in app.slint are marked with `@tr` and use Slint's bundled
//! translations; texts built in Rust go through [`tr`] and [`trf`], which read the same
//! translation file. English is the source language, so an English text is its own key.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Globalization::GetUserDefaultUILanguage;

use crate::config::Language;

const TURKISH_PO: &str = include_str!("../lang/tr/LC_MESSAGES/silent-performance.po");
/// Primary language id of Turkish (LANG_TURKISH).
const LANG_TURKISH: u16 = 0x1F;

static TURKISH_ACTIVE: AtomicBool = AtomicBool::new(false);

fn turkish() -> &'static HashMap<String, String> {
    static TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();
    TABLE.get_or_init(|| parse_po(TURKISH_PO))
}

/// The language code the interface uses for `language`: "tr" or "en".
pub fn resolve(language: Language) -> &'static str {
    match language {
        Language::English => "en",
        Language::Turkish => "tr",
        Language::Auto => {
            let ui = unsafe { GetUserDefaultUILanguage() };
            if ui & 0x3FF == LANG_TURKISH { "tr" } else { "en" }
        }
    }
}

/// Switches the texts built in Rust; returns the language code for Slint.
pub fn set(language: Language) -> &'static str {
    let code = resolve(language);
    TURKISH_ACTIVE.store(code == "tr", Ordering::Relaxed);
    code
}

/// `text` in the interface language.
pub fn tr(text: &str) -> String {
    if TURKISH_ACTIVE.load(Ordering::Relaxed)
        && let Some(translated) = turkish().get(text)
    {
        return translated.clone();
    }
    text.to_string()
}

/// `text` in the interface language with each `{}` replaced by the next argument, in order.
pub fn trf(text: &str, args: &[&dyn Display]) -> String {
    fill(&tr(text), args)
}

fn fill(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut args = args.iter();
    let mut rest = template;
    while let Some(at) = rest.find("{}") {
        out.push_str(&rest[..at]);
        match args.next() {
            Some(arg) => out.push_str(&arg.to_string()),
            None => out.push_str("{}"),
        }
        rest = &rest[at + 2..];
    }
    out.push_str(rest);
    out
}

/// The `msgid` → `msgstr` pairs of a gettext .po file (no contexts or plurals needed here).
fn parse_po(source: &str) -> HashMap<String, String> {
    #[derive(PartialEq)]
    enum Field {
        None,
        Id,
        Str,
    }
    let mut table = HashMap::new();
    let (mut id, mut text, mut field) = (String::new(), String::new(), Field::None);
    let mut finish = |id: &mut String, text: &mut String| {
        if !id.is_empty() && !text.is_empty() {
            table.insert(std::mem::take(id), std::mem::take(text));
        }
        id.clear();
        text.clear();
    };
    for line in source.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("msgid ") {
            finish(&mut id, &mut text);
            id = unquote(rest);
            field = Field::Id;
        } else if let Some(rest) = line.strip_prefix("msgstr ") {
            text = unquote(rest);
            field = Field::Str;
        } else if line.starts_with('"') {
            match field {
                Field::Id => id.push_str(&unquote(line)),
                Field::Str => text.push_str(&unquote(line)),
                Field::None => {}
            }
        } else if line.is_empty() || line.starts_with('#') {
            field = Field::None;
        }
    }
    finish(&mut id, &mut text);
    table
}

/// The contents of a quoted .po string, with its escapes resolved.
fn unquote(quoted: &str) -> String {
    let inner = quoted.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or("");
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_po_entries_with_escapes_and_continued_lines() {
        let po = r#"
msgid ""
msgstr ""
"Language: tr\n"

msgid "Quit"
msgstr "Çık"

# A comment
msgid "Say \"hi\""
msgstr ""
"\"Merhaba\" "
"de"

msgid "Untranslated"
msgstr ""
"#;
        let table = parse_po(po);
        assert_eq!(table.get("Quit").map(String::as_str), Some("Çık"));
        assert_eq!(table.get("Say \"hi\"").map(String::as_str), Some("\"Merhaba\" de"));
        assert!(!table.contains_key("Untranslated"));
        assert!(!table.contains_key(""));
    }

    #[test]
    fn fills_placeholders_in_order() {
        assert_eq!(fill("{} of {}", &[&3, &"5"]), "3 of 5");
        assert_eq!(fill("no args {}", &[]), "no args {}");
    }

    #[test]
    fn every_turkish_entry_keeps_the_placeholders() {
        for (id, text) in turkish() {
            assert_eq!(id.matches("{}").count(), text.matches("{}").count(), "{id}");
        }
    }
}
