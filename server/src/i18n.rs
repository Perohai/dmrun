//! Per-locale catalogs. Keys are the template text the engine itself derived
//! from the string literal — no extraction pass, no hashes, no reverse lookup.

use crate::fast::HashMap;
use std::path::Path;

use std::borrow::Cow;
use crate::text::{strip_markers, AtomSnap, IMPROPER, PROPER};

// Both DM article markers start with EE in UTF-8. Most names, including
// ordinary Han text, can skip decoding code points altogether.
fn has_article_marker(text: &str) -> bool {
    text.as_bytes().contains(&0xee) && text.contains([IMPROPER, PROPER])
}

pub(crate) fn strip_display_markers<'a>(name: &'a str) -> Cow<'a, str> {
    if has_article_marker(name) {
        Cow::Owned(strip_markers(name))
    } else {
        Cow::Borrowed(name)
    }
}

pub fn display_name<'a>(catalog: Option<&'a Catalog>, path: &str, name: &'a str, initial: &str) -> Cow<'a, str> {
    let bare = || strip_display_markers(name);
    let Some(cat) = catalog.filter(|_| name == initial) else { return bare() };
    if let Some(translated) = cat.names.get(path) { return Cow::Borrowed(translated); }
    let bare = bare();
    cat.text.get(bare.as_ref()).map(|s| Cow::Borrowed(s.as_str())).unwrap_or(bare)
}

#[derive(Clone)]
pub struct Catalog {
    id: std::num::NonZeroU64,
    text: HashMap<String, String>,
    names: HashMap<String, String>,
    verbs: HashMap<String, String>,
    categories: HashMap<String, String>,
}

impl Default for Catalog {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("catalog generation overflow");
        Self {
            id: std::num::NonZeroU64::new(id).unwrap(),
            text: HashMap::default(),
            names: HashMap::default(),
            verbs: HashMap::default(),
            categories: HashMap::default(),
        }
    }
}

impl Catalog {
    pub(crate) fn id(&self) -> std::num::NonZeroU64 { self.id }

    pub fn text(&self, key: &str) -> Option<&str> {
        if let Some(t) = self.text.get(key) {
            return Some(t);
        }
        if has_article_marker(key) {
            return self.text.get(&strip_markers(key)).map(|s| s.as_str());
        }
        None
    }

    pub(crate) fn has_static_name(&self, path: &str, name: &str) -> bool {
        self.names.contains_key(path) || self.text(name).is_some()
    }

    /// Translate a verb's display label for UI presentation without changing its wire proc name.
    /// Precedence: `"<owner_path>/verb/<proc_name>"` -> `"<display>"` in `verbs` -> `text` -> original.
    pub fn verb<'a>(&'a self, owner_path: &str, proc_name: &str, display: &'a str) -> &'a str {
        if !self.verbs.is_empty() {
            if !owner_path.is_empty() && !proc_name.is_empty() {
                let mut key = String::with_capacity(owner_path.len() + 6 + proc_name.len());
                key.push_str(owner_path);
                key.push_str("/verb/");
                key.push_str(proc_name);
                if let Some(translated) = self.verbs.get(&key) {
                    return translated.as_str();
                }
            }
            if let Some(translated) = self.verbs.get(display) {
                return translated.as_str();
            }
        }
        self.text(display).unwrap_or(display)
    }

    /// Translate a verb category label, preserving `"Prefix.Suffix"` folder hierarchy when split.
    pub fn category<'a>(&'a self, category: &'a str) -> Cow<'a, str> {
        if category.is_empty() {
            return Cow::Borrowed("");
        }
        if let Some(translated) = self.categories.get(category) {
            return Cow::Borrowed(translated.as_str());
        }
        if let Some((prefix, suffix)) = category.split_once('.') {
            let loc_prefix = self
                .categories
                .get(prefix)
                .map(String::as_str)
                .or_else(|| self.text(prefix));
            let loc_suffix = self
                .categories
                .get(suffix)
                .map(String::as_str)
                .or_else(|| self.text(suffix));
            if loc_prefix.is_some() || loc_suffix.is_some() {
                return Cow::Owned(format!(
                    "{}.{}",
                    loc_prefix.unwrap_or(prefix),
                    loc_suffix.unwrap_or(suffix)
                ));
            }
        }
        match self.text(category) {
            Some(translated) => Cow::Borrowed(translated),
            None => Cow::Borrowed(category),
        }
    }

    /// Display name of an embedded atom. A name that differs from the type's
    /// initial name is an identity (player name, renamed pet) and is shown as is.
    pub fn atom_name(&self, s: &AtomSnap) -> String {
        display_name(Some(self), s.type_path, &s.name, &s.initial_name).into_owned()
    }
}

