//! On/off switches, word variables, and numeric variables read from
//! the environment.
//!
//! The switch words: `1`, `on`, `true` and `yes` turn a switch on; `0`,
//! `off`, `false`, `no` and an empty value turn it off. Any other value turns
//! the switch on, with a warning. A word variable ([`word`]) takes one of the
//! words its reader lists, and a numeric variable ([`number`]) parses as `T`
//! or warns and keeps its caller's default. All ignore case, and surrounding
//! whitespace, which cmd keeps: `set LARP_X=0 && ...` stores `"0 "`. Numbers
//! also ignore one pair of surrounding double quotes (`set LARP_X="0"` stores
//! `"0"`), as the config paths in [`crate::config`] do.

use std::ffi::OsStr;

/// Read the switch `name` from the environment: off when unset or an off
/// word, on for an on word, and on with a warning for any other value. Each
/// call reads the variable again and warns again, so a caller that needs a
/// fixed answer caches it.
pub fn on(name: &str) -> bool {
    value_on(name, std::env::var_os(name).as_deref())
}

/// Read a switch from a value already read, as [`on`] does; `name` is only
/// for the warning.
fn value_on(name: &str, value: Option<&OsStr>) -> bool {
    match said(value) {
        Said::Unset | Said::Off => false,
        Said::On => true,
        Said::Unknown(value) => {
            tracing::warn!("{name}: {value:?} is not a switch word, read as on; use 1 or 0");
            true
        }
    }
}

/// Read the word variable `name` from the environment: the one of `words`
/// it is set to, `None` when unset or empty, and `None` with a warning for
/// any other value (the caller decides what `None` means). Each call reads the variable again and warns again, so
/// a caller that needs a fixed answer caches it.
pub fn word<'a>(name: &str, words: &[&'a str]) -> Option<&'a str> {
    word_in(name, std::env::var_os(name).as_deref(), words)
}

/// Read a word variable from a value already read, as [`word`] does; `name`
/// is only for the warning. For a reader that keeps its own value parser.
pub fn word_in<'a>(name: &str, value: Option<&OsStr>, words: &[&'a str]) -> Option<&'a str> {
    let raw = value?;
    let lossy = raw.to_string_lossy();
    let said = lossy.trim();
    if said.is_empty() {
        return None;
    }
    let found = words.iter().copied().find(|w| w.eq_ignore_ascii_case(said));
    if found.is_none() {
        let list = words.join(", ");
        tracing::warn!("{name}: {raw:?} is none of {list}; ignored");
    }
    found
}

/// Trims surrounding whitespace and at most one pair of surrounding double
/// quotes (and whitespace inside them).
pub fn unquoted(text: &str) -> &str {
    let trimmed = text.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .map_or(trimmed, str::trim)
}

/// Returns the first entry in `words` matching `text` ASCII case-insensitively
/// after trimming surrounding whitespace.
pub fn match_word<'a>(text: &str, words: &[&'a str]) -> Option<&'a str> {
    let trimmed = text.trim();
    words.iter().copied().find(|w| w.eq_ignore_ascii_case(trimmed))
}

/// Read the numeric variable `name` from the environment: `Some(n)` when it
/// parses as `T`, `None` when unset or empty, and `None` with a warning for
/// any other value or one that is not text (the caller supplies its default
/// and any range clamp). Surrounding whitespace and one pair of surrounding
/// double quotes are ignored. Each call reads the variable again and warns
/// again, so a caller that needs a fixed answer caches it.
pub fn number<T: std::str::FromStr>(name: &str) -> Option<T> {
    number_in(name, std::env::var_os(name).as_deref())
}

/// [`number`] of a value already read; `name` is only for the warning.
pub fn number_in<T: std::str::FromStr>(name: &str, value: Option<&OsStr>) -> Option<T> {
    let raw = value?;
    let Some(text) = raw.to_str() else {
        tracing::warn!("{name}: {raw:?} is not Unicode text, its default is kept");
        return None;
    };
    let trimmed = unquoted(text);
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<T>() {
        Ok(n) => Some(n),
        Err(_) => {
            tracing::warn!("{name}: {raw:?} is not a valid number, its default is kept");
            None
        }
    }
}

/// What a switch's raw value says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Said<'a> {
    Unset,
    Off,
    On,
    Unknown(&'a OsStr),
}

/// Classify a switch's raw value (see the module docs).
fn said(value: Option<&OsStr>) -> Said<'_> {
    let Some(value) = value else {
        return Said::Unset;
    };
    match value.to_string_lossy().trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Said::On,
        "" | "0" | "off" | "false" | "no" => Said::Off,
        _ => Said::Unknown(value),
    }
}

