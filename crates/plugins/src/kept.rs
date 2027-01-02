//! What a native module made for a page and the script only knows by a name:
//! texts, pictures, sounds and models that are too large for it.

use crate::pictures::Raster;
use sctoolbox_model::Model;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

/// For each session. The newest stays, however large.
const LIMIT: usize = 256 << 20;
const PREFIX: &str = "native:";

/// Cheap to clone.
#[derive(Clone, Debug)]
pub enum Content {
    /// `language` is that of `<code>`: `xml`, `json`, `lua`, `ini`.
    Text {
        text: Arc<str>,
        language: Option<&'static str>,
    },
    Image(Arc<Raster>),
    /// One of the game's `.wem` files with Vorbis in it.
    Sound(Arc<[u8]>),
    /// Of these a page has one: the next takes its place.
    Model(Arc<Model>),
}

impl Content {
    fn size(&self) -> usize {
        match self {
            Self::Text { text, .. } => text.len(),
            Self::Image(raster) => raster.rgba.len(),
            Self::Sound(wem) => wem.len(),
            Self::Model(model) => model.bytes(),
        }
    }
}

/// Whether `<image>` and its like should look here.
pub fn is_name(name: &str) -> bool {
    name.starts_with(PREFIX)
}

#[derive(Default)]
pub(crate) struct Kept(Mutex<Shelf>);

#[derive(Default)]
struct Shelf {
    last: u64,
    contents: VecDeque<(u64, Content)>,
}

impl Kept {
    pub fn keep(&self, content: Content) -> String {
        let mut shelf = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Content::Model(_) = content {
            shelf.contents.retain(|(_, other)| !matches!(other, Content::Model(_)));
        }
        shelf.last += 1;
        let number = shelf.last;
        shelf.contents.push_back((number, content));
        let mut size: usize = shelf.contents.iter().map(|(_, content)| content.size()).sum();
        while size > LIMIT && shelf.contents.len() > 1 {
            size -= shelf.contents.pop_front().map_or(0, |(_, content)| content.size());
        }
        format!("{PREFIX}{number}")
    }

    pub fn get(&self, name: &str) -> Option<Content> {
        let number: u64 = name.strip_prefix(PREFIX)?.parse().ok()?;
        let shelf = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        shelf.contents.iter().find(|(own, _)| *own == number).map(|(_, content)| content.clone())
    }

    pub fn release(&self, name: &str) {
        let number = name.strip_prefix(PREFIX).and_then(|number| number.parse::<u64>().ok());
        let mut shelf = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        shelf.contents.retain(|(own, _)| Some(*own) != number);
    }

    pub fn clear(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).contents.clear();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_model_takes_the_place_of_the_one_before() {
        let kept = Kept::default();
        let text = kept.keep(Content::Text { text: "a".into(), language: None });
        let [first, second] = [(); 2].map(|()| kept.keep(Content::Model(Arc::default())));
        assert!(kept.get(&first).is_none() && kept.get(&second).is_some() && kept.get(&text).is_some());
    }

    #[test]
    fn the_oldest_makes_room() {
        let kept = Kept::default();
        let big = || {
            let rgba = vec![0; 100 << 20];
            Content::Image(Arc::new(Raster { width: 5120, height: 5120, rgba }))
        };
        let text = kept.keep(Content::Text { text: "a".into(), language: None });
        let names: Vec<String> = (0..3).map(|_| kept.keep(big())).collect();
        assert_eq!(text, "native:1");
        assert!(kept.get(&text).is_none() && kept.get(&names[0]).is_none());
        assert!(kept.get(&names[1]).is_some() && kept.get(&names[2]).is_some());
        kept.release(&names[1]);
        assert!(kept.get(&names[1]).is_none());
        for wrong in ["native:", "native:x", "3", "asset.png"] {
            assert!(kept.get(wrong).is_none());
            kept.release(wrong);
        }
        assert!(kept.get(&names[2]).is_some());
        // One that is over the limit alone is what the page waits for.
        let huge = kept.keep(Content::Text { text: "x".repeat(LIMIT + 1).into(), language: None });
        assert!(kept.get(&huge).is_some() && kept.get(&names[2]).is_none());
    }
}
