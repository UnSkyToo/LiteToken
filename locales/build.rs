//! Compile both dictionaries into the binary. Slint observes one language
//! property, while Rust gets typed calls and compile-time checked format strings.
use std::{collections::BTreeMap, fmt::Write, fs, path::Path};

type Catalog = BTreeMap<String, BTreeMap<String, Message>>;

#[derive(serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Message {
    Text(String),
    Count { one: String, other: String },
}

fn read(path: &str) -> Catalog {
    println!("cargo:rerun-if-changed={path}");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap_or_else(|e| panic!("{path}: {e}"))
}

// The two languages may order the same numbered arguments differently.
fn placeholders(value: &str) -> Vec<usize> {
    let mut fields: Vec<_> = value
        .split('{')
        .skip(1)
        .map(|part| {
            part.split_once('}')
                .expect("unclosed placeholder")
                .0
                .split(':')
                .next()
                .unwrap()
                .parse()
                .expect("expected a numbered placeholder")
        })
        .collect();
    fields.sort_unstable();
    fields.dedup();
    fields
}

// Interpolate string arguments in the generated Slint code. Only the catalog
// is parsed here. Values supplied at runtime remain plain text.
fn slint_template(value: &str, arity: usize) -> String {
    let mut literal = format!("{value:?}");
    for i in 0..arity {
        literal = literal.replace(&format!("{{{i}}}"), &format!(r#"" + v{i} + ""#));
    }
    assert!(
        !literal.contains(['{', '}']),
        "invalid Slint template {value}"
    );
    literal
}

fn units(catalog: &mut Catalog) -> Vec<(u128, String)> {
    let mut units = Vec::new();
    for (scale, suffix) in catalog.remove("compact").unwrap() {
        let Message::Text(suffix) = suffix else {
            panic!("expected a unit at {scale}")
        };
        let factor = scale.parse().unwrap();
        assert!(factor > 0 && !suffix.is_empty());
        units.push((factor, suffix));
    }
    assert!(!units.is_empty());
    units.sort_unstable();
    units
}

// Both callers pass a formatted integer (possibly grouped) or a missing-value
// marker. Only the exact integer 1 takes the English singular form.
fn count_template(
    key: &str,
    zh: &str,
    one: &str,
    other: &str,
    rust: &mut String,
    slint: &mut String,
) {
    for form in [zh, one, other] {
        assert_eq!(placeholders(form), [0], "invalid count template {key}");
    }
    let name = key.replace('_', "-");
    let [cn, singular, plural] = [zh, one, other].map(|s| slint_template(s, 1));
    writeln!(
        slint,
        r#"    pure public function {name}(v0: string) -> string {{
        return !english ? {cn} : v0 == "1" ? {singular} : {plural};
    }}"#
    )
    .unwrap();
    writeln!(
        rust,
        r#"pub fn {key}(value: &str) -> String {{
        match super::Language::current() {{
            super::Language::SimplifiedChinese => format!({zh:?}, value),
            super::Language::English if value == "1" => format!({one:?}, value),
            super::Language::English => format!({other:?}, value),
        }}
    }}"#
    )
    .unwrap();
}

pub fn compile(output: &Path) {
    let mut zh = read("locales/zh-CN.json");
    let mut en = read("locales/en.json");
    assert_eq!(zh.keys().collect::<Vec<_>>(), en.keys().collect::<Vec<_>>());
    let zh_units = units(&mut zh);
    let en_units = units(&mut en);
    let mut rust = format!(
        "pub fn compact_units() -> &'static [(u128, &'static str)] {{
            if super::Language::current() == super::Language::English {{ &{en_units:?} }} else {{ &{zh_units:?} }}
        }}\n"
    );
    let mut slint = String::from("export global Strings {\n    in-out property <bool> english;\n");
    for (section, messages) in &zh {
        assert!(matches!(section.as_str(), "rust" | "slint" | "shared"));
        let translations = &en[section];
        for key in translations.keys() {
            assert!(messages.contains_key(key), "missing zh-CN key {key}");
        }
        for (key, chinese) in messages {
            let english = translations
                .get(key)
                .unwrap_or_else(|| panic!("missing en key {key}"));
            let Message::Text(chinese) = chinese else {
                panic!("unexpected Chinese plural at {key}")
            };
            let english = match english {
                Message::Text(text) => text,
                Message::Count { one, other } => {
                    assert_eq!(section, "shared", "count templates must be shared: {key}");
                    count_template(key, chinese, one, other, &mut rust, &mut slint);
                    continue;
                }
            };
            assert!(
                !chinese.is_empty() && !english.is_empty(),
                "empty key {key}"
            );
            let fields = placeholders(chinese);
            assert_eq!(
                fields,
                placeholders(english),
                "inconsistent fields for {key}"
            );
            assert!(
                fields.iter().copied().eq(0..fields.len()),
                "missing argument for {key}"
            );
            if section != "rust" {
                let name = key.replace('_', "-");
                if fields.is_empty() {
                    writeln!(
                        slint,
                        "    out property <string> {name}: english ? {english:?} : {chinese:?};"
                    )
                    .unwrap();
                } else {
                    let params = fields
                        .iter()
                        .map(|i| format!("v{i}: string"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let en = slint_template(english, fields.len());
                    let zh = slint_template(chinese, fields.len());
                    writeln!(
                        slint,
                        "    pure public function {name}({params}) -> string {{ return english ? {en} : {zh}; }}"
                    ).unwrap();
                }
            }
            if section != "slint" {
                let test = "super::Language::current() == super::Language::English";
                if fields.is_empty() {
                    writeln!(rust, "pub fn {key}() -> &'static str {{ if {test} {{ {english:?} }} else {{ {chinese:?} }} }}").unwrap();
                } else {
                    let mut params = String::new();
                    let mut args = String::new();
                    for index in 0..fields.len() {
                        write!(params, "v{index}: impl std::fmt::Display,").unwrap();
                        write!(args, ", v{index}").unwrap();
                    }
                    writeln!(rust, "pub fn {key}({params}) -> String {{ if {test} {{ format!({english:?}{args}) }} else {{ format!({chinese:?}{args}) }} }}").unwrap();
                }
            }
        }
    }
    slint.push_str("}\n");
    fs::write(output.join("strings.slint"), slint).unwrap();
    fs::write(output.join("strings.rs"), rust).unwrap();
}