pub fn load_dir(dir: &Path) -> HashMap<String, Catalog> {
    let mut out = HashMap::default();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(locale) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        let cat = match parse_file(&path, false) {
            Ok(Some(cat)) => cat,
            Ok(None) => continue,
            Err(e) => { eprintln!("[i18n] {}: {e}", path.display()); continue; }
        };
        eprintln!(
            "[i18n] {locale}: {} texts, {} names, {} verbs, {} categories",
            cat.text.len(),
            cat.names.len(),
            cat.verbs.len(),
            cat.categories.len()
        );
        out.insert(locale.to_string(), cat);
    }
    out
}

/// A removed locale falls back to source strings. A malformed replacement
/// returns an error so the running world can retain its last good catalog.
pub(crate) fn read_catalog(path: &Path) -> anyhow::Result<Option<Catalog>> {
    parse_file(path, true)
}

fn parse_file(path: &Path, strict: bool) -> anyhow::Result<Option<Catalog>> {
    let bytes = match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let data: serde_json::Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(!strict || data.is_object(), "expected a catalog object");
    let entries = |field: &str| -> anyhow::Result<HashMap<String, String>> {
        let mut out = HashMap::default();
        if let Some(values) = data.get(field) {
            if let Some(object) = values.as_object() {
                for (key, value) in object {
                    if let Some(value) = value.as_str() {
                        out.insert(key.clone(), value.to_owned());
                    } else if strict {
                        anyhow::bail!("expected a string at {field}.{key}");
                    }
                }
            } else if strict {
                anyhow::bail!("expected an object at {field}");
            }
        }
        Ok(out)
    };
    Ok(Some(Catalog {
        text: entries("text")?,
        names: entries("names")?,
        verbs: entries("verbs")?,
        categories: entries("categories")?,
        ..Catalog::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localized_names_keep_the_type_and_identity_rules() {
        let mut catalog = Catalog::default();
        catalog.names.insert("/door".into(), "风门".into());
        catalog.text.insert("Outer Window".into(), "外侧窗户".into());
        let marked = format!("{IMPROPER}Outer Window");
        assert_eq!(display_name(Some(&catalog), "/door", &marked, &marked), "风门");
        assert_eq!(display_name(Some(&catalog), "/obj", &marked, &marked), "外侧窗户");
        assert_eq!(catalog.text(&marked), Some("外侧窗户"));
        assert_eq!(display_name(Some(&catalog), "/door", &marked, "windoor"), "Outer Window");
        for name in ["普通窗户", "Outer Window", "\u{e000}外"] {
            assert!(matches!(display_name(None, "/obj", name, name), Cow::Borrowed(n) if n == name));
        }
    }

    #[test]
    fn localized_verbs_and_categories_support_exact_dotted_and_text_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("zh-Hans.json");
        std::fs::write(
            &file,
            r#"{
                "names": { "/obj/apc": "配电终端" },
                "verbs": {
                    "/atom/verb/pull": "拖拽物体",
                    "Pull": "拉动",
                    "Examine": "检查"
                },
                "categories": {
                    "Object": "物体",
                    "Admin": "管理",
                    "Fun": "娱乐",
                    "Admin.Secrets": "管理.机密"
                },
                "text": {
                    "Point": "指向",
                    "Debug": "调试"
                }
            }"#,
        )
        .unwrap();
        let cat = read_catalog(&file).unwrap().unwrap();
        assert!(cat.has_static_name("/obj/apc", "apc"));
        assert!(!cat.has_static_name("/obj/other", "other"));
        assert_eq!(cat.verb("/atom", "pull", "Pull"), "拖拽物体");
        assert_eq!(cat.verb("/mob", "pull", "Pull"), "拉动");
        assert_eq!(cat.verb("/atom", "examine", "Examine"), "检查");
        assert_eq!(cat.verb("/mob", "pointed", "Point"), "指向");
        assert_eq!(cat.verb("/mob", "custom", "Custom"), "Custom");
        assert_eq!(cat.category("Object"), "物体");
        assert_eq!(cat.category("Admin.Secrets"), "管理.机密");
        assert_eq!(cat.category("Admin.Fun"), "管理.娱乐");
        assert_eq!(cat.category("Admin.Custom"), "管理.Custom");
        assert_eq!(cat.category("Debug"), "调试");
        assert_eq!(cat.category("Unknown"), "Unknown");
        assert_eq!(cat.category(""), "");
    }
}
