//! Chinese to English on this computer, for the game's chat: an Opus-MT model
//! in ONNX form, trained on the game's words. Nothing is sent anywhere.
//!
//! Loading takes a second or two and some hundred megabytes of memory, a line
//! tenths of a second: none of it is for a window's thread.

use anyhow::{Context, Result, anyhow, ensure};
use ort::environment::Environment;
use ort::ep::XNNPACK;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Value;
use serde_json::Value as Json;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use tokenizers::Tokenizer;

// ONNX Runtime is C++. Taken into the program, its library can't be too old on
// the player's system, or missing. Comes with gcc; Fedora has it in
// `libstdc++-static`.
#[cfg(target_os = "linux")]
#[link(name = "stdc++", kind = "static", modifiers = "-bundle")]
unsafe extern "C" {}

/// The model's folder, and its name in the service's list of torrents.
pub const NAME: &str = "Opus-MT-StarCitizen-zh-en";

const ENCODER: &str = "onnx/encoder_model_q4f16.onnx";
const DECODER: &str = "onnx/decoder_model_q4f16.onnx";
const TOKENIZER: &str = "tokenizer.json";
const CONFIG: &str = "config.json";
const FILES: [&str; 5] = [CONFIG, TOKENIZER, "vocab.json", DECODER, ENCODER];

/// Whether all a model needs is in `folder`.
pub fn is_complete(folder: &Path) -> bool {
    FILES.iter().all(|file| folder.join(file).is_file())
}

/// A loaded model. Dropping it gives the memory back.
pub struct Model {
    encoder: Session,
    decoder: Session,
    tokenizer: Tokenizer,
    config: Config,
}

#[derive(Debug, PartialEq, Eq)]
struct Config {
    /// In tokens.
    max_length: usize,
    start: i64,
    end: i64,
}

impl Model {
    /// From a folder that [is complete](is_complete). `xnnpack` is faster, but
    /// not for every processor.
    pub fn load(folder: &Path, xnnpack: bool) -> Result<Self> {
        Ok(Self {
            tokenizer: tokenizer(&folder.join(TOKENIZER))?,
            config: Config::read(&folder.join(CONFIG))?,
            encoder: session(&folder.join(ENCODER), xnnpack)?,
            decoder: session(&folder.join(DECODER), xnnpack)?,
        })
    }

    /// One line, with a capital at its start. An error when nothing comes out.
    pub fn translate(&mut self, line: &str) -> Result<String> {
        let line = line.replace(['\r', '\n'], " ");
        let encoding = self.tokenizer.encode(line, true).map_err(|error| anyhow!("splitting the text: {error}"))?;
        let wide = |ids: &[u32]| ids.iter().map(|&id| i64::from(id)).collect::<Vec<_>>();
        let (ids, mask) = (wide(encoding.get_ids()), wide(encoding.get_attention_mask()));
        ensure!(!ids.is_empty(), "nothing to translate");
        let inputs = ort::inputs!["input_ids" => tokens(ids)?, "attention_mask" => tokens(mask.clone())?];
        let read = self.encoder.run(inputs).context("reading the text")?;
        let (shape, meaning) = read["last_hidden_state"].try_extract_tensor::<f32>()?;
        let meaning = Value::from_array((shape.to_vec(), meaning.to_vec()))?;
        let mask = tokens(mask)?;

        // Always the likeliest token next.
        let mut written = vec![self.config.start];
        for _ in 0..self.config.max_length {
            let inputs = ort::inputs![
                "input_ids" => tokens(written.clone())?,
                "encoder_hidden_states" => &meaning,
                "encoder_attention_mask" => &mask,
            ];
            let next = self.decoder.run(inputs).context("writing the translation")?;
            let (shape, scores) = next["logits"].try_extract_tensor::<f32>()?;
            let words = shape.last().and_then(|&words| usize::try_from(words).ok()).unwrap_or_default();
            let last = scores.len().checked_sub(words).map(|start| &scores[start..]).unwrap_or_default();
            let best = last.iter().enumerate().max_by(|(_, a), (_, b)| a.total_cmp(b));
            let best = best.context("the model gave no token")?.0 as i64;
            if best == self.config.end {
                break;
            }
            written.push(best);
        }
        let written: Vec<u32> = written.iter().filter_map(|&id| id.try_into().ok()).collect();
        let text = self.tokenizer.decode(&written, true).map_err(|error| anyhow!("joining the words: {error}"))?;
        let text = capital(text.trim());
        ensure!(!text.is_empty(), "the translation is empty");
        Ok(text)
    }
}

/// One row of them.
fn tokens(ids: Vec<i64>) -> Result<Value<ort::value::TensorValueType<i64>>> {
    Ok(Value::from_array((vec![1, ids.len()], ids))?)
}

fn capital(text: &str) -> String {
    let mut rest = text.chars();
    rest.next().map(|first| first.to_uppercase().chain(rest).collect()).unwrap_or_default()
}