#[cfg(test)]
mod tests {
    use super::{Said, match_word, number_in, said, unquoted, value_on, word_in};
    use std::ffi::OsStr;

    struct WarnLines(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::Subscriber for WarnLines {
        fn register_callsite(
            &self,
            metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            if *metadata.level() <= tracing::Level::WARN {
                tracing::subscriber::Interest::sometimes()
            } else {
                tracing::subscriber::Interest::never()
            }
        }

        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() != tracing::Level::WARN {
                return;
            }
            struct Text(String);
            impl tracing::field::Visit for Text {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if !self.0.is_empty() {
                        self.0.push(' ');
                    }
                    self.0.push_str(&format!("{}={value:?}", field.name()));
                }
            }
            let mut text = Text(String::new());
            event.record(&mut text);
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(text.0);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn capture_warns<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let got = tracing::subscriber::with_default(WarnLines(lines.clone()), f);
        let lines = lines.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (got, lines)
    }

    fn said_str(value: &str) -> Said<'_> {
        said(Some(OsStr::new(value)))
    }

    #[test]
    fn unset_is_unset() {
        assert_eq!(said(None), Said::Unset);
    }

    #[test]
    fn off_words() {
        for value in [
            "0", "", "off", "OFF", "false", "No", " 0", "0 ", "0\r", " off ",
        ] {
            assert_eq!(
                said_str(value),
                Said::Off,
                "{value:?} should be an off word"
            );
        }
    }

    #[test]
    fn on_words() {
        for value in ["1", "on", "yes", "TRUE", " 1 "] {
            assert_eq!(said_str(value), Said::On, "{value:?} should be an on word");
        }
    }

    #[test]
    fn other_values_are_unknown() {
        for value in ["2", "00", "offline", "disabled", "\"0\""] {
            assert_eq!(
                said_str(value),
                Said::Unknown(OsStr::new(value)),
                "{value:?} should not be a switch word"
            );
        }
    }

    #[test]
    fn on_reads_unset_and_off_words_as_off_and_anything_else_as_on() {
        let on = |value: Option<&str>| value_on("LARP_TEST", value.map(OsStr::new));
        assert!(!on(None), "unset");
        assert!(!on(Some("0")), "\"0\", the documented off");
        assert!(!on(Some("")), "empty");
        assert!(on(Some("1")), "\"1\"");
        assert!(on(Some("garbage")), "an unknown word reads as on");
    }

    const WORDS: &[&str] = &["fast", "title", "free"];

    fn word_str(value: &str) -> Option<&'static str> {
        word_in("LARP_TEST", Some(OsStr::new(value)), WORDS)
    }

    #[test]
    fn word_unset_and_empty_are_none() {
        assert_eq!(word_in("LARP_TEST", None, WORDS), None, "unset");
        for value in ["", " ", "\r\n"] {
            assert_eq!(word_str(value), None, "{value:?} reads as unset");
        }
    }

    #[test]
    fn word_finds_each_listed_word_whatever_its_case_and_padding() {
        for (value, word) in [
            ("fast", "fast"),
            ("title", "title"),
            ("free", "free"),
            ("FREE", "free"),
            ("FAST", "fast"),
            ("Title", "title"),
            (" free ", "free"),
            ("free\r", "free"),
        ] {
            assert_eq!(word_str(value), Some(word), "{value:?} should be {word:?}");
        }
    }

    #[test]
    fn word_reads_other_values_as_unset() {
        // `fre` and `freely` are near the word `free`; `1` is a switch word,
        // not one of these.
        for value in ["fre", "freely", "fast title", "\"free\"", "1", "0"] {
            assert_eq!(word_str(value), None, "{value:?} should not be a word");
        }
    }

    #[cfg(unix)]
    #[test]
    fn word_reads_a_value_that_is_not_utf8_as_unset() {
        use std::os::unix::ffi::OsStrExt;
        let value = OsStr::from_bytes(b"fre\xffe");
        assert_eq!(word_in("LARP_TEST", Some(value), WORDS), None);
    }

    #[cfg(windows)]
    #[test]
    fn word_reads_a_value_that_is_not_utf16_text_as_unset() {
        use std::os::windows::ffi::OsStringExt;
        // `free` with a lone surrogate in it.
        let value = std::ffi::OsString::from_wide(&[0x66, 0x72, 0xD800, 0x65, 0x65]);
        assert_eq!(word_in("LARP_TEST", Some(&value), WORDS), None);
    }

    #[test]
    fn word_with_no_words_reads_everything_as_unset() {
        assert_eq!(word_in("LARP_TEST", Some(OsStr::new("fast")), &[]), None);
    }

    #[test]
    fn word_warns_on_unknown_values_and_ignores_them() {
        let (found, warns) = capture_warns(|| word_in("LARP_TEST", Some(OsStr::new("fast")), WORDS));
        assert_eq!(found, Some("fast"));
        assert!(warns.is_empty(), "valid word warned: {warns:?}");

        let (empty, warns) = capture_warns(|| word_in("LARP_TEST", Some(OsStr::new("")), WORDS));
        assert_eq!(empty, None);
        assert!(warns.is_empty(), "empty value warned: {warns:?}");

        let (bad, warns) = capture_warns(|| word_in("LARP_TEST", Some(OsStr::new("invalid")), WORDS));
        assert_eq!(bad, None);
        assert_eq!(warns.len(), 1, "expected 1 warning: {warns:?}");
        assert!(warns[0].contains("LARP_TEST"), "{warns:?}");
        assert!(warns[0].contains("invalid"), "{warns:?}");
        assert!(warns[0].contains("fast, title, free"), "{warns:?}");
    }

    #[test]
    fn unquoted_and_match_word_trim_quotes_and_case() {
        assert_eq!(unquoted(" \"NONE\" "), "NONE");
        assert_eq!(match_word(unquoted(" \"NONE\" "), &["off", "none"]), Some("none"));
        assert_eq!(unquoted("\"\""), "");
    }

    #[test]
    fn number_reads_valid_values_unset_and_empty_without_warning() {
        let (unset, warns) = capture_warns(|| number_in::<i32>("LARP_TEST", None));
        assert_eq!(unset, None);
        assert!(warns.is_empty(), "{warns:?}");

        for blank in ["", "  ", "\"\"", "\" \""] {
            let (got, warns) =
                capture_warns(|| number_in::<i32>("LARP_TEST", Some(OsStr::new(blank))));
            assert_eq!(got, None, "{blank:?}");
            assert!(warns.is_empty(), "{blank:?} warned: {warns:?}");
        }

        for (raw, expected) in [
            ("0", 0),
            ("-1", -1),
            (" 2 ", 2),
            ("\"-5\"", -5),
            (" \"42\" ", 42),
            ("-1\r", -1),
        ] {
            let (got, warns) =
                capture_warns(|| number_in::<i32>("LARP_TEST", Some(OsStr::new(raw))));
            assert_eq!(got, Some(expected), "{raw:?}");
            assert!(warns.is_empty(), "{raw:?} warned: {warns:?}");
        }

        let (unsigned, warns) =
            capture_warns(|| number_in::<u32>("LARP_TEST", Some(OsStr::new("42"))));
        assert_eq!(unsigned, Some(42));
        assert!(warns.is_empty(), "{warns:?}");
    }

    #[test]
    fn number_warns_on_invalid_values_and_returns_none() {
        let (ok, warns) = capture_warns(|| number_in::<i32>("LARP_TEST", Some(OsStr::new("2"))));
        assert_eq!(ok, Some(2));
        assert!(warns.is_empty(), "{warns:?}");

        for bad in ["invalid", "1.5", "off", "\"\"1\"\"", "\"1", "99999999999999999999"] {
            let (got, warns) =
                capture_warns(|| number_in::<i32>("LARP_TEST", Some(OsStr::new(bad))));
            assert_eq!(got, None, "{bad:?}");
            assert_eq!(warns.len(), 1, "{bad:?} warns: {warns:?}");
            assert!(warns[0].contains("LARP_TEST"), "{bad:?}: {warns:?}");
            assert!(warns[0].contains("not a valid number"), "{bad:?}: {warns:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn number_warns_on_non_utf8_and_returns_none() {
        use std::os::unix::ffi::OsStrExt;
        let value = OsStr::from_bytes(b"1\xFF");
        let (got, warns) = capture_warns(|| number_in::<i32>("LARP_TEST", Some(value)));
        assert_eq!(got, None);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("LARP_TEST"), "{warns:?}");
        assert!(warns[0].contains("not Unicode text"), "{warns:?}");
    }

    #[cfg(windows)]
    #[test]
    fn number_warns_on_non_utf16_text_and_returns_none() {
        use std::os::windows::ffi::OsStringExt;
        let value = std::ffi::OsString::from_wide(&[0x31, 0xD800]);
        let (got, warns) = capture_warns(|| number_in::<i32>("LARP_TEST", Some(&value)));
        assert_eq!(got, None);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("LARP_TEST"), "{warns:?}");
        assert!(warns[0].contains("not Unicode text"), "{warns:?}");
    }
}
