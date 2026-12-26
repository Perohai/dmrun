//! SS220 rust-utils compatibility (release 0.2.1, package version 0.2.0).
//! HTTP jobs and file writes use the engine's existing rust_g I/O paths.
use super::util::arg;
use crate::interp::Vm;
use crate::value::Value;
use aho_corasick::{AhoCorasick, MatchKind};
use std::sync::LazyLock;
use std::time::Duration;

pub(super) fn matches_library(name: &str) -> bool {
    matches!(
        name.rsplit('/').next(),
        Some("librust_utils" | "librust_utils.dll" | "librust_utils.so" | "rust_utils" | "rust_utils.dll")
    ) && crate::byond_api::relative_library_path(name).is_some()
}

pub(super) struct State {
    pub(super) http: Option<ureq::Agent>,
    patterns: lru::LruCache<String, regex::Regex>,
}

fn client() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build()
}

impl Default for State {
    fn default() -> Self {
        Self { http: Some(client()), patterns: lru::LruCache::new(128.try_into().unwrap()) }
    }
}

impl Vm {
    pub(super) fn rust_utils_export(&mut self, func: &str, args: &[Value], execute: bool) -> Option<Value> {
        let text = |i| self.flat(&arg(args, i)).to_string();
        let result = match func {
            "get_version" => "0.2.0".to_owned(),
            "start_http_client" | "shutdown_http_client" => {
                if execute {
                    let state = self.ext.rust_utils.get_or_insert_with(Default::default);
                    state.http = (func == "start_http_client").then(client);
                }
                String::new()
            }
            "regex_replace" if execute => {
                let (input, expression, flags, replacement) = (text(0), text(1), text(2), text(3));
                let pattern = format!("(?{flags}){expression}");
                let state = self.ext.rust_utils.get_or_insert_with(Default::default);
                let re = state.patterns.try_get_or_insert_ref(pattern.as_str(), || regex::Regex::new(&pattern));
                match re {
                    Ok(re) => re.replace_all(&input, replacement.as_str()).into_owned(),
                    // The library returns this literal for invalid patterns and flags.
                    Err(_) => "Words replace.".to_owned(),
                }
            }
            "latin_to_cyrillic" if execute => FROM_LATIN.convert(&text(0)),
            "cyrillic_to_latin" if execute => TO_LATIN.convert(&text(0)),
            "regex_replace" | "latin_to_cyrillic" | "cyrillic_to_latin" => return Some(Value::Null),
            _ => return None,
        };
        Some(Value::str(&result))
    }
}

// Use a single pass so substitutions are never themselves transliterated.
// Reverse conversion accepts alternative spellings and prefers longer digraphs.
struct Alphabet {
    matcher: AhoCorasick,
    replacements: Vec<String>,
}

impl Alphabet {
    fn new(reverse: bool) -> Self {
        let mut pairs = Vec::new();
        let mut add = |from: &str, to: &str| pairs.push((from.to_string(), to.to_string()));
        let latin = "A B V G D E Yo Zh Z I I K L M N O P R S T U F Kh Ts Ch Sh Shch Ie Y ' E Iu Ia";
        for (ch, spelling) in "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ".chars().zip(latin.split_whitespace()) {
            let letter = ch.to_string();
            if reverse {
                add(spelling, if ch == 'Е' { "Э" } else { &letter });
                add(&spelling.to_lowercase(), &letter.to_lowercase());
            } else {
                add(&letter, spelling);
                add(&letter.to_lowercase(), &spelling.to_lowercase());
            }
        }
        if reverse {
            for (from, to) in [
                ("W", "В"), ("J", "Дж"), ("Th", "З"), ("The", "Зэ"), ("C", "К"),
                ("Q", "К"), ("Ck", "К"), ("X", "Кс"), ("Ow", "Оу"), ("H", "Х"),
                ("Ѣ", "Е"), ("І", "И"), ("Ä", "А"), ("Ø", "Оэ"), ("Æ", "А"),
                ("Å", "О"), ("Ꝏ", "Оо"), ("Ꜽ", "Ау"), ("Œ", "Ое"),
            ] {
                add(from, to);
                add(&from.to_lowercase(), &to.to_lowercase());
            }
            add("ö", "Йо");
            add("Ö", "йо");
            add("#", "№");
        } else {
            add("№", "#");
        }
        let (keys, replacements): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
        let matcher = AhoCorasick::builder().match_kind(MatchKind::LeftmostLongest).build(keys).unwrap();
        Self { matcher, replacements }
    }

    fn convert(&self, text: &str) -> String {
        self.matcher.replace_all(text, &self.replacements)
    }
}

static FROM_LATIN: LazyLock<Alphabet> = LazyLock::new(|| Alphabet::new(true));
static TO_LATIN: LazyLock<Alphabet> = LazyLock::new(|| Alphabet::new(false));