fn session(path: &Path, xnnpack: bool) -> Result<Session> {
    let build = || -> ort::Result<Session> {
        let mut builder = Session::builder(environment()?)?
            .with_optimization_level(GraphOptimizationLevel::Level3)?
            .with_intra_threads(4)?;
        if xnnpack {
            builder = builder.with_execution_providers([XNNPACK::default().build().fail_silently()])?;
        }
        builder.commit_from_file(path)
    };
    build().map_err(|error| anyhow!("loading {}: {error}", path.display()))
}

/// ONNX Runtime has one for each process.
fn environment() -> ort::Result<&'static Environment> {
    static ENVIRONMENT: Mutex<Option<&'static Environment>> = Mutex::new(None);
    let mut environment = ENVIRONMENT.lock().unwrap_or_else(PoisonError::into_inner);
    match *environment {
        Some(made) => Ok(made),
        None => Ok(environment.insert(Box::leak(Box::new(ort::init().build()?)))),
    }
}

fn tokenizer(path: &Path) -> Result<Tokenizer> {
    let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut json: Json = serde_json::from_slice(&text).with_context(|| format!("reading {}", path.display()))?;
    // Exported Marian models name a normalizer without its table, which
    // `tokenizers` refuses to read.
    let normalizer = &json["normalizer"];
    let empty = normalizer["type"] == "Precompiled" && normalizer["precompiled_charsmap"].is_null();
    if let Some(json) = json.as_object_mut().filter(|_| empty) {
        json.remove("normalizer");
    }
    let text = serde_json::to_vec(&json)?;
    Tokenizer::from_bytes(text).map_err(|error| anyhow!("reading {}: {error}", path.display()))
}

impl Config {
    fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let json: Json = serde_json::from_slice(&text).with_context(|| format!("reading {}", path.display()))?;
        Ok(Self {
            max_length: json["max_length"].as_u64().and_then(|n| n.try_into().ok()).unwrap_or(512),
            start: json["decoder_start_token_id"].as_i64().unwrap_or(0),
            end: json["eos_token_id"].as_i64().unwrap_or(0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `SCTOOLBOX_MODEL=…/Opus-MT-StarCitizen-zh-en cargo test -p sctoolbox-translate -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the model"]
    fn translates_with_the_real_model() {
        let folder = std::env::var_os("SCTOOLBOX_MODEL").expect("SCTOOLBOX_MODEL");
        assert!(is_complete(Path::new(&folder)));
        for xnnpack in [true, false] {
            let start = std::time::Instant::now();
            let mut model = Model::load(Path::new(&folder), xnnpack).unwrap();
            println!("xnnpack {xnnpack}: loaded in {:?}", start.elapsed());
            for line in ["北极星要炸了，快撤！", "你好，\n一起去采矿吗？"] {
                let start = std::time::Instant::now();
                let text = model.translate(line).unwrap();
                println!("{line:?} -> {text:?} in {:?}", start.elapsed());
                assert!(text.is_ascii() && text.starts_with(|c: char| c.is_ascii_uppercase()), "{text}");
            }
        }
    }

    fn ids(normalizer: Json, text: &str) -> Vec<u32> {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(TOKENIZER);
        let json = json!({
            "version": "1.0", "truncation": null, "padding": null, "added_tokens": [], "normalizer": normalizer,
            "pre_tokenizer": {"type": "WhitespaceSplit"}, "post_processor": null, "decoder": null,
            "model": {"type": "WordLevel", "vocab": {"<unk>": 0, "hello": 1, "world": 2}, "unk_token": "<unk>"},
        });
        std::fs::write(&path, json.to_string()).unwrap();
        tokenizer(&path).unwrap().encode(text, false).unwrap().get_ids().to_vec()
    }

    #[test]
    fn a_normalizer_without_its_table_is_left_out() {
        for broken in [json!({"type": "Precompiled", "precompiled_charsmap": null}), json!({"type": "Precompiled"})] {
            assert_eq!(ids(broken, "hello world"), [1, 2]);
        }
        assert_eq!(ids(Json::Null, "hello world"), [1, 2]);
        assert_eq!(ids(json!({"type": "Lowercase"}), "HELLO World"), [1, 2]);
    }

    #[test]
    fn damaged_files_are_told() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(TOKENIZER);
        assert!(tokenizer(&path).unwrap_err().to_string().contains(TOKENIZER));
        std::fs::write(&path, "{ not json").unwrap();
        assert!(tokenizer(&path).unwrap_err().to_string().contains(TOKENIZER));
        assert!(!is_complete(folder.path()));
        assert!(Model::load(folder.path(), true).is_err());
    }

    #[test]
    fn the_configuration_has_defaults() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(CONFIG);
        std::fs::write(&path, r#"{"max_length": 256, "decoder_start_token_id": 65000, "eos_token_id": 0}"#).unwrap();
        assert_eq!(Config::read(&path).unwrap(), Config { max_length: 256, start: 65000, end: 0 });
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(Config::read(&path).unwrap(), Config { max_length: 512, start: 0, end: 0 });
        std::fs::write(&path, "{").unwrap();
        assert!(Config::read(&path).is_err());
    }

    #[test]
    fn lines_start_with_a_capital() {
        for (text, with) in [("go", "Go"), ("Go", "Go"), ("3 ships", "3 ships"), ("élan", "Élan"), ("", "")] {
            assert_eq!(capital(text), with);
        }
    }
}
