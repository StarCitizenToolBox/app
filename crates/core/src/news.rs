//! What the home page tells: articles as the forum and the video site have
//! them (HTML), and when the verse celebrates.

use crate::api::{Article, Festival};

/// A piece of an article, one below the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading(String),
    Text(String),
    Link {
        text: String,
        url: String,
    },
    Image(String),
    /// Where it plays; `None` when only the post itself can show it.
    Video(Option<String>),
}

/// What the forum adds to a post.
const NOISE: [&str; 2] = ["本楼含有高级字体", "来自iPhone客户端"];

impl Article {
    /// The first picture, which stands for the article in lists.
    pub fn cover(&self) -> Option<String> {
        blocks(&self.description).into_iter().find_map(|block| match block {
            Block::Image(url) => Some(url),
            _ => None,
        })
    }

    pub fn blocks(&self) -> Vec<Block> {
        let text = self.detailed_description.join("\n\n");
        blocks(if text.trim().is_empty() { &self.description } else { &text })
    }
}

/// Reads as much HTML as posts have; what it doesn't know is skipped, so the
/// result is plain text in any case.
pub fn blocks(html: &str) -> Vec<Block> {
    let mut reader = Reader::default();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        reader.text(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = &rest[start..];
            break;
        };
        reader.tag(&rest[start + 1..start + end]);
        rest = &rest[start + end + 1..];
    }
    // An open bracket at the end is text.
    reader.text(rest);
    reader.end_block();
    reader.blocks
}

/// As much Markdown as announcements have. A picture or a link gets a block of
/// its own.
pub fn markdown(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let plain = |text: &str| text.replace("**", "").replace('`', "").trim().to_owned();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (heading, mut rest) = match line.trim_start_matches('#') {
            title if title.len() < line.len() && title.starts_with(' ') => (true, title.trim().to_owned()),
            _ => (false, line.to_owned()),
        };
        if let Some(item) = ["- ", "* ", "+ "].iter().find_map(|mark| rest.strip_prefix(mark)) {
            rest = format!("• {item}");
        }
        let mut say = |text: &str| {
            let text = plain(text);
            if !text.is_empty() && text != "•" {
                blocks.push(if heading { Block::Heading(text) } else { Block::Text(text) });
            }
        };
        let (mut rest, mut places) = (rest.as_str(), Vec::new());
        // `[text](address)`, with `!` before it a picture.
        let mut own = String::new();
        while let Some((before, name, url, after)) = link_in(rest) {
            let (before, picture) = before.strip_suffix('!').map_or((before, false), |before| (before, true));
            own.push_str(before);
            if picture {
                places.push(Block::Image(url.into()));
            } else {
                own.push_str(name);
                places.push(Block::Link { text: plain(name), url: url.into() });
            }
            rest = after;
        }
        own.push_str(rest);
        // A link alone is not said twice.
        if !matches!(&places[..], [Block::Link { text, .. }] if *text == plain(&own)) {
            say(&own);
        }
        blocks.extend(places);
    }
    blocks
}

fn link_in(text: &str) -> Option<(&str, &str, &str, &str)> {
    let middle = text.find("](")?;
    let start = text[..middle].rfind('[')?;
    let end = middle + text[middle..].find(')')?;
    let url = text[middle + 2..end].split_whitespace().next()?;
    url.starts_with("https://").then_some((&text[..start], &text[start + 1..middle], url, &text[end + 1..]))
}

#[derive(Default)]
struct Reader {
    blocks: Vec<Block>,
    line: String,
    heading: bool,
    /// The address of the link that is open.
    link: Option<String>,
    /// Nothing counts up to the end of this tag.
    hidden: Option<&'static str>,
}

impl Reader {
    fn text(&mut self, text: &str) {
        if self.hidden.is_none() {
            self.line.push_str(&unescape(text));
        }
    }

    fn end_block(&mut self) {
        let mut text = std::mem::take(&mut self.line);
        for noise in NOISE {
            text = text.replace(noise, "");
        }
        let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        if let [line] = lines[..]
            && line.starts_with("楼层：")
            && line.ends_with('楼')
        {
            // The forum's signature: who wrote it, and on which floor.
            self.blocks.pop_if(|block| matches!(block, Block::Text(text) if text.starts_with("作者：")));
            return;
        }
        if !lines.is_empty() {
            let text = lines.join("\n");
            self.blocks.push(if self.heading { Block::Heading(text) } else { Block::Text(text) });
        }
    }

    fn tag(&mut self, tag: &str) {
        let (closing, tag) = tag.strip_prefix('/').map_or((false, tag), |tag| (true, tag));
        let name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or_default().to_ascii_lowercase();
        if let Some(hidden) = self.hidden {
            if closing && name == hidden {
                self.hidden = None;
            }
            return;
        }
        match name.as_str() {
            "script" if !closing => self.hidden = Some("script"),
            "style" if !closing => self.hidden = Some("style"),
            "div" if !closing && attribute(tag, "class").is_some_and(|class| class.contains("video_src_wrapper")) => {
                self.end_block();
                self.blocks.push(Block::Video(None));
                self.hidden = Some("div");
            }
            "h1" | "h2" | "h3" | "h4" => {
                self.end_block();
                self.heading = !closing;
            }
            "p" | "div" | "section" | "article" | "ul" | "ol" | "blockquote" | "br" | "tr" => self.end_block(),
            "li" if !closing => {
                self.end_block();
                self.line.push_str("· ");
            }
            "img" | "iframe" => {
                self.end_block();
                if let Some(url) = attribute(tag, "src").filter(|url| url.starts_with("http")) {
                    self.blocks.push(if name == "img" { Block::Image(url) } else { Block::Video(Some(url)) });
                }
            }
            "a" if !closing => {
                self.end_block();
                self.link = attribute(tag, "href").filter(|url| url.starts_with("http"));
            }
            "a" => {
                let text = self.line.trim();
                match self.link.take().filter(|_| !text.is_empty()) {
                    Some(url) => {
                        self.blocks.push(Block::Link { text: text.to_owned(), url });
                        self.line.clear();
                    }
                    None => self.end_block(),
                }
            }
            _ => {}
        }
    }
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag;
    while let Some(at) = rest.find(name) {
        let (before, after) = (&rest[..at], &rest[at + name.len()..]);
        rest = after;
        // `data-src` isn't `src`.
        let Some(value) = after.trim_start().strip_prefix('=').filter(|_| before.ends_with(char::is_whitespace)) else {
            continue;
        };
        let value = value.trim_start();
        let value = match value.chars().next()? {
            quote @ ('"' | '\'') => value[1..].split(quote).next()?,
            _ => value.split_whitespace().next()?,
        };
        return Some(unescape(value).trim().to_owned());
    }
    None
}

