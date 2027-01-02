//! Makes one function of every text in `locales/`, for `t`: a key that isn't
//! there or a value that is missing doesn't compile. `zh-CN.json` says which
//! texts there are; a new language is a new file.

use serde_json::{Map, Value};
use std::fmt::Write;
use std::path::PathBuf;
use std::{env, fs};

/// The names of a text's values, in order.
fn values(text: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for name in text.split('{').skip(1).filter_map(|rest| Some(rest.split_once('}')?.0)) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// A text, or that of its plural forms that stands for the rest.
fn sample(text: &Value) -> &str {
    text.as_str().or_else(|| text["other"].as_str()).expect("a text or its plural forms with `other`")
}

fn group<'a>(catalogue: &'a Value, name: &str) -> Option<&'a Map<String, Value>> {
    catalogue["texts"][name].as_object()
}

fn function(name: &str, index: usize, chinese: &Value, english: Option<&Value>) -> String {
    let mut code = String::new();
    for text in [Some(chinese), english].into_iter().flatten() {
        for line in sample(text).lines() {
            writeln!(code, "        #[doc = {line:?}]").expect("writes to memory");
        }
        code.push_str("        #[doc = \"\"]\n");
    }
    let plural = chinese.is_object();
    let names: Vec<&str> = values(sample(chinese)).into_iter().filter(|value| !(plural && *value == "n")).collect();
    let parameters: String = names.iter().map(|value| format!("{value}: impl Display, ")).collect();
    let list: String = names.iter().map(|value| format!("({value:?}, &{value}), ")).collect();
    let (parameters, result, body) = match (plural, names.is_empty()) {
        (true, _) => (format!("n: u64, {parameters}"), "String", format!("i18n::plural({index}, n, &[{list}])")),
        (false, true) => (parameters, "&'static str", format!("i18n::text({index})")),
        (false, false) => (parameters, "String", format!("i18n::fill(i18n::text({index}), &[{list}])")),
    };
    writeln!(code, "        pub fn {name}({parameters}) -> {result} {{ {body} }}").expect("writes to memory");
    code
}

fn main() {
    let folder = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("locales");
    println!("cargo::rerun-if-changed={}", folder.display());
    let mut files: Vec<PathBuf> = fs::read_dir(&folder)
        .expect("crates/ui/locales exists")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
        .collect();
    files.sort();
    let mut list = String::from("static FILES: &[(&str, &str)] = &[\n");
    for file in &files {
        let locale = file.file_stem().expect("a file has a name").to_string_lossy();
        writeln!(list, "    ({locale:?}, include_str!({:?})),", file.display().to_string()).expect("writes to memory");
    }
    list.push_str("];\n");

    let read = |locale: &str| -> Value {
        let path = folder.join(format!("{locale}.json"));
        let json = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        serde_json::from_str(&json).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    };
    let (chinese, english) = (read("zh-CN"), read("en"));
    let (mut keys, mut code) = (Vec::new(), String::new());
    for (name, texts) in chinese["texts"].as_object().expect("zh-CN.json has texts") {
        writeln!(code, "    pub mod {name} {{\n        use crate::i18n;\n        #[allow(unused_imports)]\n        use std::fmt::Display;\n").expect("writes to memory");
        for (key, text) in texts.as_object().expect("texts are in groups") {
            let english = group(&english, name).and_then(|texts| texts.get(key));
            code.push_str(&function(key, keys.len(), text, english));
            keys.push(format!("{name}.{key}"));
        }
        code.push_str("    }\n");
    }
    writeln!(list, "static KEYS: &[&str] = &{keys:?};\n\n#[rustfmt::skip]").expect("writes to memory");
    writeln!(list, "pub mod t {{\n{code}}}").expect("writes to memory");
    let out = PathBuf::from(env::var("OUT_DIR").expect("cargo sets it")).join("locales.rs");
    fs::write(out, list).expect("the build folder is writable");
}