fn unescape(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        plain.push_str(&rest[..start]);
        rest = &rest[start..];
        let name = rest.find(';').filter(|end| *end <= 10).map(|end| &rest[1..end]);
        let character = name.and_then(|name| match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => {
                let number = name.strip_prefix('#')?;
                let hex = number.strip_prefix(['x', 'X']).map(|hex| u32::from_str_radix(hex, 16));
                char::from_u32(hex.unwrap_or_else(|| number.parse()).ok()?)
            }
        });
        match (character, name) {
            (Some(character), Some(name)) => {
                plain.push(character);
                rest = &rest[name.len() + 2..];
            }
            _ => {
                plain.push('&');
                rest = &rest[1..];
            }
        }
    }
    plain + rest
}

const DAY: i64 = 24 * 60 * 60 * 1000;

/// The festivals' next dates, nearest first: the list has each once, in some
/// year. One that began up to a week ago still goes on.
pub fn upcoming(mut festivals: Vec<Festival>, now: i64) -> Vec<Festival> {
    let (year, ..) = date(now.div_euclid(DAY));
    for festival in &mut festivals {
        let (_, month, day) = date(festival.time.div_euclid(DAY));
        let time = festival.time.rem_euclid(DAY);
        let on = |year| days(year, month, day) * DAY + time;
        festival.time = if on(year) + 7 * DAY < now { on(year + 1) } else { on(year) };
    }
    festivals.sort_by_key(|festival| festival.time);
    festivals
}

/// Days since 1970 to year, month and day (Howard Hinnant's `civil_from_days`).
fn date(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day = days.rem_euclid(146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let of_year = day - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let (day, month) = (of_year - (153 * month + 2) / 5 + 1, if month < 10 { month + 3 } else { month - 9 });
    (year + era * 400 + i64::from(month <= 2), month, day)
}

fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Block {
        Block::Text(text.into())
    }

    #[test]
    fn videos_say_where_they_play() {
        let html = r#"<br>作者：someone<br>楼层：3楼<br><div class="a video_src_wrapper"><img src="https://x/still.jpg">play</div>
            after<br>作者：我<br>more<iframe src="https://player/?a=1&amp;b=2" style=""></iframe>"#;
        let video = |url: Option<&str>| Block::Video(url.map(str::to_owned));
        assert_eq!(
            blocks(html),
            [video(None), text("after"), text("作者：我"), text("more"), video(Some("https://player/?a=1&b=2"))]
        );
    }

    #[test]
    fn posts_become_blocks() {
        let html = r#"<h2>Patch&nbsp;5.0</h2><p>A &amp; B<br/>second &#x6C49;</p><img data-src="x" src="https://x/1.png?a=1&amp;b=2" />
            <ul><li>one</li><li>two</li></ul>see <a href="https://x/p">the <b>post</b></a> now<script>if (a < b) {}</script>"#;
        let url = |url: &str| url.to_owned();
        assert_eq!(
            blocks(html),
            [
                Block::Heading("Patch 5.0".into()),
                text("A & B"),
                text("second 汉"),
                Block::Image(url("https://x/1.png?a=1&b=2")),
                text("· one"),
                text("· two"),
                text("see"),
                Block::Link { text: "the post".into(), url: url("https://x/p") },
                text("now"),
            ]
        );
    }

    #[test]
    fn broken_posts_stay_text() {
        assert_eq!(blocks("1 < 2"), [text("1 < 2")]);
        assert_eq!(blocks("a &unknown; &#xFFFFFFFF; &"), [text("a &unknown; &#xFFFFFFFF; &")]);
        assert_eq!(blocks("<img src=\"javascript:x\"><a href='file:///x'>y</a>"), [text("y")]);
    }

    #[test]
    fn festivals_come_again_every_year() {
        let at = |year, month, day| days(year, month, day) * DAY + 3_600_000;
        let festival = |name: &str, time| Festival { name: name.into(), time, icon: String::new() };
        let all =
            vec![festival("past", at(2024, 3, 1)), festival("now", at(2025, 5, 28)), festival("soon", at(2023, 6, 9))];
        let next = upcoming(all, at(2026, 6, 1));
        let next: Vec<_> = next.iter().map(|festival| (festival.name.as_str(), festival.time)).collect();
        assert_eq!(next, [("now", at(2026, 5, 28)), ("soon", at(2026, 6, 9)), ("past", at(2027, 3, 1))]);
    }

    #[test]
    fn dates_go_both_ways() {
        assert_eq!((date(0), days(2000, 2, 29)), ((1970, 1, 1), 11_016));
        for day in (-800_000..800_000).step_by(97) {
            let (year, month, of_month) = date(day);
            assert_eq!(days(year, month, of_month), day);
        }
    }
}
